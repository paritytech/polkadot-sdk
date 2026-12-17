// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Edge cases on the parachain side: a sender outage, backpressure, collator restarts, and late
//! nodes serving history.

use super::*;

/// A full node of the sender chain that joins late, and the only one the receiver fetches from.
const LATE_NODE: &str = "eve";

const LATE_P2P_PORT: u16 = 30_502;

/// The late node's state pruning window, in blocks: short, so the test passes it quickly.
const LATE_PRUNING: u32 = 16;

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_delivers_through_a_sender_outage() -> Result<(), anyhow::Error> {
	run_delivery_steps("outage").await
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_backpressure() -> Result<(), anyhow::Error> {
	run_delivery_steps("backpressure").await
}

/// XCMs the receiver holds when the sender's collator stops: several blocks' worth.
const BACKLOG: u64 = 32;

/// Send `BACKLOG` XCMs, and once the receiver consumed the first of them, so its node has
/// fetched them all, stop the sender chain's only collator. The receiver consumes the rest from
/// what its node holds, rebasing each block's lift locally, and the relay chain accepts those
/// blocks against the sender root it included before. Then resume the collator.
pub(super) async fn outage_and_follow(
	network: &Network<LocalFileSystem>,
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	let mut blocks = receiver.blocks().subscribe_finalized().await?;
	let batch = batch_all((0..BACKLOG).map(|_| send_xcm_to(RECEIVER)).collect());
	let start = sent_count(sender, 0).await?;
	let end = start + BACKLOG;
	let floor = finalized_number(sender).await?;
	// Keep the receiver from draining the batch while it lands in a sender best block.
	let destination = network.get_node(RECEIVER_COLLATOR)?;
	destination.pause().await?;
	let sent = submit_sudo_tracked(sender, batch, false).await;
	destination.resume().await?;
	let (first_hash, first_ids, extrinsic) = sent?;
	anyhow::ensure!(first_ids.len() as u64 == BACKLOG, "incomplete outage batch");

	// Pause once the receiver's best block consumed some: its node fetched the whole backlog.
	let collator = network.get_node(SENDER_COLLATOR)?;
	for _ in 0..120 {
		if inbound_count(receiver).await? > start {
			break;
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
	collator.pause().await?;
	let mut seen = Vec::new();
	let mut last_consumed = start;
	let follow = async {
		let paused_at = inbound_count(receiver).await?;
		anyhow::ensure!(
			start < paused_at && paused_at < end,
			"{RECEIVER} consumed up to {paused_at} of {start}..{end} at the pause"
		);
		log::info!("Paused {SENDER_COLLATOR} with leaves {paused_at}..{end} outstanding");
		while let Some(block) = blocks.next().await {
			let block = block?;
			let hash = block.hash();
			seen.push(hash);
			last_consumed = inbound_count_at(receiver, hash).await?;
			if last_consumed >= end && queued_at(receiver, hash).await? == 0 {
				return Ok((paused_at, block.number()));
			}
		}
		Err(anyhow!("receiver block subscription ended"))
	};
	let followed = tokio::time::timeout(Duration::from_secs(240), follow).await;
	collator.resume().await?;
	let (paused_at, done) = match followed {
		Ok(result) => result?,
		Err(_) => {
			return Err(anyhow!(
				"{RECEIVER} finalized consumption to {last_consumed} of {end} within 4 minutes of \
				 the outage"
			))
		},
	};
	// Ids mix in block entropy across forks; the receiver only consumes relay-included roots, so
	// the batch is identified on the sender's finalized chain after the outage.
	let finalized_send = || async {
		fork_send(sender, sender.blocks().at_latest().await?.hash(), floor, extrinsic).await
	};
	wait_for("the sender to finalize the outage batch", || async {
		Ok(finalized_send().await?.is_some())
	})
	.await?;
	let (hash, ids) = finalized_send().await?.ok_or_else(|| {
		anyhow!("outage batch not on the sender's finalized chain above #{floor}")
	})?;
	anyhow::ensure!(ids.len() as u64 == BACKLOG, "incomplete outage batch");
	anyhow::ensure!(
		batch_positions(sender, hash, &ids).await? == (start..end),
		"outage batch positions in {hash:#x} are not {start}..{end}"
	);
	log::info!("{SENDER} finalized leaves {start}..{end} in block {hash:#x}");
	if hash != first_hash {
		log::info!("{SENDER} batch moved from {first_hash:#x} to {hash:#x}");
	}
	let mut processed = Vec::new();
	for h in &seen {
		processed.extend(delivered_ids(&receiver.blocks().at(*h).await?, &ids).await?);
	}
	anyhow::ensure!(processed == ids, "the backlog executed out of order or incompletely");
	log::info!(
		"While {SENDER_COLLATOR} was paused, {RECEIVER} consumed leaves {paused_at}..{end} from \
		 what its node held; all {BACKLOG} executed in order by block #{done}"
	);
	Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_delivers_across_collator_restarts() -> Result<(), anyhow::Error> {
	init_logger();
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
pub(super) async fn backpressure_and_follow(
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

pub(super) async fn send_large_batch(
	sender: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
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
	init_logger();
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
	let (relay, sender, receiver) = clients(&network).await?;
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
