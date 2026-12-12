// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Speculative messaging end to end: two penpal chains open a channel and deliver an XCM with no
//! HRMP channel between them.
//!
//! Each chain both sends and receives: the sender reads the receiver's `Ack` register. No node is
//! told any peer: each collator follows the paras its receiver fetches from, finds their nodes on
//! the relay chain DHT (RFC-0008) and joins each para's own DHT as a client. Discovery itself is
//! tested in [`discovery`].
//!
//! The delivery test logs one checkpoint per protocol step, each read from chain state: the
//! sender's committed root, the relay's provides window, the receiver's consumption record, and
//! the executed XCM. It then sends a batch larger than the receiver admits per block, which the
//! receiver consumes over several blocks. Separate tests cover outages, backpressure and lane
//! handover.

use crate::utils::initialize_network;
use anyhow::anyhow;
use codec::{Decode, DecodeAll, Encode};
use cumulus_pallet_spec_messaging::{InChannelState, InboundStatus, OutChannelState};
use cumulus_primitives_core::{
	AggregateMessageOrigin, CumulusDigestItem, ParaId, CUMULUS_CONSENSUS_ID,
};
use cumulus_primitives_spec_messaging::{
	streams_root::streams_root, ConsumptionRecord, InboundQueueId, MmrFrontier, StreamId,
	SPMS_ENGINE_ID,
};
use cumulus_primitives_spec_messaging_protocol::{InChannelId, OutChannelId, RegisterStatus};
use cumulus_zombienet_sdk_helpers::{assert_para_throughput, assign_cores, open_hrmp_channel};
use polkadot_primitives::{
	node_features::FeatureIndex, CandidateDescriptorVersion, CandidateHash, CandidateReceiptV2,
	CoreIndex, HeadData,
};
use std::{
	collections::{BTreeMap, BTreeSet},
	future::Future,
	time::Duration,
};
use zombienet_configuration::shared::node::{Buildable, NodeConfigBuilder};
use zombienet_orchestrator::network::node::LogLineCountOptions;
use zombienet_sdk::{
	subxt::{
		self,
		backend::StreamOfResults,
		blocks::Block,
		config::{polkadot::PolkadotExtrinsicParamsBuilder, substrate::DigestItem},
		dynamic::{tx, Value},
		ext::scale_value::{At, Primitive, ValueDef},
		tx::TxStatus,
		utils::H256,
		OnlineClient, PolkadotConfig,
	},
	subxt_signer::sr25519::dev,
	AddCollatorOptions, LocalFileSystem, Network, NetworkConfigBuilder,
};

const SENDER: u32 = 2000;
const RECEIVER: u32 = 2001;
const THIRD: u32 = 2002;
const SENDER_COLLATOR: &str = "charlie";
const RECEIVER_COLLATOR: &str = "dave";
const SENDER_P2P_PORT: u16 = 30_500;
const RECEIVER_P2P_PORT: u16 = 30_501;
const RELAY_RPC_PORT: u16 = 30_510;
const SENDER_RPC_PORT: u16 = 30_511;
const RECEIVER_RPC_PORT: u16 = 30_512;
/// A full node of the sender chain that joins late, and the only one the receiver fetches from.
const LATE_NODE: &str = "eve";
const LATE_P2P_PORT: u16 = 30_502;
/// The late node's state pruning window, in blocks: short, so the test passes it quickly.
const LATE_PRUNING: u32 = 16;

/// The XCM channel `SENDER -> RECEIVER`, as the receiver names it.
fn in_channel() -> InChannelId {
	InChannelId { sender: SENDER.into(), domain: 0, num: 0 }
}

/// The XCM channel `SENDER -> RECEIVER`, as the sender names it.
fn out_channel() -> OutChannelId {
	OutChannelId { recipient: RECEIVER.into(), domain: 0, num: 0 }
}

fn flag(name: &str) -> bool {
	std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// The relay chain the network runs on: `SPEC_MSG_RELAY=westend`, else Rococo.
fn relay() -> &'static str {
	match std::env::var("SPEC_MSG_RELAY").as_deref() {
		Ok("westend") => "westend",
		Ok("rococo") | Err(_) => "rococo",
		Ok(other) => panic!("SPEC_MSG_RELAY must be rococo or westend, not {other}"),
	}
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_delivers_xcm_without_hrmp() -> Result<(), anyhow::Error> {
	let steps = std::env::var("SPEC_MSG_STEPS").unwrap_or_else(|_| "deliver,batch,limits".into());
	run_delivery_steps(&steps).await
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_delivers_through_a_sender_outage() -> Result<(), anyhow::Error> {
	run_delivery_steps("outage").await
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_backpressure() -> Result<(), anyhow::Error> {
	run_delivery_steps("backpressure").await
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_lane_handover() -> Result<(), anyhow::Error> {
	run_delivery_steps("handover").await
}

async fn run_delivery_steps(steps: &str) -> Result<(), anyhow::Error> {
	let step = |name: &str| steps.split(',').any(|s| s.trim() == name);
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);

	let (network, relay, sender, receiver) = if flag("SPEC_MSG_ATTACH") {
		log::info!("Attaching to standby network on ports {RELAY_RPC_PORT}..={RECEIVER_RPC_PORT}");
		let connect =
			|port| OnlineClient::<PolkadotConfig>::from_url(format!("ws://127.0.0.1:{port}"));
		(
			None,
			connect(RELAY_RPC_PORT).await?,
			connect(SENDER_RPC_PORT).await?,
			connect(RECEIVER_RPC_PORT).await?,
		)
	} else {
		let network = spawn_network(NetworkMode::Ordinary).await?;
		let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
		let sender: OnlineClient<PolkadotConfig> =
			network.get_node(SENDER_COLLATOR)?.wait_client().await?;
		let receiver: OnlineClient<PolkadotConfig> =
			network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;

		if flag("SPEC_MSG_STANDBY") {
			let start = (finalized_number(&sender).await?, finalized_number(&receiver).await?);
			wait_for("both chains to finalize a block", || {
				advanced(&sender, &receiver, (start.0 + 1, start.1 + 1))
			})
			.await?;
			log::info!(
				"Standby ready: {SENDER} and {RECEIVER} are producing blocks. \
				 Run with SPEC_MSG_ATTACH=1 in another terminal (Ctrl-C to stop)."
			);
			tokio::signal::ctrl_c().await?;
			network.destroy().await?;
			return Ok(());
		}
		(Some(network), relay, sender, receiver)
	};

	if hrmp_channel_open(&relay, SENDER, RECEIVER).await? {
		return Err(anyhow!("an HRMP channel {SENDER} -> {RECEIVER} exists"));
	}
	log::info!("No HRMP channel {SENDER} -> {RECEIVER} on the relay chain");

	let start_paused = steps.trim() == "backpressure" && network.is_some();
	let opening = open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0);
	if start_paused {
		tokio::try_join!(opening, sudo(&receiver, queue_call("pause_inbound_channel")))?;
	} else {
		opening.await?;
	}

	if step("deliver") {
		let mut from = finalized_number(&relay).await?;
		send_and_follow(&relay, &sender, &receiver).await?;
		let offset =
			call_at(&receiver, None, "RelayParentOffsetApi_relay_parent_offset", &[]).await?;
		let mut v3 = V3Receipts::default();
		check_fork_requires(&relay, &mut from, offset, &mut v3).await?;
		v3.check_included()?;
	}
	if step("batch") {
		send_batch_and_follow(&sender, &receiver).await?;
	}
	if step("limits") {
		largest_and_follow(&sender, &receiver).await?;
	}
	if step("outage") {
		match &network {
			Some(network) => outage_and_follow(network, &sender, &receiver).await?,
			None => log::info!("Attached: no network handle to pause a collator, skipping it"),
		}
	}
	if step("backpressure") {
		if !start_paused {
			sudo(&receiver, queue_call("pause_inbound_channel")).await?;
		}
		send_large_batch(&sender).await?;
		backpressure_and_follow(&sender, &receiver).await?;
	}

	if step("handover") {
		tokio::time::timeout(Duration::from_secs(300), handover_and_follow(&sender, &receiver))
			.await
			.map_err(|_| anyhow!("lane handover exceeded five minutes"))??;
	}

	let now = (finalized_number(&sender).await?, finalized_number(&receiver).await?);
	wait_for("both chains to finalize one more block with messaging live", || {
		advanced(&sender, &receiver, (now.0 + 1, now.1 + 1))
	})
	.await?;

	Ok(())
}

async fn handover_and_follow(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	// B accepts lane 1 while lane 0 is open, then A's open closes lane 0.
	let accepted = sudo_in_block(receiver, accept_call(SENDER, 1)).await?;
	let lanes =
		channel_map_at::<InChannelId, InChannelState>(receiver, "InChannels", accepted).await?;
	anyhow::ensure!(
		[0, 1].iter().all(|&num| lanes
			.get(&InChannelId { num, ..in_channel() })
			.is_some_and(|lane| lane.status == InboundStatus::Open)),
		"{RECEIVER} must hold lanes 0 and 1 open after accepting lane 1 early"
	);
	let opened = sudo_in_block(sender, open_call(RECEIVER, 1)).await?;
	let old = channel_map_at::<OutChannelId, OutChannelState>(sender, "OutChannels", opened)
		.await?
		.remove(&out_channel())
		.ok_or_else(|| anyhow!("missing outbound lane 0"))?;
	anyhow::ensure!(!old.want_open, "opening lane 1 did not close lane 0");
	wait_for("lane 0 to retire on both chains", || {
		lane_retired(sender, receiver, SENDER, RECEIVER, 0)
	})
	.await?;
	wait_opened(sender, receiver, RECEIVER, 1).await?;
	log::info!("Lane 0 retired and lane 1 is open");

	anyhow::ensure!(
		sent_count(sender, 1).await? == 0 &&
			channel_map::<InChannelId, InChannelState>(receiver, "InChannels")
				.await?
				.get(&InChannelId { num: 1, ..in_channel() })
				.is_some_and(|lane| lane.frontier == MmrFrontier::new()),
		"replacement lane must start with an empty stream"
	);
	let blocks = receiver.blocks().subscribe_finalized().await?;
	let (_, ids) = submit_sudo(sender, send_xcm_to(RECEIVER), true).await?;
	let [id] = ids.as_slice() else { return Err(anyhow!("expected one send on lane 1")) };
	check_destination(blocks, RECEIVER, &BTreeMap::from([(id.clone(), (SENDER, RECEIVER))])).await
}

/// Whether `from -> to` lane `lane` is gone on both chains: the receiver published its final ACK
/// and the sender applied it.
async fn lane_retired(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
	lane: u16,
) -> Result<bool, anyhow::Error> {
	let inbound = InChannelId { sender: from.into(), domain: 0, num: lane };
	let outbound = OutChannelId { recipient: to.into(), domain: 0, num: lane };
	Ok(!channel_map::<InChannelId, InChannelState>(receiver, "InChannels")
		.await?
		.contains_key(&inbound) &&
		!channel_map::<OutChannelId, OutChannelState>(sender, "OutChannels")
			.await?
			.contains_key(&outbound))
}

/// Send an XCM `SENDER -> RECEIVER` over the open channel and follow it to execution, logging
/// checkpoints 2 to 6.
async fn send_and_follow(
	relay: &OnlineClient<PolkadotConfig>,
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	log::info!("Sending an XCM {SENDER} -> {RECEIVER}");
	// Subscribe before sending and skip earlier blocks that may still be awaiting finality.
	let before_send = receiver.blocks().at(best_hash(receiver).await?).await?.number();
	let receiver_blocks = receiver.blocks().subscribe_finalized().await?;
	let sent = sender.blocks().at(sudo(sender, send_xcm_to(RECEIVER)).await?).await?;
	let root = committed_root(&sent)
		.ok_or_else(|| anyhow!("send block #{} commits no `StreamsRoot`", sent.number()))?;
	let id = event_field(&sent, "PolkadotXcm", "Sent", "message_id")
		.await?
		.map(|id| flatten(&id))
		.filter(|id| id.len() == 32)
		.map(|id| H256::from_slice(&id))
		.ok_or_else(|| anyhow!("no `PolkadotXcm::Sent` message id in the send block"))?;
	log::info!(
		"Checkpoint 2/6, send: {SENDER} block #{} holds `PolkadotXcm::Sent` with message id \
		 {id:?} and commits `StreamsRoot` {root:?} in its SPMS digest, its `Provides`",
		sent.number(),
	);
	let committed = committed_stream_roots(&sent).await?;
	let entries = committed.iter().map(|(stream, f)| (*stream, f.root().0)).collect();
	if streams_root(&entries).map(|r| r.0 .0) != Some(root.0) {
		return Err(anyhow!("{SENDER}'s stream state does not rebuild the committed root"));
	}

	// A bundle provides only its last root, so the relay records that root or a later one.
	let newest_from_send = || async {
		let newest: Option<H256> = call_at(
			relay,
			None,
			"ParachainHost_newest_included_provides",
			&ParaId::from(SENDER).encode(),
		)
		.await?;
		match newest {
			Some(newest) => committed_since(sender, newest, sent.number()).await,
			None => Ok(None),
		}
	};
	wait_for("the relay chain to hold a root from the send block on", || async {
		Ok(newest_from_send().await?.is_some())
	})
	.await?;
	let provided_by = newest_from_send().await?.unwrap_or_default();
	log::info!(
		"Checkpoint 3/6, relay: at relay block #{}, `newest_included_provides({SENDER})` is the \
		 root {SENDER} block #{provided_by} committed, at or after the send: its candidate was \
		 included and its `Provides` recorded",
		relay.blocks().at_latest().await?.number(),
	);

	follow_delivery(receiver, receiver_blocks, before_send, id, root, &committed).await?;
	Ok(())
}

/// XCMs in the batch: more than twice penpal's `MaxInboundMessagesPerItem`.
const BATCH: u64 = 20;
const MAX_PER_ITEM: u64 = 8;

/// Send `BATCH` XCMs `SENDER -> RECEIVER` in one block and follow them to execution. The
/// receiver's node binds the channel only at the batch's end; the runtime admits `MAX_PER_ITEM`
/// per block, so the blocks before the last end at cut endpoints whose lifts the node rebases.
/// Each of them is finalized, so the relay accepted its `Requires`.
async fn send_batch_and_follow(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	log::info!("Sending {BATCH} XCMs {SENDER} -> {RECEIVER} in one block");
	let stream = in_channel().sender_data_stream(RECEIVER.into()).1;
	let mut consumed = channel_map::<InChannelId, InChannelState>(receiver, "InChannels")
		.await?
		.get(&in_channel())
		.map(|state| state.frontier.leaf_count())
		.ok_or_else(|| anyhow!("{RECEIVER} has no inbound channel from {SENDER}"))?;
	let end = consumed + BATCH;
	let before_send = receiver.blocks().at(best_hash(receiver).await?).await?.number();
	let mut blocks = receiver.blocks().subscribe_finalized().await?;
	let calls = (0..BATCH).map(|_| send_xcm_to(RECEIVER)).collect::<Vec<_>>();
	let batch = batch_all(calls);
	let sent = sender.blocks().at(sudo(sender, batch).await?).await?;
	let mut ids = Vec::new();
	for event in sent.events().await?.iter() {
		let event = event?;
		if event.pallet_name() == "PolkadotXcm" && event.variant_name() == "Sent" {
			ids.extend(event.field_values()?.at("message_id").map(flatten));
		}
	}
	if ids.len() as u64 != BATCH {
		return Err(anyhow!(
			"{SENDER} block #{} sent {} XCMs, not {BATCH}",
			sent.number(),
			ids.len()
		));
	}
	log::info!("{SENDER} block #{} sent leaves {}..{end}", sent.number(), end - BATCH);

	let mut cuts = 0;
	let mut processed = Vec::new();
	let follow = async {
		while let Some(block) = blocks.next().await {
			let block = block?;
			if block.number() <= before_send {
				continue;
			}
			let record: ConsumptionRecord =
				call_at(receiver, Some(block.hash()), "SpecMsgApi_consumption_record", &[]).await?;
			let reached = record.entries.get(&ParaId::from(SENDER)).and_then(|streams| {
				streams
					.iter()
					.find_map(|(s, interval)| (*s == stream).then(|| interval.end.leaf_count()))
			});
			if let Some(reached) = reached {
				if reached - consumed > MAX_PER_ITEM {
					return Err(anyhow!(
						"{RECEIVER} block #{} consumed {consumed}..{reached}, over {MAX_PER_ITEM}",
						block.number(),
					));
				}
				if reached < end {
					cuts += 1;
				}
				log::info!(
					"{RECEIVER} block #{} consumed leaves {consumed}..{reached} and is finalized",
					block.number(),
				);
				consumed = reached;
			}
			processed.extend(delivered_ids(&block, &ids).await?);
			anyhow::ensure!(
				ids.starts_with(&processed),
				"the batch repeated or executed out of order"
			);
			if processed.len() == ids.len() {
				let next =
					blocks.next().await.ok_or_else(|| anyhow!("receiver finality ended"))??;
				anyhow::ensure!(
					delivered_ids(&next, &ids).await?.is_empty(),
					"a batch XCM executed again in finalized block #{}",
					next.number()
				);
				return Ok(());
			}
		}
		Err(anyhow!("receiver block subscription ended"))
	};
	tokio::time::timeout(Duration::from_secs(300), follow)
		.await
		.map_err(|_| anyhow!("the batch was not executed within 5 minutes"))??;

	// `pallet-xcm` may send a small leaf after the batch, which the last block can consume too.
	if consumed < end || cuts < 2 {
		return Err(anyhow!("consumed up to {consumed} of {end} with {cuts} cut blocks"));
	}
	log::info!(
		"All {BATCH} XCMs executed in order over {} consuming blocks, {cuts} of them cut short",
		cuts + 1,
	);
	Ok(())
}

/// XCMs the receiver holds when the sender's collator stops: several blocks' worth.
const BACKLOG: u64 = 32;

/// Send `BACKLOG` XCMs, and once the receiver consumed the first of them, so its node has
/// fetched them all, stop the sender chain's only collator. The receiver consumes the rest from
/// what its node holds, rebasing each block's lift locally, and the relay chain accepts those
/// blocks against the sender root it included before. Then resume the collator.
async fn outage_and_follow(
	network: &Network<LocalFileSystem>,
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	let start = inbound_count(receiver).await?;
	let end = start + BACKLOG;
	let mut blocks = receiver.blocks().subscribe_finalized().await?;
	let calls = (0..BACKLOG).map(|_| send_xcm_to(RECEIVER)).collect::<Vec<_>>();
	let batch = Value::unnamed_variant(
		"Utility",
		[Value::named_variant("batch_all", [("calls", Value::unnamed_composite(calls))])],
	);
	let ids = sudo_sent(sender, batch).await?;
	log::info!("{SENDER} sent leaves {start}..{end}");

	// Pause once the receiver's best block consumed some: its node fetched the whole backlog.
	let collator = network.get_node(SENDER_COLLATOR)?;
	let mut paused_at = start;
	for _ in 0..120 {
		paused_at = inbound_count(receiver).await?;
		if paused_at > start {
			break;
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
	if paused_at == start || paused_at == end {
		return Err(anyhow!(
			"{RECEIVER} consumed up to {paused_at} of {start}..{end} before a pause"
		));
	}
	collator.pause().await?;
	log::info!(
		"Paused {SENDER_COLLATOR}, {SENDER}'s only collator, with leaf {paused_at} consumed"
	);

	let mut processed = Vec::new();
	let follow = async {
		while let Some(block) = blocks.next().await {
			let block = block?;
			processed.extend(delivered_ids(&block, &ids).await?);
			if processed.len() == ids.len() {
				return Ok(block.number());
			}
		}
		Err(anyhow!("receiver block subscription ended"))
	};
	let followed = tokio::time::timeout(Duration::from_secs(240), follow).await;
	collator.resume().await?;
	let done = followed.map_err(|_| {
		anyhow!("{} of {BACKLOG} XCMs executed within 4 minutes of the outage", processed.len())
	})??;
	if processed != ids {
		return Err(anyhow!("the backlog executed out of order"));
	}
	log::info!(
		"While {SENDER_COLLATOR} was paused, {RECEIVER} consumed leaves {paused_at}..{end} from \
		 what its node held; all {BACKLOG} executed in order by block #{done}"
	);
	Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_delivers_across_collator_restarts() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let test = async {
		let network = spawn_network(NetworkMode::Restarts).await?;
		let source = network.get_node(SENDER_COLLATOR)?;
		let destination = network.get_node(RECEIVER_COLLATOR)?;
		let sender: OnlineClient<PolkadotConfig> = source.wait_client().await?;
		let receiver: OnlineClient<PolkadotConfig> = destination.wait_client().await?;
		open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;

		// Restart the receiver before it finalizes consuming the batch. Ids of sends in a retracted
		// block change when the sends are included again, so the batch is checked on finalized
		// stream counts.
		let end = sent_count(&sender, 0).await? + BACKLOG;
		let batch = batch_all((0..BACKLOG).map(|_| send_xcm_to(RECEIVER)).collect());
		let ids = sudo_sent(&sender, batch).await?;
		anyhow::ensure!(ids.len() as u64 == BACKLOG, "incomplete restart batch");
		let finalized = receiver.blocks().at_latest().await?.hash();
		let consumed = inbound_count_at(&receiver, finalized).await?;
		anyhow::ensure!(consumed < end, "{RECEIVER} finalized the whole batch before the restart");
		destination.restart(None).await?;
		let receiver: OnlineClient<PolkadotConfig> = destination.wait_client().await?;
		log::info!("Restarted {RECEIVER_COLLATOR} with leaves {consumed}..{end} not finalized");
		wait_for("the sender to finalize the batch", || async {
			let finalized = sender.blocks().at_latest().await?.hash();
			Ok(sent_count_at(&sender, 0, finalized).await? >= end)
		})
		.await?;
		wait_for(
			"the restarted receiver to finalize the whole stream with an empty queue",
			|| async {
				let sent =
					sent_count_at(&sender, 0, sender.blocks().at_latest().await?.hash()).await?;
				let finalized = receiver.blocks().at_latest().await?.hash();
				Ok(inbound_count_at(&receiver, finalized).await? == sent &&
					queued_at(&receiver, finalized).await? == 0)
			},
		)
		.await?;

		// With the receiver paused before the send, only the restarted sender can serve it.
		let mut blocks = receiver.blocks().subscribe_finalized().await?;
		destination.pause().await?;
		let (sent_at, ids) = submit_sudo(&sender, send_xcm_to(RECEIVER), true).await?;
		let [id] = ids.as_slice() else { return Err(anyhow!("expected one send before restart")) };
		source.restart(None).await?;
		let sender: OnlineClient<PolkadotConfig> = source.wait_client().await?;
		let sent = sender.blocks().at(sent_at).await?;
		log::info!("Sender reopened finalized send block #{} ({sent_at:#x})", sent.number());
		destination.resume().await?;
		let expected = BTreeMap::from([(id.clone(), "SpecMsg")]);
		let mut received = BTreeSet::new();
		wait_for_routed_messages(&mut blocks, &expected, &mut received).await?;
		wait_for_routed_messages(&mut blocks, &expected, &mut received).await
	};
	tokio::time::timeout(Duration::from_secs(600), test)
		.await
		.map_err(|_| anyhow!("collator restart test exceeded ten minutes"))?
}

/// Penpal's `MaxEncodedLeafSize`: the largest leaf a channel carries.
const MAX_LEAF: usize = 102_400;
/// The remark length that makes [`send_large_xcm_to`]'s leaf exactly `MAX_LEAF` bytes: the `Data`
/// envelope (5 bytes), the versioned XCM around the `Transact` (10), the remark call (5), and the
/// `SetTopic` penpal's `WithUniqueTopic` router appends (33).
const LARGEST_REMARK: usize = MAX_LEAF - 53;
/// XCMs in the limits step: more than one fetch response holds (1 MiB), and several blocks of the
/// receiver node's default byte budget.
const LARGEST_COUNT: u64 = 12;
/// The receiver node's default byte budget per block (`Budget::max_bytes`): two largest leaves.
const NODE_MAX_BYTES: usize = 256 * 1024;

/// Send one XCM a byte over the largest the channel carries, which the router refuses, then
/// `LARGEST_COUNT` of the largest. Check each leaf is exactly `MAX_LEAF` bytes, and follow them:
/// every receiver block consumes at most what the node's byte budget holds, is finalized, so the
/// relay accepted its `Requires`, and the queue settles them all.
async fn largest_and_follow(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	let before = sent_count(sender, 0).await?;
	let too_large = send_large_xcm_to(RECEIVER, 0, LARGEST_REMARK + 1);
	if !force_batch(sender, vec![too_large]).await?.is_empty() ||
		sent_count(sender, 0).await? != before
	{
		return Err(anyhow!("a leaf of {} bytes was sent", MAX_LEAF + 1));
	}
	log::info!("{SENDER}'s router refused an XCM whose leaf is {} bytes", MAX_LEAF + 1);

	let stream = in_channel().sender_data_stream(RECEIVER.into()).1;
	let mut consumed = inbound_count(receiver).await?;
	let end = consumed + LARGEST_COUNT;
	let before_send = receiver.blocks().at(best_hash(receiver).await?).await?.number();
	let mut blocks = receiver.blocks().subscribe_finalized().await?;
	let calls = (0..LARGEST_COUNT).map(|i| send_large_xcm_to(RECEIVER, i as u8, LARGEST_REMARK));
	let batch = Value::unnamed_variant(
		"Utility",
		[Value::named_variant("batch_all", [("calls", Value::unnamed_composite(calls))])],
	);
	let (hash, ids) = submit_sudo(sender, batch, true).await?;
	let sends: Vec<(StreamId, Vec<Vec<u8>>)> =
		call_at(sender, Some(hash), "SpecMsgApi_outbound_messages", &[]).await?;
	let leaves = sends
		.iter()
		.find_map(|(s, leaves)| (*s == out_channel().data_stream()).then_some(leaves))
		.ok_or_else(|| anyhow!("the send block holds no leaves on the channel"))?;
	if ids.len() as u64 != LARGEST_COUNT || leaves.iter().any(|leaf| leaf.len() != MAX_LEAF) {
		return Err(anyhow!(
			"sent {} XCMs with leaves of {:?} bytes, not {LARGEST_COUNT} of {MAX_LEAF}",
			ids.len(),
			leaves.iter().map(Vec::len).collect::<Vec<_>>(),
		));
	}
	log::info!("{SENDER} sent leaves {}..{end} of exactly {MAX_LEAF} bytes", end - LARGEST_COUNT);

	let per_block = (NODE_MAX_BYTES / MAX_LEAF) as u64;
	let mut cuts = 0;
	let follow = async {
		while let Some(block) = blocks.next().await {
			let block = block?;
			if block.number() <= before_send {
				continue;
			}
			let record: ConsumptionRecord =
				call_at(receiver, Some(block.hash()), "SpecMsgApi_consumption_record", &[]).await?;
			let reached = record.entries.get(&ParaId::from(SENDER)).and_then(|streams| {
				streams
					.iter()
					.find_map(|(s, interval)| (*s == stream).then(|| interval.end.leaf_count()))
			});
			let Some(reached) = reached else { continue };
			// Only the batch's leaves are the largest: `pallet-xcm` may add a small one after them.
			let largest = reached.min(end) - consumed.min(end);
			if largest > per_block {
				return Err(anyhow!(
					"{RECEIVER} block #{} consumed {largest} of the largest leaves, over the \
					 node's budget of {per_block}",
					block.number(),
				));
			}
			if reached < end {
				cuts += 1;
			}
			log::info!(
				"{RECEIVER} block #{} consumed leaves {consumed}..{reached} and is finalized",
				block.number(),
			);
			consumed = reached;
			if consumed >= end {
				return Ok(());
			}
		}
		Err(anyhow!("receiver block subscription ended"))
	};
	tokio::time::timeout(Duration::from_secs(300), follow)
		.await
		.map_err(|_| anyhow!("consumed up to {consumed} of {end} within 5 minutes"))??;
	if cuts < 2 {
		return Err(anyhow!("only {cuts} blocks were cut short by the node's byte budget"));
	}
	wait_for("the receiver's queue to settle every XCM", || async {
		Ok(queued(receiver).await? == 0)
	})
	.await?;
	log::info!(
		"All {LARGEST_COUNT} largest XCMs consumed over {} finalized blocks, at most {per_block} \
		 each, and settled",
		cuts + 1,
	);
	Ok(())
}

/// Bytes of each large XCM in the backpressure step: over half a message queue page, so each
/// takes a page.
const LARGE_XCM: usize = 60 * 1024;
/// Large XCMs that fill penpal's `MaxQueueFootprint` (48 pages), and a few more.
const LARGE_COUNT: usize = 56;
/// Penpal's `MaxQueueFootprint`.
const MAX_QUEUE_PAGES: u128 = 48;
/// Penpal's `MaxInFlight`.
const MAX_IN_FLIGHT: u64 = 128;

/// Fill the remaining credit while the receiver is paused, then resume and check fee recovery.
async fn backpressure_and_follow(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	wait_for("the paused receiver to reach its queue limit", || async {
		Ok(u128::from(queued(receiver).await?) >= MAX_QUEUE_PAGES)
	})
	.await?;
	fill_credit(sender, 0).await?;
	let raised = fee_factor(sender).await?;
	if raised <= FEE_FACTOR_ONE {
		return Err(anyhow!("the fee factor did not rise: {raised}"));
	}
	let held = queued(receiver).await?;
	if held == 0 {
		return Err(anyhow!("{RECEIVER}'s paused queue reads as empty"));
	}
	log::info!(
		"{SENDER} refuses sends with {MAX_IN_FLIGHT} in flight, fee factor {raised}; {RECEIVER} \
		 stopped consuming at leaf {} with {held} XCMs in its paused queue",
		inbound_count(receiver).await?,
	);

	// Ids of sends in a block that is later retracted change when the sends are included again,
	// so delivery is checked on the stream instead: the receiver consumes all of it, in order as
	// the PVF checks, and its queue for the channel settles every message.
	sudo(receiver, queue_call("resume_inbound_channel")).await?;
	log::info!("{RECEIVER} resumed its queue");
	let sent = sent_count(sender, 0).await?;
	let mut drained = false;
	for _ in 0..50 {
		let (consumed, queued) = (inbound_count(receiver).await?, queued(receiver).await?);
		log::info!("{RECEIVER} consumed {consumed} of {sent} leaves, {queued} XCMs in its queue");
		if consumed == sent && queued == 0 {
			drained = true;
			break;
		}
		tokio::time::sleep(Duration::from_secs(6)).await;
	}
	if !drained {
		return Err(anyhow!(
			"{RECEIVER} did not consume and settle {SENDER}'s stream in 5 minutes"
		));
	}
	log::info!("{RECEIVER} consumed all {sent} leaves and settled every XCM in its queue");

	wait_for("the sender to read that its window drained", || async {
		Ok(in_flight(sender, 0).await? <= MAX_IN_FLIGHT / 2)
	})
	.await?;
	sudo(sender, send_xcm_to(RECEIVER)).await?;
	let lowered = fee_factor(sender).await?;
	if lowered >= raised {
		return Err(anyhow!("the fee factor did not fall: {raised} then {lowered}"));
	}
	log::info!("A send with the window drained lowered the fee factor from {raised} to {lowered}");
	Ok(())
}

/// A call on the receiver's queue for `SENDER`'s domain-0 lanes.
fn queue_call(name: &str) -> Value {
	tx("SpecMessaging", name, vec![Value::u128(SENDER.into()), Value::u128(0)]).into_value()
}

async fn send_large_batch(sender: &OnlineClient<PolkadotConfig>) -> Result<(), anyhow::Error> {
	let mut large = 0;
	for start in (0..LARGE_COUNT).step_by(28) {
		let calls = (start..(start + 28).min(LARGE_COUNT))
			.map(|i| send_large_xcm_to(RECEIVER, i as u8, LARGE_XCM));
		large += force_batch(sender, calls.collect()).await?.len();
	}
	anyhow::ensure!(large == LARGE_COUNT, "expected {LARGE_COUNT} large sends, got {large}");
	log::info!("{SENDER} sent {large} XCMs of {LARGE_XCM} bytes");

	Ok(())
}

async fn fill_credit(
	sender: &OnlineClient<PolkadotConfig>,
	lane: u16,
) -> Result<(), anyhow::Error> {
	let mut refused = false;
	for _ in 0..40 {
		let room = MAX_IN_FLIGHT.saturating_sub(in_flight(sender, lane).await?);
		let sent =
			force_batch(sender, (0..room.max(1)).map(|_| send_xcm_to(RECEIVER)).collect()).await?;
		let in_flight = in_flight(sender, lane).await?;
		log::info!("{SENDER} sent {} small XCMs, {in_flight} in flight", sent.len());
		if in_flight > MAX_IN_FLIGHT {
			return Err(anyhow!("{in_flight} in flight, over the window of {MAX_IN_FLIGHT}"));
		}
		refused = sent.is_empty() && in_flight == MAX_IN_FLIGHT;
		if refused {
			break;
		}
	}
	if !refused {
		return Err(anyhow!("the sender never refused a send"));
	}
	Ok(())
}

fn batch_all(calls: Vec<Value>) -> Value {
	tx("Utility", "batch_all", vec![Value::unnamed_composite(calls)]).into_value()
}

/// Dispatch `calls` as root in one `Utility::force_batch`, in a best block; the ids of the XCMs
/// it sent.
async fn force_batch(
	sender: &OnlineClient<PolkadotConfig>,
	calls: Vec<Value>,
) -> Result<Vec<Vec<u8>>, anyhow::Error> {
	let batch = Value::unnamed_variant(
		"Utility",
		[Value::named_variant("force_batch", [("calls", Value::unnamed_composite(calls))])],
	);
	sudo_sent(sender, batch).await
}

/// The ids among `ids` that `block` executed successfully from the sender's channel, in order.
/// Any other outcome for a watched id is an error.
async fn delivered_ids(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	ids: &[Vec<u8>],
) -> Result<Vec<Vec<u8>>, anyhow::Error> {
	let mut delivered = Vec::new();
	for event in block.events().await?.iter() {
		let event = event?;
		if event.pallet_name() != "MessageQueue" {
			continue;
		}
		// Every settling event starts with the message id.
		let Ok(id) = <[u8; 32]>::decode(&mut event.field_bytes()) else { continue };
		if !ids.contains(&id.to_vec()) {
			continue;
		}
		anyhow::ensure!(
			event.variant_name() == "Processed",
			"XCM {:#x} at block #{}: {}",
			H256::from(id),
			block.number(),
			event.variant_name(),
		);
		let (_, origin, _, success) =
			<(H256, AggregateMessageOrigin, frame_support::weights::Weight, bool)>::decode_all(
				&mut event.field_bytes(),
			)?;
		anyhow::ensure!(
			origin == AggregateMessageOrigin::SpecMsg(in_channel().queue()) && success,
			"XCM {:#x} at block #{}: origin {origin:?}, success {success}",
			H256::from(id),
			block.number(),
		);
		delivered.push(id.to_vec());
	}
	Ok(delivered)
}

/// The leaves the receiver consumed from the sender's channel, at its best block.
async fn inbound_count(receiver: &OnlineClient<PolkadotConfig>) -> Result<u64, anyhow::Error> {
	inbound_count_at(receiver, best_hash(receiver).await?).await
}

async fn inbound_count_at(
	receiver: &OnlineClient<PolkadotConfig>,
	hash: H256,
) -> Result<u64, anyhow::Error> {
	channel_map_at::<InChannelId, InChannelState>(receiver, "InChannels", hash)
		.await?
		.get(&in_channel())
		.map(|state| state.frontier.leaf_count())
		.ok_or_else(|| anyhow!("{RECEIVER} has no inbound channel from {SENDER}"))
}

/// `FixedU128`'s one.
const FEE_FACTOR_ONE: u128 = 1_000_000_000_000_000_000;

/// The sender's delivery fee factor towards the receiver, at its best block.
async fn fee_factor(sender: &OnlineClient<PolkadotConfig>) -> Result<u128, anyhow::Error> {
	let query = subxt::dynamic::storage(
		"SpecMessaging",
		"DeliveryFeeFactor",
		vec![Value::u128(RECEIVER.into())],
	);
	let value = sender.storage().at(best_hash(sender).await?).fetch(&query).await?;
	match value {
		Some(value) => Ok(u128::decode(&mut &value.into_encoded()[..])?),
		None => Ok(FEE_FACTOR_ONE),
	}
}

/// The leaves the sender has sent on the channel, at its best block.
async fn sent_count(
	sender: &OnlineClient<PolkadotConfig>,
	lane: u16,
) -> Result<u64, anyhow::Error> {
	sent_count_at(sender, lane, best_hash(sender).await?).await
}

async fn sent_count_at(
	sender: &OnlineClient<PolkadotConfig>,
	lane: u16,
	hash: H256,
) -> Result<u64, anyhow::Error> {
	let stream = OutChannelId { num: lane, ..out_channel() }.data_stream();
	let frontiers: Vec<(StreamId, MmrFrontier)> =
		call_at(sender, Some(hash), "SpecMsgApi_outbound_frontiers", &[]).await?;
	Ok(frontiers
		.iter()
		.find_map(|(s, frontier)| (*s == stream).then(|| frontier.leaf_count()))
		.unwrap_or_default())
}

/// The messages the receiver's queue for the channel holds, at its best block.
async fn queued(receiver: &OnlineClient<PolkadotConfig>) -> Result<u64, anyhow::Error> {
	queued_at(receiver, best_hash(receiver).await?).await
}

async fn queued_at(
	receiver: &OnlineClient<PolkadotConfig>,
	hash: H256,
) -> Result<u64, anyhow::Error> {
	let Some(book) = queue_book_at(receiver, hash).await? else { return Ok(0) };
	book.at("message_count")
		.and_then(|count| count.as_u128())
		.map(|count| count as u64)
		.ok_or_else(|| anyhow!("no `message_count` in the queue's book"))
}

async fn queue_book_at(
	receiver: &OnlineClient<PolkadotConfig>,
	hash: H256,
) -> Result<Option<Value<u32>>, anyhow::Error> {
	let origin = Value::unnamed_variant(
		"SpecMsg",
		[Value::named_composite([
			("sender", Value::u128(SENDER.into())),
			("domain", Value::u128(0)),
		])],
	);
	let query = subxt::dynamic::storage("MessageQueue", "BookStateFor", vec![origin]);
	let book = receiver.storage().at(hash).fetch(&query).await?;
	book.map(|value| value.to_value()).transpose().map_err(Into::into)
}

/// The sender's leaves on the channel that the receiver has not confirmed, at its best block.
async fn in_flight(sender: &OnlineClient<PolkadotConfig>, lane: u16) -> Result<u64, anyhow::Error> {
	let sent = sent_count(sender, lane).await?;
	let up_to = channel_map::<OutChannelId, OutChannelState>(sender, "OutChannels")
		.await?
		.get(&OutChannelId { num: lane, ..out_channel() })
		.and_then(|state| state.register.as_ref().map(|applied| applied.register.up_to.0))
		.unwrap_or_default();
	Ok(sent.saturating_sub(up_to))
}

/// `PolkadotXcm::send` to `para` of a `Transact` of a `System::remark` of `len` bytes, which the
/// receiver weighs and then refuses at its barrier.
fn send_large_xcm_to(para: u32, tag: u8, len: usize) -> Value {
	// `System` is pallet 0 and `remark` its call 0 on penpal.
	let call = [vec![0u8, 0u8], vec![tag; len].encode()].concat();
	let transact = Value::named_variant(
		"Transact",
		[
			("origin_kind", Value::unnamed_variant("SovereignAccount", [])),
			("fallback_max_weight", Value::unnamed_variant("None", [])),
			("call", Value::named_composite([("encoded", Value::from_bytes(call))])),
		],
	);
	let message = Value::unnamed_variant("V5", [Value::unnamed_composite([transact])]);
	Value::unnamed_variant(
		"PolkadotXcm",
		[Value::named_variant("send", [("dest", sibling(para)), ("message", message)])],
	)
}

/// How the late node syncs the sender chain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Join {
	/// Major sync, executing every block.
	Full,
	/// Warp sync: state only from the warp target on.
	Warp,
}

/// A late sender-chain node that prunes state joins after an XCM was sent: the receiver executes
/// that XCM, then a fresh one. The node major-syncs and archives each block's sends while its
/// import notification pins the state.
///
/// The receiver's collator is paused from before the send until the late node holds the XCM, so
/// it is still unconsumed when the node is up. With discovery the receiver also finds the sender
/// collator, so this shows the late node archives (or seeds and backfills) the history, not that
/// the receiver fetched only from it.
#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_late_full_sync_node_serves_history() -> Result<(), anyhow::Error> {
	late_node_serves_history(Join::Full).await
}

/// As [`spec_msg_late_full_sync_node_serves_history`], but the node warp-syncs: it seeds its
/// archive at its finalized block and backfills the first XCM from the sender collator.
#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_late_warp_sync_node_serves_history() -> Result<(), anyhow::Error> {
	late_node_serves_history(Join::Warp).await
}

async fn late_node_serves_history(join: Join) -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let mut network = spawn_network(NetworkMode::Ordinary).await?;
	// Both late-node tests bind the same ports: free them before the next one starts.
	let result = late_node_steps(&mut network, join).await;
	network.destroy().await?;
	result
}

async fn late_node_steps(
	network: &mut Network<LocalFileSystem>,
	join: Join,
) -> Result<(), anyhow::Error> {
	let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
	let sender: OnlineClient<PolkadotConfig> =
		network.get_node(SENDER_COLLATOR)?.wait_client().await?;
	let receiver: OnlineClient<PolkadotConfig> =
		network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
	open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;
	// Discovery finds the sender collator, so the receiver would consume the XCM before the late
	// node exists, leaving it nothing to serve. Hold the receiver until the late node is up.
	let receiver_collator = network.get_node(RECEIVER_COLLATOR)?.clone();
	receiver_collator.pause().await?;
	let (hash, ids) = submit_sudo(&sender, send_xcm_to(RECEIVER), true).await?;
	let [id] = ids.as_slice() else { return Err(anyhow!("expected one historical XCM")) };
	let sent = sender.blocks().at(hash).await?.number();
	wait_for("the sender to finalize past the late node's pruning window", || async {
		Ok(finalized_number(&sender).await? > sent + LATE_PRUNING + 4)
	})
	.await?;

	add_sender_archive(network, join).await?;

	// Up means the XCM's block archived after a full sync, or backfilled after a warp sync.
	let up = match join {
		Join::Full => format!("Archived block #{sent} "),
		Join::Warp => "Backfilled ".to_string(),
	};
	let options = LogLineCountOptions::new(|n| n >= 1, Duration::from_secs(300), false);
	let late = network.get_node(LATE_NODE)?;
	if !late.wait_log_line_count_with_timeout(&up, false, options).await?.success() {
		receiver_collator.resume().await?;
		return Err(anyhow!("{LATE_NODE} never logged \"{up}\""));
	}
	receiver_collator.resume().await?;
	// The pause dropped the RPC connection to the receiver collator.
	let receiver: OnlineClient<PolkadotConfig> = receiver_collator.wait_client().await?;
	let blocks = receiver.blocks().subscribe_finalized().await?;

	check_destination(blocks, RECEIVER, &BTreeMap::from([(id.clone(), (SENDER, RECEIVER))]))
		.await?;
	log::info!("The historical XCM from block #{sent} was executed with {LATE_NODE} up");
	send_and_follow(&relay, &sender, &receiver).await?;

	Ok(())
}

async fn add_sender_archive(
	network: &mut Network<LocalFileSystem>,
	join: Join,
) -> anyhow::Result<()> {
	log::info!("Adding {LATE_NODE}, a {join:?}-syncing full node of {SENDER}");
	let mut args: Vec<zombienet_sdk::Arg> = vec![
		("-lsync=info,spec-msg=debug").into(),
		("--enable-spec-msg").into(),
		("--state-pruning", LATE_PRUNING.to_string().as_str()).into(),
		("--relay-chain-rpc-urls", "{{ZOMBIE:alice:ws_uri}}").into(),
	];
	if join == Join::Warp {
		args.push(("--sync=warp").into());
	}
	let options = AddCollatorOptions {
		is_validator: false,
		args,
		p2p_port: Some(LATE_P2P_PORT),
		..Default::default()
	};
	network.add_collator(LATE_NODE, options, SENDER).await?;
	Ok(())
}

async fn open_both_channels(
	relay: &OnlineClient<PolkadotConfig>,
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	capacity: u32,
) -> Result<(), anyhow::Error> {
	let alice = dev::alice();
	tokio::try_join!(
		open_spec_msg_channel(sender, receiver, SENDER, RECEIVER, 0),
		open_hrmp_channel(relay, SENDER, RECEIVER, capacity, 1024, &alice, 120),
	)?;
	wait_for_hrmp_snapshot(sender).await
}

async fn wait_for_hrmp_snapshot(
	sender: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	// The router reads the sender's relay snapshot, which can lag the relay's channel state.
	wait_for("the sender to observe its HRMP channel", || async {
		let query = subxt::dynamic::storage(
			"ParachainSystem",
			"RelevantMessagingState",
			Vec::<Value>::new(),
		);
		let Some(state) = sender.storage().at(best_hash(sender).await?).fetch(&query).await? else {
			return Ok(false);
		};
		let state = state.to_value()?;
		let channels = state
			.at("egress_channels")
			.ok_or_else(|| anyhow!("no egress channels in the sender's relay snapshot"))?;
		let ValueDef::Composite(channels) = &channels.value else {
			return Err(anyhow!("invalid egress channels in the sender's relay snapshot"));
		};
		let open = channels.values().any(|channel| {
			channel.at(0).and_then(|id| id.at(0)).and_then(|id| id.as_u128()) ==
				Some(RECEIVER.into())
		});
		Ok(open)
	})
	.await
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_routes_across_three_parachains() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let test = async {
		let network = spawn_network(NetworkMode::ThreeParachains).await?;
		let a: OnlineClient<PolkadotConfig> =
			network.get_node(SENDER_COLLATOR)?.wait_client().await?;
		let b: OnlineClient<PolkadotConfig> =
			network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
		let c: OnlineClient<PolkadotConfig> = network.get_node("eve")?.wait_client().await?;
		submit_open(&a, &b, SENDER, RECEIVER, 0).await?;
		submit_open(&a, &c, SENDER, THIRD, 0).await?;
		submit_open(&c, &b, THIRD, RECEIVER, 0).await?;
		tokio::try_join!(
			wait_opened(&a, &b, RECEIVER, 0),
			wait_opened(&a, &c, THIRD, 0),
			wait_opened(&c, &b, RECEIVER, 0),
		)?;

		let at_b = b.blocks().subscribe_finalized().await?;
		let at_c = c.blocks().subscribe_finalized().await?;
		let fanout = batch_all(vec![send_xcm_to(RECEIVER), send_xcm_to(THIRD)]);
		let ((_, from_a), (_, from_c)) = tokio::try_join!(
			submit_sudo(&a, fanout, true),
			submit_sudo(&c, send_xcm_to(RECEIVER), true)
		)?;
		let ([ab, ac], [cb]) = (from_a.as_slice(), from_c.as_slice()) else {
			return Err(anyhow!("expected two sends from {SENDER} and one from {THIRD}"));
		};
		let routes = BTreeMap::from([
			(ab.clone(), (SENDER, RECEIVER)),
			(ac.clone(), (SENDER, THIRD)),
			(cb.clone(), (THIRD, RECEIVER)),
		]);
		anyhow::ensure!(routes.len() == 3, "route probes must have distinct ids");
		tokio::try_join!(
			check_destination(at_b, RECEIVER, &routes),
			check_destination(at_c, THIRD, &routes)
		)?;
		Ok(())
	};
	tokio::time::timeout(Duration::from_secs(720), test)
		.await
		.map_err(|_| anyhow!("three-parachain routing exceeded twelve minutes"))?
}

async fn check_destination(
	mut blocks: StreamOfResults<Block<PolkadotConfig, OnlineClient<PolkadotConfig>>>,
	dest: u32,
	routes: &BTreeMap<Vec<u8>, (u32, u32)>,
) -> Result<(), anyhow::Error> {
	let expected = routes.values().filter(|(_, to)| *to == dest).count();
	let mut received = BTreeSet::new();
	while let Some(block) = blocks.next().await {
		let block = block?;
		let complete_before = received.len() == expected;
		for event in block.events().await?.iter() {
			let event = event?;
			if event.pallet_name() != "MessageQueue" || event.variant_name() != "Processed" {
				continue;
			}
			let (id, origin, _, success) =
				<(H256, AggregateMessageOrigin, frame_support::weights::Weight, bool)>::decode_all(
					&mut event.field_bytes(),
				)?;
			let Some(&(from, to)) = routes.get(id.as_bytes()) else { continue };
			let queue = InboundQueueId { sender: from.into(), domain: 0 };
			anyhow::ensure!(
				dest == to && origin == AggregateMessageOrigin::SpecMsg(queue),
				"XCM {id:#x} expected {from} -> {to}, got {origin:?} on {dest}"
			);
			anyhow::ensure!(success && received.insert(id), "failed or repeated XCM {id:#x}");
			log::info!(
				"XCM {id:#x} finalized on route {from} -> {dest} at block #{}",
				block.number()
			);
		}
		if complete_before {
			return Ok(());
		}
	}
	Err(anyhow!("finalized block subscription ended on {dest}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_drains_channels_closed_by_either_peer() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let test = async {
		let network = spawn_network(NetworkMode::Ordinary).await?;
		let a: OnlineClient<PolkadotConfig> =
			network.get_node(SENDER_COLLATOR)?.wait_client().await?;
		let b: OnlineClient<PolkadotConfig> =
			network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
		open_spec_msg_channel(&a, &b, SENDER, RECEIVER, 0).await?;
		open_spec_msg_channel(&b, &a, RECEIVER, SENDER, 0).await?;

		let at_a = InChannelId { sender: RECEIVER.into(), domain: 0, num: 0 };
		let reverse_start = channel_map::<InChannelId, InChannelState>(&a, "InChannels")
			.await?
			.get(&at_a)
			.ok_or_else(|| anyhow!("missing reverse channel"))?
			.frontier
			.leaf_count();
		let blocks_a = a.blocks().subscribe_finalized().await?;
		let blocks_b = b.blocks().subscribe_finalized().await?;
		let close = |name| {
			tx(
				"SpecMessaging",
				name,
				vec![Value::u128(RECEIVER.into()), Value::u128(0), Value::u128(0)],
			)
			.into_value()
		};
		// A closes both channels. Its forward send precedes the close marker in one batch.
		// B's reverse batch spans several receiver blocks, leaving data for A to drain.
		let at_sender = batch_all(vec![
			send_xcm_to(RECEIVER),
			close("close_channel"),
			close("close_inbound_channel"),
		]);
		// Leave time to submit the close when both cores are producing blocks.
		let count = 8 * MAX_PER_ITEM;
		let reverse = batch_all((0..count).map(|_| send_xcm_to(SENDER)).collect());
		let end = reverse_start + count;
		let mut best = a.blocks().subscribe_best().await?;
		let close_mid_batch = async {
			while let Some(block) = best.next().await {
				let states =
					channel_map_at::<InChannelId, InChannelState>(&a, "InChannels", block?.hash())
						.await?;
				if states
					.get(&at_a)
					.is_some_and(|s| s.frontier.leaf_count() >= reverse_start + MAX_PER_ITEM)
				{
					return submit_sudo(&a, at_sender, true).await;
				}
			}
			Err(anyhow!("receiver best stream ended"))
		};
		// XCM IDs can change when a best block is reorged. Follow the finalized send.
		let ((_, reverse_ids), (close_hash, forward_ids)) =
			tokio::try_join!(submit_sudo(&b, reverse, true), close_mid_batch)?;
		anyhow::ensure!(reverse_ids.len() as u64 == count);
		anyhow::ensure!(forward_ids.len() == 1);
		let states =
			channel_map_at::<InChannelId, InChannelState>(&a, "InChannels", close_hash).await?;
		let state = states.get(&at_a).ok_or_else(|| anyhow!("missing reverse channel at close"))?;
		let consumed = state.frontier.leaf_count();
		let close_number = a.blocks().at(close_hash).await?.number();
		anyhow::ensure!(
			state.status == InboundStatus::Closing && reverse_start < consumed && consumed < end,
			"receiver must close mid-batch: start {reverse_start}, at close {consumed}, end {end}"
		);
		log::info!(
			"Receiver close at finalized block #{close_number} ({close_hash:#x}): \
			 frontier {reverse_start} -> {consumed}, batch end {end}"
		);
		let observe = |client: OnlineClient<PolkadotConfig>,
		               source: OnlineClient<PolkadotConfig>,
		               from: u32,
		               dest: u32,
		               ids: Vec<Vec<u8>>,
		               mut blocks| async move {
			let expected: BTreeMap<_, _> = ids.iter().cloned().map(|id| (id, "SpecMsg")).collect();
			anyhow::ensure!(expected.len() == ids.len(), "duplicate sent XCM id");
			wait_for_routed_messages(&mut blocks, &expected, &mut BTreeSet::new()).await?;
			wait_for("the receiver to consume the close marker and retire the lane", || {
				lane_retired(&source, &client, from, dest, 0)
			})
			.await
		};
		tokio::try_join!(
			observe(b.clone(), a.clone(), SENDER, RECEIVER, forward_ids, blocks_b),
			observe(a, b, RECEIVER, SENDER, reverse_ids, blocks_a)
		)?;
		Ok(())
	};
	tokio::time::timeout(Duration::from_secs(600), test)
		.await
		.map_err(|_| anyhow!("channel close test exceeded ten minutes"))?
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_hrmp_cutover_and_rollback() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let test = async {
		let network = spawn_network(NetworkMode::Ordinary).await?;
		let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
		let sender: OnlineClient<PolkadotConfig> =
			network.get_node(SENDER_COLLATOR)?.wait_client().await?;
		let receiver: OnlineClient<PolkadotConfig> =
			network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
		open_both_channels(&relay, &sender, &receiver, 8).await?;

		let mut blocks = receiver.blocks().subscribe_finalized().await?;
		let mut expected = BTreeMap::new();
		let mut received = BTreeSet::new();
		let flag = |name: &'static str| {
			tx("SpecMessaging", name, vec![Value::u128(RECEIVER.into())]).into_value()
		};
		// No block boundary between A and the cutover: A is still in the sender's XCMP queue.
		let cutover =
			batch_all(vec![send_xcm_to(RECEIVER), flag("set_hrmp_closing"), send_xcm_to(RECEIVER)]);
		let (_, ids) = submit_sudo(&sender, cutover, true).await?;
		let [a, b] = ids.as_slice() else { return Err(anyhow!("expected two cutover sends")) };
		anyhow::ensure!(a != b, "cutover sends have the same id");
		expected.insert(a.clone(), "Sibling");
		expected.insert(b.clone(), "SpecMsg");
		wait_for_routed_messages(&mut blocks, &expected, &mut received).await?;

		let rollback = batch_all(vec![
			flag("clear_hrmp_closing"),
			send_xcm_to(RECEIVER),
			flag("set_hrmp_closing"),
		]);
		let (_, ids) = submit_sudo(&sender, rollback, true).await?;
		let [c] = ids.as_slice() else { return Err(anyhow!("expected one rollback send")) };
		anyhow::ensure!(expected.insert(c.clone(), "Sibling").is_none(), "duplicate send id");
		wait_for_routed_messages(&mut blocks, &expected, &mut received).await?;

		let channel = Value::named_composite([
			("sender", Value::u128(SENDER.into())),
			("recipient", Value::u128(RECEIVER.into())),
		]);
		let close = tx("Hrmp", "hrmp_close_channel", vec![channel]).into_value();
		let origin = Value::unnamed_variant(
			"ParachainsOrigin",
			[Value::unnamed_variant("Parachain", [Value::u128(SENDER.into())])],
		);
		sudo(
			&relay,
			batch_all(vec![
				tx("Utility", "dispatch_as_fallible", vec![origin, close]).into_value(),
				tx("Hrmp", "force_process_hrmp_close", vec![Value::u128(1)]).into_value(),
			]),
		)
		.await?;
		anyhow::ensure!(!hrmp_channel_open(&relay, SENDER, RECEIVER).await?, "HRMP still open");

		let (_, ids) = submit_sudo(&sender, send_xcm_to(RECEIVER), true).await?;
		let [d] = ids.as_slice() else { return Err(anyhow!("expected one send after closure")) };
		anyhow::ensure!(expected.insert(d.clone(), "SpecMsg").is_none(), "duplicate send id");
		wait_for_routed_messages(&mut blocks, &expected, &mut received).await
	};
	tokio::time::timeout(Duration::from_secs(600), test)
		.await
		.map_err(|_| anyhow!("HRMP cutover test exceeded ten minutes"))?
}

async fn cutover_network(
) -> Result<(Network<LocalFileSystem>, OnlineClient<PolkadotConfig>), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let network = spawn_network(NetworkMode::Restarts).await?;
	let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
	let sender: OnlineClient<PolkadotConfig> =
		network.get_node(SENDER_COLLATOR)?.wait_client().await?;
	let receiver: OnlineClient<PolkadotConfig> =
		network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
	open_both_channels(&relay, &sender, &receiver, 1).await?;

	Ok((network, sender))
}

/// Evidence for the cutover runbook: the relay HRMP channel is empty while the sender still queues
/// bytes for it, so an empty relay queue alone does not mean HRMP can close.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "operator evidence, run by hand"]
async fn spec_msg_hrmp_drain_with_sender_backlog() -> Result<(), anyhow::Error> {
	let test = async {
		let (network, sender) = cutover_network().await?;
		let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
		let source = network.get_node(SENDER_COLLATOR)?;
		let destination = network.get_node(RECEIVER_COLLATOR)?;
		// Fill the relay channel so the next HRMP send stays queued on the sender.
		destination.pause().await?;
		let (_, first) = submit_sudo(&sender, send_xcm_to(RECEIVER), true).await?;
		anyhow::ensure!(first.len() == 1, "expected one priming send");
		let channel = Value::named_composite([
			("sender", Value::u128(SENDER.into())),
			("recipient", Value::u128(RECEIVER.into())),
		]);
		let query = subxt::dynamic::storage("Hrmp", "HrmpChannels", vec![channel]);
		let wait_for_count = |count: u128| {
			let query = &query;
			let relay = &relay;
			async move {
				let mut heads = relay.blocks().subscribe_finalized().await?;
				while let Some(head) = heads.next().await {
					let head = head?;
					let channel = head
						.storage()
						.fetch(query)
						.await?
						.ok_or_else(|| anyhow!("missing HRMP channel"))?
						.to_value()?;
					if channel.at("msg_count").and_then(|v| v.as_u128()) == Some(count) {
						return Ok::<_, anyhow::Error>(head);
					}
				}
				Err(anyhow!("relay finality ended"))
			}
		};
		wait_for_count(1).await?;
		let flag = tx("SpecMessaging", "set_hrmp_closing", vec![Value::u128(RECEIVER.into())]);
		let (_, queued) =
			submit_sudo(&sender, batch_all(vec![send_xcm_to(RECEIVER), flag.into_value()]), true)
				.await?;
		anyhow::ensure!(queued.len() == 1, "expected one queued send");
		// Keep the sender's queued page in place while the receiver empties the relay channel.
		source.pause().await?;
		destination.resume().await?;
		let empty = wait_for_count(0).await?;
		source.resume().await?;
		let sender =
			OnlineClient::<PolkadotConfig>::from_url(format!("ws://127.0.0.1:{SENDER_RPC_PORT}"))
				.await?;
		let heads = subxt::dynamic::storage("Paras", "Heads", vec![Value::u128(SENDER.into())]);
		let head = empty
			.storage()
			.fetch(&heads)
			.await?
			.ok_or_else(|| anyhow!("missing sender head"))?;
		let header = Vec::<u8>::decode_all(&mut &head.into_encoded()[..])?;
		let sender_hash = H256::from(sp_crypto_hashing::blake2_256(&header));
		let paired = sender.blocks().at(sender_hash).await?;
		let closing = subxt::dynamic::storage(
			"SpecMessaging",
			"HrmpClosing",
			vec![Value::u128(RECEIVER.into())],
		);
		anyhow::ensure!(paired.storage().fetch(&closing).await?.is_some(), "sender left cutover");
		let status =
			subxt::dynamic::storage("XcmpQueue", "OutboundXcmpStatus", Vec::<Value>::new());
		let status = paired
			.storage()
			.fetch(&status)
			.await?
			.ok_or_else(|| anyhow!("missing XCMP status"))?
			.to_value()?;
		let Some(ValueDef::Composite(queues)) = status.at(0).map(|v| &v.value) else {
			return Err(anyhow!("invalid outbound queue list"));
		};
		let bytes = queues
			.values()
			.find(|q| q.at("recipient").at(0).and_then(|id| id.as_u128()) == Some(RECEIVER.into()))
			.and_then(|q| q.at("queued_bytes"))
			.and_then(|v| v.as_u128())
			.ok_or_else(|| anyhow!("missing outbound queue for {RECEIVER}"))?;
		anyhow::ensure!(bytes > 0, "sender queue drained before the relay snapshot");
		log::info!("Cutover drain snapshot at relay #{} {:#x}, sender #{} {sender_hash:#x}, {bytes} bytes queued",
			empty.number(), empty.hash(), paired.number());
		Ok(())
	};
	tokio::time::timeout(Duration::from_secs(600), test)
		.await
		.map_err(|_| anyhow!("sender backlog during cutover exceeded ten minutes"))?
}

/// Sender candidates that are backed but never included. The validators run Malus
/// `withhold-availability`: while the gate file holds the sender's included root, they withhold the
/// chunks of every sender candidate that provides another root. The receiver reads only included
/// roots, so it consumes nothing from the sender until the gate is removed, and then executes the
/// XCM once.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the malus binary"]
async fn spec_msg_waits_for_a_withheld_sender_candidate() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let control = tempfile::tempdir()?;
	let gate = control.path().join("withhold");
	let network = spawn_network(NetworkMode::Withhold { para: SENDER, gate: gate.clone() }).await?;
	let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
	let sender: OnlineClient<PolkadotConfig> =
		network.get_node(SENDER_COLLATOR)?.wait_client().await?;
	let receiver: OnlineClient<PolkadotConfig> =
		network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
	let newest = |relay: OnlineClient<PolkadotConfig>, at: Option<H256>| async move {
		call_at::<Option<H256>>(
			&relay,
			at,
			"ParachainHost_newest_included_provides",
			&ParaId::from(SENDER).encode(),
		)
		.await?
		.ok_or_else(|| anyhow!("{SENDER} has no included root"))
	};
	let test = async {
		open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;
		// The gate needs an included sender root before withholding the next send.
		send_and_follow(&relay, &sender, &receiver).await?;
		let baseline = newest(relay.clone(), None).await?;
		std::fs::write(&gate, baseline.0)?;
		anyhow::ensure!(
			newest(relay.clone(), None).await? == baseline,
			"sender root moved at the gate"
		);
		log::info!("Gate armed at {SENDER}'s included root {baseline:?}");

		let mut relay_blocks = relay.blocks().subscribe_finalized().await?;
		let mut receiver_blocks = receiver.blocks().subscribe_finalized().await?;
		let mut sender_blocks = sender.blocks().subscribe_finalized().await?;
		let before = inbound_count(&receiver).await?;
		// Finalized, so every fork that later carries the send descends from it.
		let floor = finalized_number(&sender).await?;
		let (sent, ids, extrinsic) =
			submit_sudo_tracked(&sender, send_xcm_to(RECEIVER), false).await?;
		let [id] = ids.as_slice() else { return Err(anyhow!("expected one send")) };
		// The send's id on every fork it was seen on; each fork's block entropy can change it.
		let mut fork_ids = BTreeSet::from([id.clone()]);
		let sent_at = sender.blocks().at(sent).await?.number();
		log::info!("Sent {id:?} at {SENDER} block #{sent_at} {sent:?} while withheld");

		// Hold the gate until a sender candidate that carries the send was backed at relay
		// block B and left unincluded at D, and a receiver candidate included in (B, D] with its
		// relay parent in [B, D) had not consumed the sent leaf. A candidate leaves by timing out
		// or, without an event, when a session change drains every candidate pending
		// availability: on short sessions the timeout never fires. Finalized relay blocks form one
		// branch, so every block below lies on it.
		let mut branch = BTreeMap::new();
		let mut backed = BTreeMap::new();
		let mut windows = Vec::new();
		let mut included = Vec::new();
		let withheld = async {
			loop {
				tokio::select! {
					block = relay_blocks.next() => {
						let block = block.ok_or_else(|| anyhow!("relay finality ended"))??;
						let number = block.number();
						branch.insert(block.hash(), number);
						for event in block.events().await?.iter() {
							let event = event?;
							if (event.pallet_name(), event.variant_name()) == ("Session", "NewSession") {
								windows.extend(std::mem::take(&mut backed).into_values().map(|b| (b, number)));
								continue;
							}
							if event.pallet_name() != "ParaInclusion" {
								continue;
							}
							let fields = event.field_values()?;
							let descriptor = fields.at(0).and_then(|r| r.at("descriptor"));
							let para = descriptor.and_then(|d| {
								d.at("para_id")
									.and_then(|id| id.at(0).or(Some(id)))
									.and_then(|v| v.as_u128())
							});
							let parent = descriptor
								.and_then(|d| d.at("relay_parent"))
								.map(|p| H256::from_slice(&flatten(p)));
							let head = fields.at(1).map(flatten).unwrap_or_default();
							let hash = H256::from(sp_crypto_hashing::blake2_256(&head));
							match (para.map(|p| p as u32), event.variant_name()) {
								(Some(SENDER), "CandidateBacked") => {
									if let Some(fork_id) = fork_send(&sender, hash, floor, extrinsic).await? {
										log::info!(
											"Relay #{number}: backed {SENDER} {hash:?} with the send as {:?}",
											H256::from_slice(&fork_id),
										);
										fork_ids.insert(fork_id);
										backed.insert(hash, number);
									}
								},
								(Some(SENDER), "CandidateTimedOut") => {
									if let Some(b) = backed.remove(&hash) {
										windows.push((b, number));
									}
								},
								(Some(SENDER), "CandidateIncluded") => {
									anyhow::ensure!(
										!backed.contains_key(&hash),
										"withheld {SENDER} candidate {hash:?} included at relay #{number}",
									);
									let root = newest(relay.clone(), Some(block.hash())).await?;
									anyhow::ensure!(
										root == baseline,
										"withheld root {root:?} was included at relay #{number}",
									);
								},
								(Some(RECEIVER), "CandidateIncluded") => {
									let parent = parent.ok_or_else(|| anyhow!("receipt without relay parent"))?;
									included.push((number, parent, hash));
								},
								_ => {},
							}
						}
						for &(b, d) in &windows {
							for &(r, parent, head) in &included {
								let Some(&p) = branch.get(&parent) else { continue };
								if !(b < r && r <= d && b <= p && p < d) {
									continue;
								}
								let states =
									channel_map_at::<InChannelId, InChannelState>(&receiver, "InChannels", head)
										.await?;
								let at = states.get(&in_channel()).map(|s| s.frontier.leaf_count());
								anyhow::ensure!(
									at == Some(before),
									"{RECEIVER} head {head:?} included at relay #{r} consumed up to {at:?}",
								);
								return Ok::<_, anyhow::Error>((b, d, r, p, head));
							}
						}
					},
					block = receiver_blocks.next() => {
						let block = block.ok_or_else(|| anyhow!("receiver finality ended"))??;
						let record: ConsumptionRecord = call_at(
							&receiver,
							Some(block.hash()),
							"SpecMsgApi_consumption_record",
							&[],
						)
						.await?;
						// Earlier finalized blocks may still show the baseline message consumed before the send.
						let past = record.entries.get(&ParaId::from(SENDER)).is_some_and(|streams| {
							streams.iter().any(|(_, i)| i.end.leaf_count() > before)
						});
						anyhow::ensure!(
							!past,
							"{RECEIVER} block #{} consumed {SENDER}'s withheld leaf",
							block.number(),
						);
					},
				}
			}
		};
		let (b, d, r, p, head) =
			tokio::time::timeout(Duration::from_secs(300), withheld).await.map_err(|_| {
				anyhow!(
					"no receiver inclusion inside a withheld window within 5 minutes: windows \
					 {windows:?}, {} still backed",
					backed.len(),
				)
			})??;
		log::info!(
			"Withheld: {SENDER}'s send backed at relay #{b}, dropped unincluded at #{d}; {RECEIVER} \
			 head {head:?} with relay parent #{p}, included at #{r}, had consumed {before} leaves"
		);
		// The relay drops a receiver candidate whose `Requires` it cannot match with a debug line.
		// Count it only where the target is shown to log.
		for validator in network.relaychain().nodes() {
			let name = validator.name();
			let logs = validator.logs().await?;
			anyhow::ensure!(
				logs.contains("runtime::inclusion-inherent") &&
					logs.contains("[process_inherent_data]"),
				"{name} does not log runtime::inclusion-inherent at debug"
			);
			let drops = logs
				.lines()
				.filter(|l| {
					l.contains("Dropping candidate") && l.contains(&format!("for para {RECEIVER}"))
				})
				.count();
			anyhow::ensure!(drops == 0, "{name} dropped {drops} {RECEIVER} candidates");
		}

		std::fs::remove_file(&gate)?;
		log::info!("Gate removed");
		// The send's block was abandoned with its candidates, and the pool re-includes the call.
		// The message id mixes in the block's intrablock entropy, so the canonical send can carry
		// another id.
		let canonical = async {
			while let Some(block) = sender_blocks.next().await {
				let block = block?;
				if let Some(id) = sent_by(&block, extrinsic).await? {
					return Ok((block.number(), id));
				}
			}
			Err(anyhow!("sender finality ended"))
		};
		let (canonical_at, canonical) = tokio::time::timeout(Duration::from_secs(300), canonical)
			.await
			.map_err(|_| anyhow!("the send did not finalize within 5 minutes of release"))??;
		log::info!("Send finalized at {SENDER} block #{canonical_at} with id {canonical:?}");
		fork_ids.insert(canonical.clone());
		let watched: Vec<_> = fork_ids.iter().cloned().collect();
		let mut executed = Vec::new();
		let mut after = 0;
		let released = async {
			while let Some(block) = receiver_blocks.next().await {
				let block = block?;
				executed.extend(delivered_ids(&block, &watched).await?);
				anyhow::ensure!(executed.len() <= 1, "the send executed twice: {executed:?}");
				if !executed.is_empty() {
					after += 1;
					// A few more blocks would show a second execution.
					if after > 3 {
						return Ok(());
					}
				}
			}
			Err(anyhow!("receiver finality ended"))
		};
		tokio::time::timeout(Duration::from_secs(300), released)
			.await
			.map_err(|_| anyhow!("the send was not executed within 5 minutes of release"))??;
		anyhow::ensure!(
			executed == [canonical.clone()],
			"executed {executed:?} of the send's ids {watched:?}, not the canonical one"
		);
		anyhow::ensure!(
			newest(relay.clone(), None).await? != baseline,
			"sender root never included"
		);
		log::info!("Released: {canonical:?} executed once");
		Ok(())
	};
	let result = tokio::time::timeout(Duration::from_secs(900), test).await;
	network.destroy().await?;
	result.map_err(|_| anyhow!("withheld sender test exceeded 15 minutes"))?
}

/// The send's message id on the fork from `head` down to just above block `floor`, if a block
/// there holds `extrinsic`. A withheld send block is abandoned and the signed extrinsic re-authored
/// on another fork, so the extrinsic hash identifies the send.
async fn fork_send(
	client: &OnlineClient<PolkadotConfig>,
	mut head: H256,
	floor: u32,
	extrinsic: H256,
) -> Result<Option<Vec<u8>>, anyhow::Error> {
	loop {
		let block = client.blocks().at(head).await?;
		if block.number() <= floor {
			return Ok(None);
		}
		if let Some(id) = sent_by(&block, extrinsic).await? {
			return Ok(Some(id));
		}
		head = block.header().parent_hash;
	}
}

/// The id of the XCM that `extrinsic` sent in `block`, if `block` holds it.
async fn sent_by(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	extrinsic: H256,
) -> Result<Option<Vec<u8>>, anyhow::Error> {
	for xt in block.extrinsics().await?.iter() {
		if xt.hash() != extrinsic {
			continue;
		}
		for event in xt.events().await?.iter() {
			let event = event?;
			if (event.pallet_name(), event.variant_name()) == ("PolkadotXcm", "Sent") {
				let id = event.field_values()?.at("message_id").map(flatten);
				return Ok(Some(id.ok_or_else(|| anyhow!("send without id"))?));
			}
		}
		return Err(anyhow!("send extrinsic in block {:?} sent no XCM", block.hash()));
	}
	Ok(None)
}

async fn wait_for_routed_messages(
	blocks: &mut StreamOfResults<Block<PolkadotConfig, OnlineClient<PolkadotConfig>>>,
	expected: &BTreeMap<Vec<u8>, &str>,
	received: &mut BTreeSet<Vec<u8>>,
) -> Result<(), anyhow::Error> {
	while let Some(block) = blocks.next().await {
		let block = block?;
		check_routed_block(&block, expected, received).await?;
		if received.len() == expected.len() {
			return Ok(());
		}
	}
	Err(anyhow!("destination block subscription ended"))
}

async fn check_routed_block(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	expected: &BTreeMap<Vec<u8>, &str>,
	received: &mut BTreeSet<Vec<u8>>,
) -> Result<(), anyhow::Error> {
	for event in block.events().await?.iter() {
		let event = event?;
		if event.pallet_name() != "MessageQueue" || event.variant_name() != "Processed" {
			continue;
		}
		let fields = event.field_values()?;
		let Some(id) = fields.at("id").map(flatten) else { continue };
		let Some(&route) = expected.get(&id) else { continue };
		let origin = fields.at("origin").ok_or_else(|| anyhow!("missing message origin"))?;
		anyhow::ensure!(
			matches!(&origin.value, ValueDef::Variant(v) if v.name == route),
			"expected {route} for {id:?}, got {origin:?}"
		);
		anyhow::ensure!(
			fields.at("success").and_then(|v| v.as_bool()) == Some(true),
			"execution failed for {id:?}"
		);
		anyhow::ensure!(received.insert(id.clone()), "repeated {id:?}");
		log::info!(
			"XCM 0x{} finalized via {route} at receiver block #{}",
			hex::encode(id),
			block.number()
		);
	}
	Ok(())
}

/// Samples per path.
const SAMPLES: usize = 10;

/// Samples per path: `SPEC_MSG_SAMPLES`, or [`SAMPLES`].
fn samples() -> usize {
	std::env::var("SPEC_MSG_SAMPLES")
		.ok()
		.and_then(|n| n.parse().ok())
		.unwrap_or(SAMPLES)
}

/// XCM delivery latency `SENDER -> RECEIVER`, spec-msg against HRMP, on one network.
///
/// Phase 1 sends over the spec-msg channel. Phase 2 force-opens an HRMP channel; the router then
/// prefers HRMP, so the same send goes over XCMP. Each phase sends one unmeasured message to
/// confirm the path, then [`SAMPLES`] messages one at a time, each processed before the next is
/// sent. A sample is the time from the sender block holding `PolkadotXcm::Sent` to the receiver
/// block holding the matching `MessageQueue::Processed`, in relay blocks between their relay
/// parents. Not in milliseconds: with slot-based authoring, block timestamps step in Aura slots.
///
/// A measurement, not a check: run it by hand with `--ignored`.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn spec_msg_vs_hrmp_latency() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);

	let network = spawn_network(NetworkMode::Ordinary).await?;
	let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
	let sender: OnlineClient<PolkadotConfig> =
		network.get_node(SENDER_COLLATOR)?.wait_client().await?;
	let receiver: OnlineClient<PolkadotConfig> =
		network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
	assert_para_throughput(
		&relay,
		10,
		[(ParaId::from(SENDER), 5..21), (ParaId::from(RECEIVER), 5..21)],
		[],
	)
	.await?;

	let inclusions = track_inclusions(relay.clone());
	open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;
	let send = || sudo(&sender, send_xcm_to(RECEIVER));
	let spec_msg = measure(&sender, &receiver, &inclusions, "SpecMsg", SENDER, send).await?;

	log::info!("Force-opening HRMP {SENDER} -> {RECEIVER}");
	open_hrmp_channel(&relay, SENDER, RECEIVER, 8, 1024, &dev::alice(), 120).await?;
	wait_for("the HRMP channel to open on the relay chain", || {
		hrmp_channel_open(&relay, SENDER, RECEIVER)
	})
	.await?;
	let hrmp = measure(&sender, &receiver, &inclusions, "Sibling", SENDER, send).await?;

	report("spec-msg", &spec_msg);
	report("HRMP", &hrmp);
	Ok(())
}

/// One delivery: relay blocks from send to processing.
#[derive(Clone, Copy, Debug)]
struct Sample {
	relay_blocks: u32,
	/// Relay parent of the send block.
	sent_relay: u32,
	/// Relay block that included the send block.
	included_relay: u32,
	/// Relay parent of the block that processed the message.
	processed_relay: u32,
	sent_block: u32,
	processed_block: u32,
}

/// The relay block number of each included candidate, by parachain and the number of the
/// candidate's head, which is the last block of its bundle; or why tracking stopped, since a
/// missed inclusion would make [`included_at`] report a later one.
type Inclusions = std::sync::Arc<std::sync::Mutex<Result<BTreeMap<(u32, u32), u32>, String>>>;

/// Record every `ParaInclusion::CandidateIncluded` on the relay chain's finalized blocks.
fn track_inclusions(relay: OnlineClient<PolkadotConfig>) -> Inclusions {
	let inclusions = Inclusions::new(std::sync::Mutex::new(Ok(BTreeMap::new())));
	let map = inclusions.clone();
	tokio::spawn(async move {
		let e = record_inclusions(&relay, &map).await.unwrap_err();
		*map.lock().unwrap() = Err(format!("inclusion tracking stopped: {e}"));
	});
	inclusions
}

async fn record_inclusions(
	relay: &OnlineClient<PolkadotConfig>,
	map: &Inclusions,
) -> Result<std::convert::Infallible, anyhow::Error> {
	let mut blocks = relay.blocks().subscribe_finalized().await?;
	while let Some(block) = blocks.next().await {
		let block = block?;
		for event in block.events().await?.iter() {
			let event = event?;
			if event.pallet_name() != "ParaInclusion" || event.variant_name() != "CandidateIncluded"
			{
				continue;
			}
			let fields = event.field_values()?;
			let para = fields.at(0).and_then(|r| r.at("descriptor")).and_then(|d| {
				d.at("para_id").and_then(|id| id.at(0).or(Some(id))).and_then(|v| v.as_u128())
			});
			// A head is the encoded header: the parent hash, then the compact block number.
			let number = fields.at(1).map(flatten).and_then(|head| {
				codec::Compact::<u32>::decode(&mut head.get(32..)?).ok().map(|n| n.0)
			});
			let (Some(para), Some(number)) = (para, number) else {
				return Err(anyhow!("undecodable inclusion at relay #{}", block.number()));
			};
			if let Ok(map) = map.lock().unwrap().as_mut() {
				map.insert((para as u32, number), block.number());
			}
		}
	}
	Err(anyhow!("the finalized block subscription ended"))
}

/// The relay block that included `para`'s block `number`: the first inclusion of a candidate
/// whose last block is `number` or later. Waits up to a minute for it to finalize.
async fn included_at(
	inclusions: &Inclusions,
	para: u32,
	number: u32,
) -> Result<u32, anyhow::Error> {
	for _ in 0..60 {
		{
			let tracked = inclusions.lock().unwrap();
			let map = tracked.as_ref().map_err(|e| anyhow!("{e}"))?;
			if let Some((_, relay)) = map.range((para, number)..=(para, u32::MAX)).next() {
				return Ok(*relay);
			}
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
	Err(anyhow!("no inclusion of {para} block #{number} seen"))
}

/// The longest the fork test sends traffic while waiting for a sender block to be reorged away:
/// `SPEC_MSG_FORK_SECS`, 1200 by default.
fn fork_secs() -> u64 {
	std::env::var("SPEC_MSG_FORK_SECS")
		.ok()
		.and_then(|s| s.parse().ok())
		.unwrap_or(1200)
}

/// What the fork test saw on the relay chain.
#[derive(Default)]
struct ForkLog {
	/// Every relay block imported, with its number and the sender heads it included.
	imported: BTreeMap<H256, (u32, Vec<[u8; 32]>)>,
	finalized: std::collections::BTreeSet<H256>,
	finalized_number: u32,
	/// `newest_included_provides(SENDER)` at best blocks, each distinct root once, in order.
	roots: Vec<H256>,
	/// Best blocks whose newest root was one seen before the latest: the receiver's root went
	/// back.
	backs: u32,
}

/// Relay blocks below the finalized height a block counts as settled at. A fork often re-includes
/// an abandoned block's candidate a block or two later.
const SETTLED_DEPTH: u32 = 3;

impl ForkLog {
	/// Up to `SETTLED_DEPTH` below the last finalized block: the relay blocks seen, those
	/// abandoned, those of them that included a sender candidate, and the sender heads they
	/// included that the final chain never did, each a sender block its chain reorged away.
	fn counts(&self) -> (usize, usize, usize, usize) {
		let settled_at = self.finalized_number.saturating_sub(SETTLED_DEPTH);
		let settled: Vec<_> = self.imported.iter().filter(|(_, (n, _))| *n <= settled_at).collect();
		let (finalized, abandoned): (Vec<_>, Vec<_>) =
			settled.iter().partition(|(hash, _)| self.finalized.contains(hash));
		let canonical: std::collections::BTreeSet<_> =
			finalized.iter().flat_map(|(_, (_, heads))| heads.iter()).collect();
		let with_inclusion = abandoned.iter().filter(|(_, (_, heads))| !heads.is_empty()).count();
		let dropped: std::collections::BTreeSet<_> = abandoned
			.iter()
			.flat_map(|(_, (_, heads))| heads.iter())
			.filter(|head| !canonical.contains(head))
			.collect();
		(settled.len(), abandoned.len(), with_inclusion, dropped.len())
	}
}

#[derive(Default)]
struct V3Receipts {
	verified: BTreeSet<CandidateHash>,
	included: BTreeSet<CandidateHash>,
}

impl V3Receipts {
	fn check_included(&self) -> anyhow::Result<()> {
		let count = self.verified.intersection(&self.included).count();
		anyhow::ensure!(
			count > 0,
			"no finalized inclusion of a V3 receiver candidate with verified Requires"
		);
		log::info!("Verified Requires for {count} included V3 receiver candidates");
		Ok(())
	}
}

struct BackedRead {
	receipt: CandidateReceiptV2<H256>,
	required: H256,
	newest: Option<H256>,
}

/// Read consuming receiver receipts and verify each requirement at its own submission context.
async fn backed_reads(
	relay: &OnlineClient<PolkadotConfig>,
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	relay_parent_offset: u32,
) -> anyhow::Result<Vec<BackedRead>> {
	let mut reads = Vec::new();
	for xt in block.extrinsics().await?.iter() {
		if xt.pallet_name()? != "ParaInherent" || xt.variant_name()? != "enter" {
			continue;
		}
		let inherent: polkadot_primitives::InherentData =
			DecodeAll::decode_all(&mut xt.field_bytes())?;
		for backed in inherent.backed_candidates {
			let candidate = backed.candidate();
			if candidate.descriptor.para_id() != RECEIVER.into() {
				continue;
			}
			let signals = candidate.commitments.ump_signals().map_err(|e| anyhow!("{e:?}"))?;
			let Some(required) = signals.requires().and_then(|set| set.get(SENDER.into())) else {
				continue;
			};
			let mut at = candidate.descriptor.scheduling_parent();
			if candidate.descriptor.version() == polkadot_primitives::CandidateDescriptorVersion::V3
			{
				for _ in 0..relay_parent_offset {
					at = relay.blocks().at(at).await?.header().parent_hash;
				}
			}
			let newest: Option<polkadot_primitives::StreamsRoot> = call_at(
				relay,
				Some(at),
				"ParachainHost_newest_included_provides",
				&ParaId::from(SENDER).encode(),
			)
			.await?;
			if newest.as_ref() != Some(required) {
				let window: Vec<polkadot_primitives::StreamsRoot> = call_at(
					relay,
					Some(at),
					"ParachainHost_recent_provides",
					&ParaId::from(SENDER).encode(),
				)
				.await?;
				anyhow::ensure!(
					window.contains(required),
					"receiver requires {required:?} outside the sender's window at {at:?}"
				);
			}
			reads.push(BackedRead {
				receipt: candidate.to_plain(),
				required: required.0,
				newest: newest.map(|root| root.0),
			});
		}
	}
	Ok(reads)
}

/// Check the receiver's Requires against the roots eligible at each submission parent.
async fn check_fork_requires(
	relay: &OnlineClient<PolkadotConfig>,
	checked_through: &mut u32,
	relay_parent_offset: u32,
	v3: &mut V3Receipts,
) -> anyhow::Result<(usize, usize)> {
	let mut block = relay.blocks().at_latest().await?;
	let finalized = block.number();
	let mut newest_count = 0;
	let mut older_count = 0;
	while block.number() > *checked_through {
		for event in block.events().await?.iter() {
			let event = event?;
			if event.pallet_name() == "ParaInclusion" && event.variant_name() == "CandidateIncluded"
			{
				let receipt = CandidateReceiptV2::<H256>::decode(&mut event.field_bytes())?;
				if receipt.descriptor.para_id() == RECEIVER.into() &&
					receipt.descriptor.version() == CandidateDescriptorVersion::V3
				{
					v3.included.insert(receipt.hash());
				}
			}
		}
		for read in backed_reads(relay, &block, relay_parent_offset).await? {
			if read.newest == Some(read.required) {
				newest_count += 1;
			} else {
				older_count += 1;
			}
			if read.receipt.descriptor.version() == CandidateDescriptorVersion::V3 {
				v3.verified.insert(read.receipt.hash());
			}
		}
		block = relay.blocks().at(block.header().parent_hash).await?;
	}
	*checked_through = finalized;
	Ok((newest_count, older_count))
}

/// Keep the receiver's original candidate unavailable, and every node of the sender offline, until
/// the relay includes the same sealed head under an older, still eligible sender root. Peers are
/// discovered, so no single peer can be cut off: the sender collator, the only node of the sender,
/// is paused once the relay backed its block with the second send, before the relay includes it.
/// So no node can serve the newer root the receiver then reads, and the retry needs no fetch.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the malus binary"]
async fn spec_msg_resubmits_a_sealed_head_under_an_older_root() -> anyhow::Result<()> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let control = tempfile::tempdir()?;
	let gate = control.path().join("withhold");
	let network =
		spawn_network(NetworkMode::Withhold { para: RECEIVER, gate: gate.clone() }).await?;
	let test = async {
		let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
		let sender: OnlineClient<PolkadotConfig> =
			network.get_node(SENDER_COLLATOR)?.wait_client().await?;
		let receiver: OnlineClient<PolkadotConfig> =
			network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
		open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;
		let offset =
			call_at(&receiver, None, "RelayParentOffsetApi_relay_parent_offset", &[]).await?;
		let mut blocks = relay.blocks().subscribe_finalized().await?;
		let delivered = receiver.blocks().subscribe_finalized().await?;
		// From here the validators withhold the receiver's candidates, so its first consuming
		// candidate stays unincluded.
		std::fs::write(&gate, [])?;
		let (sent, first_ids) = submit_sudo(&sender, send_xcm_to(RECEIVER), true).await?;
		let sent_end = sent_count_at(&sender, 0, sent).await?;
		anyhow::ensure!(sent_end > 0, "missing first send");
		// Version discovery can publish another root before the receiver reads the transfer.
		// Identify the sealed bundle by what it consumed, then take its root from the actual
		// receipt.
		let (first, first_root) = 'backed: loop {
			let block = blocks
				.next()
				.await
				.ok_or_else(|| anyhow!("relay finality ended before backing"))??;
			for read in backed_reads(&relay, &block, offset).await? {
				if read.receipt.descriptor.version() != CandidateDescriptorVersion::V3 ||
					read.newest != Some(read.required)
				{
					continue;
				}
				let lanes = channel_map_at::<InChannelId, InChannelState>(
					&receiver,
					"InChannels",
					read.receipt.descriptor.para_head(),
				)
				.await?;
				if lanes
					.get(&in_channel())
					.is_some_and(|lane| lane.frontier.leaf_count() >= sent_end)
				{
					break 'backed (read.receipt, read.required);
				}
			}
		};
		let head = first.descriptor.para_head();
		log::info!("Original receiver head {head:?} backed under {first_root:?}");
		// Backing needs the sender collator; inclusion and the receiver's read of the new root do
		// not. Pause it in between, so nothing can serve the root the receiver reads next.
		let collator = network.get_node(SENDER_COLLATOR)?;
		let mut best = relay.blocks().subscribe_best().await?;
		let (sent, second_ids) = submit_sudo(&sender, send_xcm_to(RECEIVER), false).await?;
		let second_root = committed_root(&sender.blocks().at(sent).await?)
			.ok_or_else(|| anyhow!("second send had no root"))?;
		anyhow::ensure!(first_root != second_root, "the sender root did not advance");
		let backed_at = tokio::time::timeout(Duration::from_secs(120), async {
			while let Some(block) = best.next().await {
				let block = block?;
				for event in block.events().await?.iter() {
					let event = event?;
					if event.pallet_name() != "ParaInclusion" ||
						event.variant_name() != "CandidateBacked"
					{
						continue;
					}
					let receipt = CandidateReceiptV2::<H256>::decode(&mut event.field_bytes())?;
					if receipt.descriptor.para_id() == SENDER.into() &&
						receipt.descriptor.para_head() == sent
					{
						return Ok(block.number());
					}
				}
			}
			Err(anyhow!("relay best block subscription ended"))
		})
		.await
		.map_err(|_| anyhow!("the relay never backed {SENDER}'s block {sent:?}"))??;
		collator.pause().await?;
		log::info!(
			"Paused {SENDER_COLLATOR}, {SENDER}'s only node, once relay #{backed_at} backed the \
			 block publishing {second_root:?}"
		);

		let mut retries = BTreeSet::new();
		'included: loop {
			let block = blocks
				.next()
				.await
				.ok_or_else(|| anyhow!("relay finality ended before retry"))??;
			for read in backed_reads(&relay, &block, offset).await? {
				let descriptor = &read.receipt.descriptor;
				if descriptor.para_head() == head &&
					descriptor.version() == CandidateDescriptorVersion::V3 &&
					descriptor.scheduling_parent() != first.descriptor.scheduling_parent() &&
					read.newest == Some(second_root)
				{
					anyhow::ensure!(read.required == first_root, "retry used an unexpected root");
					anyhow::ensure!(
						descriptor.relay_parent() == first.descriptor.relay_parent(),
						"execution parent changed"
					);
					if retries.is_empty() {
						std::fs::remove_file(&gate)?;
						log::info!("Retry of {head:?} used cached {first_root:?} with newest {second_root:?}");
					}
					retries.insert(read.receipt.hash());
				}
			}
			for event in block.events().await?.iter() {
				let event = event?;
				if event.pallet_name() == "ParaInclusion" &&
					event.variant_name() == "CandidateIncluded"
				{
					let receipt = CandidateReceiptV2::<H256>::decode(&mut event.field_bytes())?;
					if receipt.descriptor.para_id() == RECEIVER.into() &&
						receipt.descriptor.para_head() == head
					{
						anyhow::ensure!(
							retries.contains(&receipt.hash()),
							"included head without a verified older-root retry"
						);
						log::info!(
							"Older-root retry included at finalized relay #{}",
							block.number()
						);
						break 'included;
					}
				}
			}
		}
		collator.resume().await?;
		let ([first_id], [second_id]) = (first_ids.as_slice(), second_ids.as_slice()) else {
			return Err(anyhow!("expected one XCM from each send"));
		};
		let routes = BTreeMap::from([
			(first_id.clone(), (SENDER, RECEIVER)),
			(second_id.clone(), (SENDER, RECEIVER)),
		]);
		anyhow::ensure!(routes.len() == 2, "duplicate send IDs");
		check_destination(delivered, RECEIVER, &routes).await
	};
	let result = tokio::time::timeout(Duration::from_secs(600), test).await;
	network.destroy().await?;
	result.map_err(|_| anyhow!("older-root resubmission exceeded ten minutes"))?
}

/// Delivery through relay reorgs. The relay validators claim most slots as primary, so the relay
/// chain forks at most heights and reorgs revert sender inclusions. The sender sends XCMs until
/// the sender's chain reorged away a block a relay fork had included. Then the receiver
/// must consume and settle the whole stream: its frontier equals the sender's, so it consumed the
/// same leaves, in the same order.
#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_survives_relay_forks() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let network = spawn_network(NetworkMode::RelayForks).await?;
	let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
	let sender: OnlineClient<PolkadotConfig> =
		network.get_node(SENDER_COLLATOR)?.wait_client().await?;
	let receiver: OnlineClient<PolkadotConfig> =
		network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
	open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;

	let mut checked_through = finalized_number(&relay).await?;
	let (mut newest, mut older) = (0, 0);
	let mut v3 = V3Receipts::default();
	let offset = call_at(&receiver, None, "RelayParentOffsetApi_relay_parent_offset", &[]).await?;
	let log = std::sync::Arc::new(std::sync::Mutex::new(ForkLog::default()));
	let mut all = relay.blocks().subscribe_all().await?;
	let mut finalized = relay.blocks().subscribe_finalized().await?;
	let mut best = relay.blocks().subscribe_best().await?;
	let (l1, l2, l3, r3) = (log.clone(), log.clone(), log.clone(), relay.clone());
	tokio::spawn(async move {
		while let Some(Ok(block)) = all.next().await {
			let mut heads = Vec::new();
			if let Ok(events) = block.events().await {
				for event in events.iter().flatten() {
					if event.pallet_name() != "ParaInclusion" ||
						event.variant_name() != "CandidateIncluded"
					{
						continue;
					}
					let Ok(fields) = event.field_values() else { continue };
					let para = fields.at(0).and_then(|r| r.at("descriptor")).and_then(|d| {
						d.at("para_id")
							.and_then(|id| id.at(0).or(Some(id)))
							.and_then(|v| v.as_u128())
					});
					if para == Some(SENDER.into()) {
						if let Some(head) = fields.at(1) {
							heads.push(sp_crypto_hashing::blake2_256(&flatten(head)));
						}
					}
				}
			}
			l1.lock().unwrap().imported.insert(block.hash(), (block.number(), heads));
		}
	});
	tokio::spawn(async move {
		while let Some(Ok(block)) = finalized.next().await {
			let mut log = l2.lock().unwrap();
			log.finalized.insert(block.hash());
			log.finalized_number = log.finalized_number.max(block.number());
		}
	});
	tokio::spawn(async move {
		while let Some(Ok(block)) = best.next().await {
			let Ok(Some(root)) = call_at::<Option<H256>>(
				&r3,
				Some(block.hash()),
				"ParachainHost_newest_included_provides",
				&ParaId::from(SENDER).encode(),
			)
			.await
			else {
				continue;
			};
			let mut log = l3.lock().unwrap();
			if log.roots.last() == Some(&root) {
				continue;
			}
			if log.roots.contains(&root) {
				log.backs += 1;
				log::info!("Relay best #{}: the sender's newest root went back", block.number());
			} else {
				log.roots.push(root);
			}
		}
	});

	let report = |log: &ForkLog| {
		let (seen, abandoned, with_inclusion, dropped) = log.counts();
		format!(
			"{seen} relay blocks settled, {abandoned} abandoned, {with_inclusion} of those included \
			 a {SENDER} candidate, {dropped} {SENDER} heads reorged away; the newest root went back \
			 {} times",
			log.backs,
		)
	};
	let deadline = std::time::Instant::now() + Duration::from_secs(fork_secs());
	let mut batches = 0u32;
	loop {
		let (newest_in_batch, older_in_batch) =
			check_fork_requires(&relay, &mut checked_through, offset, &mut v3).await?;
		newest += newest_in_batch;
		older += older_in_batch;
		if log.lock().unwrap().counts().3 > 0 {
			break;
		}
		if std::time::Instant::now() >= deadline {
			return Err(anyhow!(
				"fork coverage incomplete after {} s ({newest} newest, {older} older Requires): {}",
				fork_secs(),
				report(&log.lock().unwrap()),
			));
		}
		match force_batch(&sender, (0..3).map(|_| send_xcm_to(RECEIVER)).collect()).await {
			Ok(_) => batches += 1,
			Err(error) => log::warn!("A batch of sends failed: {error}"),
		}
		tokio::time::sleep(Duration::from_secs(6)).await;
	}
	log::info!("After {batches} batches of 3 XCMs: {}", report(&log.lock().unwrap()));

	let stream = out_channel().data_stream();
	let mut delivered = None;
	for _ in 0..60 {
		let frontiers: Vec<(StreamId, MmrFrontier)> =
			call_at(&sender, Some(best_hash(&sender).await?), "SpecMsgApi_outbound_frontiers", &[])
				.await?;
		let sent = frontiers.into_iter().find_map(|(s, f)| (s == stream).then_some(f));
		let consumed = channel_map::<InChannelId, InChannelState>(&receiver, "InChannels")
			.await?
			.remove(&in_channel())
			.map(|state| state.frontier);
		if sent.is_some() && sent == consumed && queued(&receiver).await? == 0 {
			delivered = sent;
			break;
		}
		tokio::time::sleep(Duration::from_secs(5)).await;
	}
	let Some(frontier) = delivered else {
		return Err(anyhow!("{RECEIVER} did not consume and settle {SENDER}'s stream"));
	};
	// A head counted as reorged away early may be included later: count again once every block
	// seen has settled.
	let last = log.lock().unwrap().imported.values().map(|(n, _)| *n).max().unwrap_or_default();
	wait_for("every relay block seen to settle", || async {
		Ok(finalized_number(&relay).await? >= last + SETTLED_DEPTH)
	})
	.await?;
	let (newest_in_batch, older_in_batch) =
		check_fork_requires(&relay, &mut checked_through, offset, &mut v3).await?;
	newest += newest_in_batch;
	older += older_in_batch;
	anyhow::ensure!(newest + older > 0, "observed no receiver Requires during the relay forks");
	v3.check_included()?;
	let log = log.lock().unwrap();
	if log.counts().3 == 0 {
		return Err(anyhow!("once settled, no sender block was reorged away: {}", report(&log)));
	}
	log::info!(
		"Settled with {newest} newest and {older} older verified receiver Requires: {}",
		report(&log)
	);
	log::info!(
		"{RECEIVER} consumed {SENDER}'s stream to leaf {}, the same frontier the sender holds, \
		 and settled every XCM",
		frontier.leaf_count(),
	);
	Ok(())
}

/// Maximum time the bundle test sends traffic: `SPEC_MSG_BUNDLE_SECS`, 120 by default.
fn bundle_secs() -> u64 {
	std::env::var("SPEC_MSG_BUNDLE_SECS")
		.ok()
		.and_then(|s| s.parse().ok())
		.unwrap_or(120)
}

/// One finalized block seen by the bundle test: its number, its index in its PoV's bundle, and
/// whether its consumption record holds anything from `from`.
#[derive(Clone, Copy, Debug)]
struct BundleBlock {
	number: u32,
	index: Option<u8>,
	consumed: bool,
}

/// The block's index in its PoV's bundle, from the `BlockBundleInfo` pre-runtime digest.
fn bundle_index(block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>) -> Option<u8> {
	block.header().digest.logs.iter().find_map(|item| match item {
		DigestItem::PreRuntime(id, payload) if *id == CUMULUS_CONSENSUS_ID => {
			match CumulusDigestItem::decode_all(&mut &payload[..]).ok()? {
				CumulusDigestItem::BlockBundleInfo(info) => Some(info.index),
				_ => None,
			}
		},
		_ => None,
	})
}

/// The finalized blocks [`track_bundles`] has seen, or why it stopped: a block it could not read
/// would otherwise count as one that consumed nothing.
type BundleTracker = std::sync::Arc<std::sync::Mutex<Result<Vec<BundleBlock>, String>>>;

/// Record every finalized block of `client` with its bundle index and whether it consumed from
/// `from`.
fn track_bundles(client: OnlineClient<PolkadotConfig>, from: u32) -> BundleTracker {
	let seen = BundleTracker::new(std::sync::Mutex::new(Ok(Vec::new())));
	let out = seen.clone();
	tokio::spawn(async move {
		let e = record_bundles(&client, from, &out).await.unwrap_err();
		*out.lock().unwrap() = Err(format!("bundle tracking stopped: {e}"));
	});
	seen
}

async fn record_bundles(
	client: &OnlineClient<PolkadotConfig>,
	from: u32,
	out: &BundleTracker,
) -> Result<std::convert::Infallible, anyhow::Error> {
	let mut blocks = client.blocks().subscribe_finalized().await?;
	while let Some(block) = blocks.next().await {
		let block = block?;
		let record: ConsumptionRecord =
			call_at(client, Some(block.hash()), "SpecMsgApi_consumption_record", &[])
				.await
				.map_err(|e| {
					anyhow!("consumption record of #{} ({:?}): {e}", block.number(), block.hash())
				})?;
		let consumed = record
			.entries
			.get(&ParaId::from(from))
			.is_some_and(|streams| !streams.is_empty());
		let entry = BundleBlock { number: block.number(), index: bundle_index(&block), consumed };
		if let Ok(seen) = out.lock().unwrap().as_mut() {
			seen.push(entry);
		}
	}
	Err(anyhow!("the finalized block subscription ended"))
}

/// The blocks `tracker` has seen, or its error.
fn seen_blocks(tracker: &BundleTracker) -> Result<Vec<BundleBlock>, anyhow::Error> {
	tracker.lock().unwrap().clone().map_err(|e| anyhow!("{e}"))
}

/// Split `blocks`, in number order, into PoV bundles: a new bundle starts at index 0 or at a
/// block without a bundle index.
fn bundles(blocks: &[BundleBlock]) -> Vec<Vec<BundleBlock>> {
	let mut sorted = blocks.to_vec();
	sorted.sort_by_key(|b| b.number);
	let mut out: Vec<Vec<BundleBlock>> = Vec::new();
	for block in sorted {
		match (block.index, out.last_mut()) {
			(Some(i), Some(last)) if i > 0 => last.push(block),
			_ => out.push(vec![block]),
		}
	}
	out
}

/// The bundles seen whole: the next bundle's first block ends one, and the first bundle seen may
/// have started before tracking did.
fn completed_bundles(blocks: &[BundleBlock]) -> Vec<Vec<BundleBlock>> {
	let mut all = bundles(blocks);
	all.pop();
	all.retain(|bundle| bundle[0].index.unwrap_or(0) == 0);
	all
}

/// Observe candidates on both cores in the same finalized relay block for each endpoint.
async fn assert_multicore_inclusions(relay: &OnlineClient<PolkadotConfig>) -> anyhow::Result<()> {
	let mut blocks = relay.blocks().subscribe_finalized().await?;
	let mut pending = BTreeSet::from([ParaId::from(SENDER), ParaId::from(RECEIVER)]);
	let observe = async {
		while let Some(block) = blocks.next().await {
			let block = block?;
			let mut cores = BTreeMap::<_, BTreeSet<CoreIndex>>::new();
			for event in block.events().await?.iter() {
				let event = event?;
				if event.pallet_name() == "ParaInclusion" &&
					event.variant_name() == "CandidateIncluded"
				{
					let (receipt, _, core) =
						<(CandidateReceiptV2<H256>, HeadData, CoreIndex)>::decode(
							&mut event.field_bytes(),
						)?;
					let para = receipt.descriptor.para_id();
					let used = cores.entry(para).or_default();
					used.insert(core);
					if used.len() == 2 && pending.remove(&para) {
						log::info!("Relay #{} included {para} on cores {:?}", block.number(), used);
					}
				}
			}
			if pending.is_empty() {
				return Ok(());
			}
		}
		Err(anyhow!("finalized relay block subscription ended"))
	};
	tokio::time::timeout(Duration::from_secs(240), observe)
		.await
		.map_err(|_| anyhow!("no two-core inclusion for {pending:?}"))?
}

/// Only a bundle's first block consumes. The receiver must build bundles of several blocks that
/// consume in block 0 alone, and drain a backlog over several bundles; the sender reads the
/// receiver's register in block 0 alone. The receiver must consume and settle the whole stream.
#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_consumes_in_each_bundles_first_block() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let network = spawn_network(NetworkMode::Ordinary).await?;
	let sender: OnlineClient<PolkadotConfig> =
		network.get_node(SENDER_COLLATOR)?.wait_client().await?;
	let receiver: OnlineClient<PolkadotConfig> =
		network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
	open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;

	let relay = network.get_node("alice")?.wait_client().await?;
	assert_multicore_inclusions(&relay).await?;

	let consuming = track_bundles(receiver.clone(), SENDER);
	let reading = track_bundles(sender.clone(), RECEIVER);
	let deadline = std::time::Instant::now() + Duration::from_secs(bundle_secs());
	let mut batches = 0u32;
	while std::time::Instant::now() < deadline {
		let consumed = completed_bundles(&seen_blocks(&consuming)?);
		let read = completed_bundles(&seen_blocks(&reading)?);
		if consumed.iter().any(|bundle| bundle.len() > 1 && bundle[0].consumed) &&
			consumed.iter().filter(|bundle| bundle[0].consumed).count() >= 2 &&
			read.iter().any(|bundle| bundle[0].consumed)
		{
			break;
		}
		match force_batch(&sender, (0..20).map(|_| send_xcm_to(RECEIVER)).collect()).await {
			Ok(_) => batches += 1,
			Err(error) => log::warn!("A batch of sends failed: {error}"),
		}
		tokio::time::sleep(Duration::from_secs(6)).await;
	}
	log::info!("Sent {batches} batches of 20 XCMs; waiting for delivery");

	let stream = out_channel().data_stream();
	let mut delivered = false;
	for _ in 0..60 {
		let frontiers: Vec<(StreamId, MmrFrontier)> =
			call_at(&sender, Some(best_hash(&sender).await?), "SpecMsgApi_outbound_frontiers", &[])
				.await?;
		let sent = frontiers.into_iter().find_map(|(s, f)| (s == stream).then_some(f));
		let consumed = channel_map::<InChannelId, InChannelState>(&receiver, "InChannels")
			.await?
			.remove(&in_channel())
			.map(|state| state.frontier);
		if sent.is_some() && sent == consumed && queued(&receiver).await? == 0 {
			delivered = true;
			break;
		}
		tokio::time::sleep(Duration::from_secs(5)).await;
	}

	// Per chain: no later block of a bundle consumed; how many whole bundles had several blocks
	// with block 0 consuming, and how many consumed at all.
	let check = |name: &str, blocks: &[BundleBlock]| -> Result<(usize, usize), anyhow::Error> {
		if let Some(late) = blocks.iter().find(|b| b.consumed && b.index.unwrap_or(0) > 0) {
			return Err(anyhow!(
				"{name}: block #{} consumed at bundle index {:?}",
				late.number,
				late.index
			));
		}
		let whole = completed_bundles(blocks);
		let multi = whole.iter().filter(|b| b.len() > 1 && b[0].consumed).count();
		let consuming = whole.iter().filter(|b| b[0].consumed).count();
		log::info!(
			"{name}: {} finalized blocks, {} whole bundles; {consuming} consumed, {multi} of them \
			 with several blocks",
			blocks.len(),
			whole.len(),
		);
		Ok((multi, consuming))
	};
	let (multi, consuming) =
		check(&format!("{RECEIVER}, consuming {SENDER}'s channel"), &seen_blocks(&consuming)?)?;
	let (_, reading) =
		check(&format!("{SENDER}, reading {RECEIVER}'s register"), &seen_blocks(&reading)?)?;
	if multi == 0 {
		return Err(anyhow!("no {RECEIVER} bundle of several blocks consumed in its block 0"));
	}
	if consuming < 2 {
		return Err(anyhow!("{RECEIVER} drained the backlog in fewer than two bundles"));
	}
	if reading == 0 {
		return Err(anyhow!("{SENDER} read no register of {RECEIVER}"));
	}
	if !delivered {
		return Err(anyhow!("{RECEIVER} did not consume and settle {SENDER}'s stream"));
	}
	log::info!("{RECEIVER} consumed and settled all of {SENDER}'s stream");
	Ok(())
}

/// Send one warm-up message that must arrive under `origin`, then [`SAMPLES`] measured ones.
/// Samples of delivery from `from`, whose `send` returns the finalized block that sent one XCM.
async fn measure<F: Future<Output = Result<H256, anyhow::Error>>>(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	inclusions: &Inclusions,
	origin: &str,
	from: u32,
	send: impl Fn() -> F,
) -> Result<Vec<Sample>, anyhow::Error> {
	// The path can lag the channel state by a block or two: retry the warm-up until it arrives
	// under the expected origin.
	let mut warmed_up = false;
	for attempt in 1..=5 {
		let sample = deliver(sender, receiver, inclusions, from, send()).await?;
		if sample.1 == origin {
			warmed_up = true;
			break;
		}
		log::info!("Warm-up {attempt} arrived under {}, expected {origin}", sample.1);
	}
	if !warmed_up {
		return Err(anyhow!("messages never arrived under {origin}"));
	}
	let mut samples = Vec::with_capacity(self::samples());
	for i in 1..=self::samples() {
		let (sample, arrived) = deliver(sender, receiver, inclusions, from, send()).await?;
		if arrived != origin {
			return Err(anyhow!("sample {i} arrived under {arrived}, expected {origin}"));
		}
		log::info!(
			"{origin} sample {i}: {} relay blocks; sent #{} (relay parent #{}), included at relay #{}, \
			 processed #{} (relay parent #{})",
			sample.relay_blocks,
			sample.sent_block,
			sample.sent_relay,
			sample.included_relay,
			sample.processed_block,
			sample.processed_relay,
		);
		samples.push(sample);
	}
	Ok(samples)
}

/// Send one XCM and wait for it to be processed. Returns the sample and the origin it arrived
/// under.
async fn deliver(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	inclusions: &Inclusions,
	from: u32,
	send: impl Future<Output = Result<H256, anyhow::Error>>,
) -> Result<(Sample, String), anyhow::Error> {
	// Subscribe first: the message may be processed before the send is finalized.
	let mut arrivals = receiver.blocks().subscribe_finalized().await?;
	let sent_in = sender.blocks().at(send.await?).await?;
	let id = event_field(&sent_in, "PolkadotXcm", "Sent", "message_id")
		.await?
		.map(|id| flatten(&id))
		.ok_or_else(|| anyhow!("no `PolkadotXcm::Sent` in the send block"))?;
	let sent_relay = relay_parent(&sent_in).await?;

	let wait = async {
		while let Some(block) = arrivals.next().await {
			let block = block?;
			for event in block.events().await?.iter() {
				let event = event?;
				if event.pallet_name() != "MessageQueue" || event.variant_name() != "Processed" {
					continue;
				}
				let fields = event.field_values()?;
				if fields.at("id").map(flatten) != Some(id.clone()) {
					continue;
				}
				if format!("{fields:?}").contains("Bool(false)") {
					return Err(anyhow!("message processed but failed: {fields:?}"));
				}
				let origin = match fields.at("origin").map(|origin| &origin.value) {
					Some(ValueDef::Variant(variant)) => variant.name.clone(),
					_ => return Err(anyhow!("no origin in {fields:?}")),
				};
				let processed_relay = relay_parent(&block).await?;
				let sample = Sample {
					relay_blocks: processed_relay.saturating_sub(sent_relay),
					sent_relay,
					included_relay: included_at(inclusions, from, sent_in.number()).await?,
					processed_relay,
					sent_block: sent_in.number(),
					processed_block: block.number(),
				};
				return Ok((sample, origin));
			}
		}
		Err(anyhow!("receiver block subscription ended"))
	};
	tokio::time::timeout(Duration::from_secs(180), wait)
		.await
		.map_err(|_| anyhow!("message not processed within 3 minutes"))?
}

/// The first `pallet::variant` event's `field` in `block`.
async fn event_field(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	pallet: &str,
	variant: &str,
	field: &str,
) -> Result<Option<Value<u32>>, anyhow::Error> {
	for event in block.events().await?.iter() {
		let event = event?;
		if event.pallet_name() == pallet && event.variant_name() == variant {
			return Ok(event.field_values()?.at(field).cloned());
		}
	}
	Ok(None)
}

/// A block's relay parent number.
async fn relay_parent(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
) -> Result<u32, anyhow::Error> {
	let query = subxt::dynamic::storage(
		"ParachainSystem",
		"LastRelayChainBlockNumber",
		Vec::<Value>::new(),
	);
	let value = block
		.storage()
		.fetch(&query)
		.await?
		.ok_or_else(|| anyhow!("ParachainSystem::LastRelayChainBlockNumber is empty"))?;
	Ok(u32::decode(&mut &value.into_encoded()[..])?)
}

/// All integers in `value`, depth first, as bytes: a byte array or hash of any nesting.
fn flatten(value: &Value<u32>) -> Vec<u8> {
	match &value.value {
		ValueDef::Primitive(Primitive::U128(n)) => vec![*n as u8],
		ValueDef::Composite(composite) => composite.values().flat_map(flatten).collect(),
		_ => Vec::new(),
	}
}

/// Log min, median, p80 (nearest rank) and max of `samples`: the total by time and by relay
/// blocks, and the relay blocks split into sender inclusion (send relay parent to inclusion) and
/// receiver pickup (inclusion to the processing block's relay parent).
fn report(path: &str, samples: &[Sample]) {
	fn stats(name: &str, mut values: Vec<i64>) -> String {
		values.sort();
		let rank = |p: usize| values[(values.len() * p).div_ceil(100).max(1) - 1];
		format!(
			"{name} min {} p50 {} p80 {} max {} {values:?}",
			values[0],
			rank(50),
			rank(80),
			values[values.len() - 1]
		)
	}
	let of = |f: fn(&Sample) -> i64| samples.iter().map(f).collect::<Vec<_>>();
	log::info!("{path}: {}", stats("relay blocks", of(|s| s.relay_blocks.into())));
	log::info!(
		"{path}: {}",
		stats("inclusion", of(|s| s.included_relay as i64 - s.sent_relay as i64))
	);
	log::info!(
		"{path}: {}",
		stats("pickup", of(|s| s.processed_relay as i64 - s.included_relay as i64))
	);
}

/// Wait until both chains' finalized blocks hold the open lane `lane` of `from -> to`. The open is
/// seen first on best blocks, which a reorg can drop: a step that reads finalized state, or a send
/// that must land after the open, waits for this.
async fn wait_open_finalized(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
	lane: u16,
) -> Result<(), anyhow::Error> {
	let outbound = OutChannelId { recipient: to.into(), domain: 0, num: lane };
	let inbound = InChannelId { sender: from.into(), domain: 0, num: lane };
	wait_for("both chains to finalize the open channel", || async {
		let at = sender.blocks().at_latest().await?.hash();
		let out =
			channel_map_at::<OutChannelId, OutChannelState>(sender, "OutChannels", at).await?;
		let at = receiver.blocks().at_latest().await?.hash();
		let ins = channel_map_at::<InChannelId, InChannelState>(receiver, "InChannels", at).await?;
		Ok(out.get(&outbound).is_some_and(is_open) && ins.contains_key(&inbound))
	})
	.await
}

fn is_open(state: &OutChannelState) -> bool {
	state.want_open &&
		state
			.register
			.is_some_and(|r| matches!(r.register.status, RegisterStatus::Open { .. }))
}

async fn open_spec_msg_channel(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
	lane: u16,
) -> Result<(), anyhow::Error> {
	// A rerun against the same network finds the channel open: skip the open and send again.
	let (_, out_channels) = channel_states(sender, receiver).await?;
	if out_channels
		.get(&OutChannelId { recipient: to.into(), domain: 0, num: lane })
		.is_some_and(is_open)
	{
		log::info!("Channel {from} -> {to} is already open: skipping the open");
	} else {
		submit_open(sender, receiver, from, to, lane).await?;
		wait_opened(sender, receiver, to, lane).await?;
	}
	wait_open_finalized(sender, receiver, from, to, lane).await?;

	let (in_channels, out_channels) = channel_states(sender, receiver).await?;
	if let (Some(in_state), Some(out_state)) = (
		in_channels.get(&InChannelId { sender: from.into(), domain: 0, num: lane }),
		out_channels.get(&OutChannelId { recipient: to.into(), domain: 0, num: lane }),
	) {
		if let Some(read) = out_state.register {
			log::info!(
				"Checkpoint 1/6, channel: {from} -> {to} is open ({to} consumed \
				 {from}'s stream up to leaf {}, {from} read the `Ack` register at leaf {}: \
				 up to {}, lane {lane})",
				in_state.frontier.leaf_count(),
				read.position.0,
				read.register.up_to.0,
			);
		}
	}
	Ok(())
}

/// Submit the sender's `open_channel` and the receiver's `accept_open_channel` for the XCM
/// channel.
async fn submit_open(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
	lane: u16,
) -> Result<(), anyhow::Error> {
	log::info!("Opening channel {from} -> {to}");
	// Either order works, so submit both at once; the wait below polls best blocks.
	tokio::try_join!(
		sudo_in_block(sender, open_call(to, lane)),
		sudo_in_block(receiver, accept_call(from, lane))
	)?;
	Ok(())
}

/// The sender's `open_channel` for the XCM lane `lane` to `to`.
fn open_call(to: u32, lane: u16) -> Value {
	open_tx(to, lane).into_value()
}

fn open_tx(to: u32, lane: u16) -> subxt::tx::DynamicPayload {
	tx(
		"SpecMessaging",
		"open_channel",
		vec![Value::u128(to.into()), Value::u128(0), Value::u128(lane.into())],
	)
}

/// The receiver's `accept_open_channel` for the XCM lane `lane` from `from`, at `MAX_LEAF`.
fn accept_call(from: u32, lane: u16) -> Value {
	accept_tx(from, lane).into_value()
}

fn accept_tx(from: u32, lane: u16) -> subxt::tx::DynamicPayload {
	tx(
		"SpecMessaging",
		"accept_open_channel",
		vec![
			Value::u128(from.into()),
			Value::u128(0),
			Value::u128(lane.into()),
			Value::u128(MAX_LEAF as u128),
		],
	)
}

/// Wait until the outbound channel carries sends.
async fn wait_opened(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	to: u32,
	lane: u16,
) -> Result<(), anyhow::Error> {
	wait_for("the sender to read the receiver's opening register", || async {
		let (_, out_channels) = channel_states(sender, receiver).await?;
		Ok(out_channels
			.get(&OutChannelId { recipient: to.into(), domain: 0, num: lane })
			.is_some_and(is_open))
	})
	.await
}

/// The `VersionedLocation` of sibling `para`.
fn sibling(para: u32) -> Value {
	Value::unnamed_variant(
		"V5",
		[Value::named_composite([
			("parents", Value::u128(1)),
			(
				"interior",
				Value::unnamed_variant(
					"X1",
					[Value::unnamed_composite([Value::unnamed_variant(
						"Parachain",
						[Value::u128(para.into())],
					)])],
				),
			),
		])],
	)
}

/// `PolkadotXcm::send` of `[UnsubscribeVersion]` to sibling `para`. Penpal's barrier admits it
/// from any origin, and it executes without paying or sending anything back.
fn send_xcm_to(para: u32) -> Value {
	let dest = sibling(para);
	let message = Value::unnamed_variant(
		"V5",
		[Value::unnamed_composite([Value::unnamed_composite([Value::unnamed_variant(
			"UnsubscribeVersion",
			[],
		)])])],
	);
	Value::unnamed_variant(
		"PolkadotXcm",
		[Value::named_variant("send", [("dest", dest), ("message", message)])],
	)
}

/// Dispatch `call` as root with `Sudo::sudo`, signed by Alice, and check the inner result. Returns
/// the finalized block that holds it.
async fn sudo(client: &OnlineClient<PolkadotConfig>, call: Value) -> Result<H256, anyhow::Error> {
	Ok(submit_sudo(client, call, true).await?.0)
}

/// Dispatch `call` as root like [`sudo`], but return once the call is in a best block.
async fn sudo_in_block(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
) -> Result<H256, anyhow::Error> {
	Ok(submit_sudo(client, call, false).await?.0)
}

/// Dispatch `call` as root like [`sudo_in_block`]; the ids of the XCMs it sent. Only the call's
/// own events count: its block may hold an earlier call too.
async fn sudo_sent(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
) -> Result<Vec<Vec<u8>>, anyhow::Error> {
	Ok(submit_sudo(client, call, false).await?.1)
}

/// The block that holds the call, and the ids of the XCMs the call sent.
async fn submit_sudo(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
	finalized: bool,
) -> Result<(H256, Vec<Vec<u8>>), anyhow::Error> {
	let (block, sent, _) = submit_sudo_tracked(client, call, finalized).await?;
	Ok((block, sent))
}

/// [`submit_sudo`], also returning the signed extrinsic's hash: its identity on every fork.
async fn submit_sudo_tracked(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
	finalized: bool,
) -> Result<(H256, Vec<Vec<u8>>, H256), anyhow::Error> {
	let alice = dev::alice();
	// The nonce is read at the best block. subxt reads it at the finalized block, which an earlier
	// call that is only in a best block has not reached: the next call would reuse its nonce. The
	// best block can lag too, after a reorg, so it is at least one past the last one used here.
	static USED: std::sync::Mutex<BTreeMap<H256, u32>> = std::sync::Mutex::new(BTreeMap::new());
	let at_best: u32 = call_at(
		client,
		Some(best_hash(client).await?),
		"AccountNonceApi_account_nonce",
		&alice.public_key().0.encode(),
	)
	.await?;
	let nonce = {
		let mut used = USED.lock().expect("not poisoned; qed");
		let last = used.get(&client.genesis_hash());
		let nonce = last.map_or(at_best, |last| at_best.max(last + 1));
		used.insert(client.genesis_hash(), nonce);
		nonce
	};
	let params = PolkadotExtrinsicParamsBuilder::new().immortal().nonce(nonce.into()).build();
	let tx = subxt::dynamic::tx("Sudo", "sudo", vec![call]);
	let mut progress =
		client.tx().create_signed(&tx, &alice, params).await?.submit_and_watch().await?;
	let extrinsic = progress.extrinsic_hash();
	while let Some(status) = progress.next().await {
		let in_block = match status? {
			TxStatus::InBestBlock(in_block) if !finalized => in_block,
			TxStatus::InFinalizedBlock(in_block) => in_block,
			TxStatus::Error { message } |
			TxStatus::Invalid { message } |
			TxStatus::Dropped { message } => return Err(anyhow!("sudo tx failed: {message}")),
			_ => continue,
		};
		let mut sent = Vec::new();
		for event in in_block.wait_for_success().await?.iter() {
			let event = event?;
			if event.pallet_name() == "PolkadotXcm" && event.variant_name() == "Sent" {
				sent.extend(event.field_values()?.at("message_id").map(flatten));
			}
			if event.pallet_name() == "Sudo" && event.variant_name() == "Sudid" {
				let fields = format!("{:?}", event.field_values()?);
				if fields.contains("Err") {
					return Err(anyhow!("sudo dispatch failed: {fields}"));
				}
				return Ok((in_block.block_hash(), sent, extrinsic));
			}
		}
		return Err(anyhow!("no `Sudo::Sudid` in block {:?}", in_block.block_hash()));
	}
	Err(anyhow!("sudo tx status stream ended"))
}

/// The receiver's inbound and the sender's outbound channel states at their best blocks.
async fn channel_states(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<
	(BTreeMap<InChannelId, InChannelState>, BTreeMap<OutChannelId, OutChannelState>),
	anyhow::Error,
> {
	let in_channels = channel_map(receiver, "InChannels").await?;
	let out_channels = channel_map(sender, "OutChannels").await?;
	Ok((in_channels, out_channels))
}

/// Every entry of a `SpecMessaging` channel map at the best block.
async fn channel_map<K: ChannelKey, V: Decode>(
	client: &OnlineClient<PolkadotConfig>,
	map: &str,
) -> Result<BTreeMap<K, V>, anyhow::Error> {
	channel_map_at(client, map, best_hash(client).await?).await
}

async fn channel_map_at<K: ChannelKey, V: Decode>(
	client: &OnlineClient<PolkadotConfig>,
	map: &str,
	hash: H256,
) -> Result<BTreeMap<K, V>, anyhow::Error> {
	let query = subxt::dynamic::storage("SpecMessaging", map, Vec::<Value>::new());
	let storage = client.storage().at(hash);
	let mut entries = storage.iter(query).await?;
	let mut out = BTreeMap::new();
	while let Some(entry) = entries.next().await {
		let entry = entry?;
		out.insert(
			K::from_storage_key(&entry.key_bytes)?,
			V::decode(&mut &entry.value.into_encoded()[..])?,
		);
	}
	Ok(out)
}

/// The key of a `Twox64Concat` map entry, which follows the 32-byte prefix and the 8-byte hash.
fn map_key<K: Decode>(key_bytes: &[u8]) -> Result<K, anyhow::Error> {
	let key = key_bytes.get(40..).ok_or_else(|| anyhow!("short storage key"))?;
	Ok(K::decode(&mut &key[..])?)
}

/// A `SpecMessaging` channel map key, decoded from a full storage key.
trait ChannelKey: Ord + Sized {
	fn from_storage_key(key_bytes: &[u8]) -> Result<Self, anyhow::Error>;
}

impl ChannelKey for OutChannelId {
	fn from_storage_key(key_bytes: &[u8]) -> Result<Self, anyhow::Error> {
		map_key(key_bytes)
	}
}

/// `InChannels` is keyed by the hashed queue, then the big-endian lane number.
impl ChannelKey for InChannelId {
	fn from_storage_key(key_bytes: &[u8]) -> Result<Self, anyhow::Error> {
		let mut key = key_bytes.get(40..).ok_or_else(|| anyhow!("short storage key"))?;
		let queue = InboundQueueId::decode(&mut key)?;
		let num = u16::from_be_bytes(<[u8; 2]>::decode(&mut key)?);
		Ok(Self { sender: queue.sender, domain: queue.domain, num })
	}
}

/// The hash of a chain's latest best block.
async fn best_hash(client: &OnlineClient<PolkadotConfig>) -> Result<H256, anyhow::Error> {
	let mut blocks = client.blocks().subscribe_best().await?;
	let block = blocks.next().await.ok_or_else(|| anyhow!("the best block stream ended"))??;
	Ok(block.hash())
}

/// The number of a chain's latest finalized block.
async fn finalized_number(client: &OnlineClient<PolkadotConfig>) -> Result<u32, anyhow::Error> {
	Ok(client.blocks().at_latest().await?.number())
}

/// Whether both chains have finalized at least the given block numbers.
async fn advanced(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	(sender_at, receiver_at): (u32, u32),
) -> Result<bool, anyhow::Error> {
	Ok(finalized_number(sender).await? >= sender_at &&
		finalized_number(receiver).await? >= receiver_at)
}

/// Call a runtime API with SCALE-encoded `args` at block `at`, or the latest if `None`, and decode
/// its result.
async fn call_at<T: Decode>(
	client: &OnlineClient<PolkadotConfig>,
	at: Option<H256>,
	method: &str,
	args: &[u8],
) -> Result<T, anyhow::Error> {
	let api = match at {
		Some(hash) => client.runtime_api().at(hash),
		None => client.runtime_api().at_latest().await?,
	};
	let bytes = api.call_raw(method, Some(args)).await?;
	Ok(T::decode(&mut &bytes[..])?)
}

/// Whether the relay chain has an HRMP channel `from -> to`.
async fn hrmp_channel_open(
	relay: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
) -> Result<bool, anyhow::Error> {
	let key = Value::named_composite([
		("sender", Value::u128(from.into())),
		("recipient", Value::u128(to.into())),
	]);
	let query = subxt::dynamic::storage("Hrmp", "HrmpChannels", vec![key]);
	Ok(relay.storage().at_latest().await?.fetch(&query).await?.is_some())
}

/// The `StreamsRoot` a block commits in its SPMS digest, if it sent anything.
fn committed_root(block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>) -> Option<H256> {
	block.header().digest.logs.iter().find_map(|item| match item {
		DigestItem::Consensus(id, payload) if *id == SPMS_ENGINE_ID => {
			H256::decode(&mut &payload[..]).ok()
		},
		_ => None,
	})
}

/// The number of the block on `client`'s best chain, at or after `from`, that committed `root`.
async fn committed_since(
	client: &OnlineClient<PolkadotConfig>,
	root: H256,
	from: u32,
) -> Result<Option<u32>, anyhow::Error> {
	let mut block = client.blocks().at(best_hash(client).await?).await?;
	loop {
		if block.number() < from {
			return Ok(None);
		}
		if committed_root(&block) == Some(root) {
			return Ok(Some(block.number()));
		}
		block = client.blocks().at(block.header().parent_hash).await?;
	}
}

/// The stream roots a block's `StreamsRoot` commits: each stream's stored frontier, which is the
/// parent's state, plus the leaves the block sent.
async fn committed_stream_roots(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
) -> Result<BTreeMap<StreamId, MmrFrontier>, anyhow::Error> {
	let storage = block.storage();
	let mut frontiers = BTreeMap::new();
	let query = subxt::dynamic::storage("SpecMessaging", "OutboundFrontier", Vec::<Value>::new());
	let mut entries = storage.iter(query).await?;
	while let Some(entry) = entries.next().await {
		let entry = entry?;
		let frontier = MmrFrontier::decode(&mut &entry.value.into_encoded()[..])?;
		frontiers.insert(map_key(&entry.key_bytes)?, frontier);
	}
	let query = subxt::dynamic::storage("SpecMessaging", "OutboundLeafHashes", Vec::<Value>::new());
	let mut entries = storage.iter(query).await?;
	while let Some(entry) = entries.next().await {
		let entry = entry?;
		let frontier = frontiers.entry(map_key::<StreamId>(&entry.key_bytes)?).or_default();
		for leaf in Vec::<[u8; 32]>::decode(&mut &entry.value.into_encoded()[..])? {
			frontier.append(leaf.into());
		}
	}
	Ok(frontiers)
}

/// Poll `check` until it holds, or fail.
async fn wait_for<F, Fut>(what: &str, check: F) -> Result<(), anyhow::Error>
where
	F: Fn() -> Fut,
	Fut: Future<Output = Result<bool, anyhow::Error>>,
{
	log::info!("Waiting for {what}");
	for _ in 0..50 {
		if check().await? {
			log::info!("Done: {what}");
			return Ok(());
		}
		tokio::time::sleep(Duration::from_secs(6)).await;
	}
	Err(anyhow!("timed out waiting for {what}"))
}

/// Follow the receiver's finalized blocks after `before_send` until the XCM executes, logging the
/// block that consumed the sender's stream and the one that executed the XCM. The consumption must
/// reach the stream entry that `root`, the send block's `StreamsRoot`, commits (`committed`), and
/// the executed XCM must carry the sent message `id`.
async fn follow_delivery(
	receiver: &OnlineClient<PolkadotConfig>,
	mut blocks: StreamOfResults<Block<PolkadotConfig, OnlineClient<PolkadotConfig>>>,
	before_send: u32,
	id: H256,
	root: H256,
	committed: &BTreeMap<StreamId, MmrFrontier>,
) -> Result<(), anyhow::Error> {
	log::info!("Following {RECEIVER}'s finalized blocks");
	let mut consumed = false;
	let follow = async {
		while let Some(block) = blocks.next().await {
			let block = block?;
			if block.number() <= before_send {
				continue;
			}
			if !consumed {
				let record: ConsumptionRecord =
					call_at(receiver, Some(block.hash()), "SpecMsgApi_consumption_record", &[])
						.await?;
				if let Some(streams) = record.entries.get(&ParaId::from(SENDER)) {
					for (stream, interval) in streams {
						// The sender may send again before the receiver consumes: the block then
						// reaches past the sent leaf, under a newer root.
						let reaches = committed.get(stream).is_some_and(|sent| {
							interval.end.leaf_count() > sent.leaf_count() ||
								interval.end.root() == sent.root()
						});
						if !reaches {
							return Err(anyhow!(
								"{RECEIVER} block #{} consumed {stream:?} up to leaf {}, short of \
								 the entry {root:?} commits",
								block.number(),
								interval.end.leaf_count(),
							));
						}
						log::info!(
							"Checkpoint 4/6, consume: {RECEIVER} block #{} consumed {stream:?} up \
							 to leaf {}, fetched from {SENDER}'s collator. It reaches the stream \
							 root `StreamsRoot` {root:?} commits; its consumption record becomes \
							 the candidate's `Requires`",
							block.number(),
							interval.end.leaf_count(),
						);
					}
					log::info!(
						"Checkpoint 5/6: {RECEIVER} block #{} consumed from {SENDER} \
						 in checkpoint 4, so its candidate carried `Requires`. \
						 The block finalized, so the relay matched that root \
						 against the sender's provides window",
						block.number(),
					);
					consumed = true;
				}
			}
			for event in block.events().await?.iter() {
				let event = event?;
				if event.pallet_name() != "MessageQueue" || event.variant_name() != "Processed" {
					continue;
				}
				let values = event.field_values()?;
				if values.at("id").map(flatten) != Some(id.0.to_vec()) {
					continue;
				}
				let fields = format!("{values:?}");
				if !fields.contains("SpecMsg") || !fields.contains("Bool(true)") {
					return Err(anyhow!("XCM {id:?} not executed over spec-msg: {fields}"));
				}
				if !consumed {
					return Err(anyhow!("XCM executed before any block consumed it"));
				}
				let field = |name| values.at(name).map(ToString::to_string).unwrap_or_default();
				log::info!(
					"Checkpoint 6/6, execute: {RECEIVER} block #{} `MessageQueue::Processed`: id \
					 {id:?}, the sent message id; origin {}, success {}",
					block.number(),
					field("origin"),
					field("success"),
				);
				return Ok(());
			}
		}
		Err(anyhow!("receiver block subscription ended"))
	};
	tokio::time::timeout(Duration::from_secs(300), follow)
		.await
		.map_err(|_| anyhow!("XCM not executed within 5 minutes"))?
}

#[derive(PartialEq, Eq)]
enum NetworkMode {
	Ordinary,
	RelayForks,
	Restarts,
	ThreeParachains,
	/// The validators run Malus `withhold-availability` for the sender, gated by this file.
	Withhold {
		para: u32,
		gate: std::path::PathBuf,
	},
	/// The sender chain also has [`HIDDEN_NODE`], a full node that publishes no provider record on
	/// the relay chain DHT (`--no-dht-bootnode`): only the sender's own DHT knows it.
	HiddenSenderNode,
	/// Asset Hub Westend takes the receiver's place, on a Westend relay chain whatever
	/// `SPEC_MSG_RELAY` says.
	AssetHub,
}

/// A full node of the sender chain the relay chain DHT does not name, in
/// [`NetworkMode::HiddenSenderNode`].
const HIDDEN_NODE: &str = "eve";
const HIDDEN_P2P_PORT: u16 = 30_502;
const HIDDEN_RPC_PORT: u16 = 30_513;

/// No node is told any peer: each finds the other chains' nodes through the relay chain DHT.
async fn spawn_network(mode: NetworkMode) -> Result<Network<LocalFileSystem>, anyhow::Error> {
	let images = zombienet_sdk::environment::get_images_from_env();
	let receiver = if mode == NetworkMode::AssetHub { asset_hub::ASSET_HUB } else { RECEIVER };
	let relay = if mode == NetworkMode::AssetHub { "westend" } else { relay() };
	let mut nodes = vec![
		(SENDER, SENDER_COLLATOR, SENDER_P2P_PORT, SENDER_RPC_PORT),
		(receiver, RECEIVER_COLLATOR, RECEIVER_P2P_PORT, RECEIVER_RPC_PORT),
	];
	if mode == NetworkMode::ThreeParachains {
		nodes.push((THIRD, "eve", 30_502, 30_513));
	}
	// `with_args` replaces the default arguments.
	let gate: Option<Vec<zombienet_sdk::Arg>> = match &mode {
		NetworkMode::Withhold { para, gate } => Some(vec![
			"-lparachain=debug,runtime::inclusion=debug,runtime::inclusion-inherent=debug,MALUS=info".into(),
			("--withhold-para", para.to_string().as_str()).into(),
			("--availability-gate", gate.to_string_lossy().as_ref()).into(),
		]),
		_ => None,
	};
	let mut genesis = serde_json::json!({
		"configuration": { "config": { "scheduler_params": {
			"num_cores": 2, "max_validators_per_core": 1
		} } }
	});
	if matches!(mode, NetworkMode::Withhold { para: RECEIVER, .. }) {
		// Expire withheld candidates within the retry test; keep their execution parents eligible.
		genesis["configuration"]["config"]["scheduler_params"]["group_rotation_frequency"] =
			6.into();
		genesis["configuration"]["config"]["max_relay_parent_session_age"] = 2.into();
	}
	let features = [
		FeatureIndex::ElasticScalingMVP,
		FeatureIndex::EnableAssignmentsV2,
		FeatureIndex::CandidateReceiptV2,
		FeatureIndex::CandidateReceiptV3,
	]
	.into_iter()
	.fold(0u8, |bits, feature| bits | (1 << feature as u8));
	genesis["configuration"]["config"]["node_features"] =
		serde_json::json!({ "bits": 8, "data": [features] });
	if mode == NetworkMode::RelayForks {
		genesis["babe"] = serde_json::json!({ "epochConfig": {
			"c": [99, 100], "allowed_slots": "PrimaryAndSecondaryVRFSlots"
		} });
	}
	let validator = |node: NodeConfigBuilder<Buildable>| match &gate {
		Some(args) => node
			.with_command("malus")
			.with_subcommand("withhold-availability")
			.with_args(args.clone()),
		None => node,
	};
	let mut network = NetworkConfigBuilder::new().with_relaychain(|r| {
		let mut r = r
			.with_chain(format!("{relay}-local").as_str())
			.with_genesis_overrides(genesis)
			.with_default_command("polkadot")
			.with_default_image(images.polkadot.as_str())
			.with_default_args(vec![
				("-lparachain=debug,runtime::inclusion=debug,runtime::inclusion-inherent=debug")
					.into(),
			])
			.with_validator(|node| {
				validator(node.with_name("alice").with_rpc_port(RELAY_RPC_PORT))
			});
		for name in ["bob", "validator-2", "validator-3"] {
			r = r.with_validator(|node| validator(node.with_name(name)));
		}
		if mode == NetworkMode::ThreeParachains {
			r = r.with_validator(|node| validator(node.with_name("ferdie")));
		}
		r
	});
	for &(id, name, p2p, rpc) in &nodes {
		let mut args = vec![
			("-lparachain=debug,spec-msg=debug,xcm=info,cumulus-collator=debug,\
			  runtime::spec-msg=debug,runtime::parachain-system=debug,\
			  relay-peers=debug,para-peers=debug")
				.into(),
			("--force-authoring").into(),
			("--authoring", "slot-based").into(),
			("--enable-spec-msg").into(),
		];
		if mode == NetworkMode::RelayForks {
			// A relay reorg can leave the next core building on a losing parachain fork.
			args.push(("--state-pruning", "archive").into());
		}
		let hidden = (mode == NetworkMode::HiddenSenderNode && id == SENDER).then(|| {
			let args: Vec<zombienet_sdk::Arg> = vec![
				("-lspec-msg=debug,para-peers=debug").into(),
				("--enable-spec-msg").into(),
				("--no-dht-bootnode").into(),
			];
			args
		});
		let chain = if id == asset_hub::ASSET_HUB {
			"asset-hub-westend-local".to_string()
		} else {
			format!("penpal-{relay}-{id}")
		};
		network = network.with_parachain(|p| {
			let p = p
				.with_id(id)
				.with_default_command("polkadot-parachain")
				.with_default_image(images.cumulus.as_str())
				.with_chain(chain.as_str())
				// Separate protocol IDs prevent cross-chain block announcements and genesis bans.
				.with_raw_spec_override(serde_json::json!({ "protocolId": format!("penpal-{id}") }))
				.with_default_args(args);
			let p = match mode {
				NetworkMode::AssetHub if id == SENDER => {
					p.with_genesis_overrides(asset_hub::penpal_wnd_pool())
				},
				_ => p,
			};
			let p = p.with_collator(|n| n.with_name(name).with_p2p_port(p2p).with_rpc_port(rpc));
			match hidden {
				Some(args) => p.with_collator(|n| {
					n.with_name(HIDDEN_NODE)
						.validator(false)
						.with_p2p_port(HIDDEN_P2P_PORT)
						.with_rpc_port(HIDDEN_RPC_PORT)
						.with_args(args)
				}),
				None => p,
			}
		});
	}
	let config = network
		.with_global_settings(|settings| {
			let settings = settings.with_tear_down_on_failure(mode != NetworkMode::Restarts);
			match std::env::var("ZOMBIENET_SDK_BASE_DIR") {
				Ok(val) => settings.with_base_dir(val),
				_ => settings,
			}
		})
		.build()
		.map_err(|e| {
			let errs = e.into_iter().map(|e| e.to_string()).collect::<Vec<_>>().join(" ");
			anyhow!("config errs: {errs}")
		})?;
	let network = initialize_network(config).await?;
	let relay = network.get_node("alice")?.wait_client().await?;
	// Each registered parachain already has a dedicated core after the two extra genesis cores.
	assign_cores(&relay, SENDER, vec![0]).await?;
	assign_cores(&relay, receiver, vec![1]).await?;
	Ok(network)
}

#[path = "spec_msg_discovery.rs"]
mod discovery;

#[path = "spec_msg_asset_hub.rs"]
mod asset_hub;
