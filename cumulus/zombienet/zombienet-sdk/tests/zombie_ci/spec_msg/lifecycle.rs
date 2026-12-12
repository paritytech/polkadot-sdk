// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Channel lifecycle: lane handover, closing and draining, and HRMP cutover, rollback and drain.

use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_lane_handover() -> Result<(), anyhow::Error> {
	run_delivery_steps("handover").await
}

pub(super) async fn handover_and_follow(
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
