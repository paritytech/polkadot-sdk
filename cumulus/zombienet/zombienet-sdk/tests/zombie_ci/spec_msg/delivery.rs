// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! The happy path: delivery, batches, size limits, routing across three parachains, and consumption
//! in a bundle's first block.
//!
//! The delivery test logs one checkpoint per protocol step, each read from chain state: the
//! sender's committed root, the relay's provides window, the receiver's consumption record, and
//! the executed XCM. It then sends a batch larger than the receiver admits per block, which the
//! receiver consumes over several blocks.

use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_delivers_xcm_without_hrmp() -> Result<(), anyhow::Error> {
	let steps = std::env::var("SPEC_MSG_STEPS").unwrap_or_else(|_| "deliver,batch,limits".into());
	run_delivery_steps(&steps).await
}

/// Two collators author each parachain. Both receiver collators must finalize the same XCM.
#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_delivers_with_two_authors_per_parachain() -> anyhow::Result<()> {
	init_logger();
	let network = spawn_network(NetworkMode::TwoAuthors).await?;
	let (relay, sender, receiver) = clients(&network).await?;
	anyhow::ensure!(!hrmp_channel_open(&relay, SENDER, RECEIVER).await?, "unexpected HRMP channel");
	open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;

	let other = client(&network, SECOND_RECEIVER_COLLATOR).await?;
	let blocks = other.blocks().subscribe_finalized().await?;
	let id = send_and_follow(&relay, &sender, &receiver).await?;
	let routes = BTreeMap::from([(id, (SENDER, RECEIVER))]);
	tokio::time::timeout(Duration::from_secs(300), check_destination(blocks, RECEIVER, &routes))
		.await
		.map_err(|_| anyhow!("second receiver did not confirm delivery within 5 minutes"))?
}

/// XCMs in the batch: more than twice penpal's `MaxInboundMessagesPerItem`.
const BATCH: u64 = 20;

/// Send `BATCH` XCMs `SENDER -> RECEIVER` in one block and follow them to execution. The
/// receiver's node binds the channel only at the batch's end; the runtime admits `MAX_PER_ITEM`
/// per block, so the blocks before the last end at cut endpoints whose lifts the node rebases.
/// Each of them is finalized, so the relay accepted its `Requires`.
pub(super) async fn send_batch_and_follow(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	log::info!("Sending {BATCH} XCMs {SENDER} -> {RECEIVER} in one block");
	let stream = in_channel().sender_data_stream(RECEIVER.into()).1;
	let before_send = receiver.blocks().at_latest().await?;
	let mut consumed = inbound_count_at(receiver, before_send.hash()).await?;
	let mut blocks = receiver.blocks().subscribe_finalized().await?;
	let calls = (0..BATCH).map(|_| send_xcm_to(RECEIVER)).collect::<Vec<_>>();
	let batch = batch_all(calls);
	let (hash, ids) = submit_sudo(sender, batch, true).await?;
	anyhow::ensure!(ids.len() as u64 == BATCH, "incomplete delivery batch");
	let std::ops::Range { start, end } = batch_positions(sender, hash, &ids).await?;
	log::info!("{SENDER} sent leaves {start}..{end} at {hash:#x}");

	let mut cuts = 0;
	let mut processed = Vec::new();
	let follow = async {
		while let Some(block) = blocks.next().await {
			let block = block?;
			if block.number() <= before_send.number() {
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
				if reached > consumed && start < reached && reached < end {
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
pub(super) async fn largest_and_follow(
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
	let before_send = receiver.blocks().at_latest().await?;
	let mut consumed = inbound_count_at(receiver, before_send.hash()).await?;
	let mut blocks = receiver.blocks().subscribe_finalized().await?;
	let calls = (0..LARGEST_COUNT).map(|i| send_large_xcm_to(RECEIVER, i as u8, LARGEST_REMARK));
	let batch = Value::unnamed_variant(
		"Utility",
		[Value::named_variant("batch_all", [("calls", Value::unnamed_composite(calls))])],
	);
	let (hash, ids) = submit_sudo(sender, batch, true).await?;
	let std::ops::Range { start, end } = batch_positions(sender, hash, &ids).await?;
	let sends: Vec<(StreamId, Vec<Vec<u8>>)> =
		call_at(sender, Some(hash), "SpecMsgApi_outbound_messages", &[]).await?;
	let leaves = sends
		.iter()
		.find_map(|(s, leaves)| (*s == out_channel().data_stream()).then_some(leaves))
		.ok_or_else(|| anyhow!("the send block holds no leaves on the channel"))?;
	let block_end = sent_count_at(sender, 0, hash).await?;
	let block_start = block_end - leaves.len() as u64;
	anyhow::ensure!(block_start <= start && end <= block_end, "batch outside send block");
	let leaves = &leaves[(start - block_start) as usize..(end - block_start) as usize];
	if ids.len() as u64 != LARGEST_COUNT || leaves.iter().any(|leaf| leaf.len() != MAX_LEAF) {
		return Err(anyhow!(
			"sent {} XCMs with leaves of {:?} bytes, not {LARGEST_COUNT} of {MAX_LEAF}",
			ids.len(),
			leaves.iter().map(Vec::len).collect::<Vec<_>>(),
		));
	}
	log::info!("{SENDER} sent leaves {start}..{end} of exactly {MAX_LEAF} bytes");

	let per_block = (NODE_MAX_BYTES / MAX_LEAF) as u64;
	let mut cuts = 0;
	let follow = async {
		while let Some(block) = blocks.next().await {
			let block = block?;
			if block.number() <= before_send.number() {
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
			// Version discovery can add smaller leaves on either side of the batch.
			let largest = reached.clamp(start, end) - consumed.clamp(start, end);
			if largest > per_block {
				return Err(anyhow!(
					"{RECEIVER} block #{} consumed {largest} of the largest leaves, over the \
					 node's budget of {per_block}",
					block.number(),
				));
			}
			if largest > 0 && reached < end {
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

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_routes_across_three_parachains() -> Result<(), anyhow::Error> {
	init_logger();
	let test = async {
		let network = spawn_network(NetworkMode::ThreeParachains).await?;
		let a = client(&network, SENDER_COLLATOR).await?;
		let b = client(&network, RECEIVER_COLLATOR).await?;
		let c = client(&network, "eve").await?;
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
	init_logger();
	let network = spawn_network(NetworkMode::Ordinary).await?;
	let sender = client(&network, SENDER_COLLATOR).await?;
	let receiver = client(&network, RECEIVER_COLLATOR).await?;
	open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;

	let relay = client(&network, "alice").await?;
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
