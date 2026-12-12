// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Delivery latency, spec-msg against HRMP, in relay blocks. Measurements, not checks: run them by
//! hand with `--ignored`.

use super::{
	asset_hub::{open_lanes, transfer_in, ASSET_HUB, WND},
	*,
};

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

/// WND transfer latency between Asset Hub and Penpal in both directions, spec-msg against HRMP,
/// as [`spec_msg_vs_hrmp_latency`] measures it. Each sample is one transfer. Bob gets more WND on
/// Penpal than he sends back, since Penpal takes its fee from them.
///
/// A measurement, not a check: run it by hand with `--ignored`.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn spec_msg_vs_hrmp_latency_with_asset_hub() -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let network = spawn_network(NetworkMode::AssetHub).await?;
	let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
	let penpal: OnlineClient<PolkadotConfig> =
		network.get_node(SENDER_COLLATOR)?.wait_client().await?;
	let hub: OnlineClient<PolkadotConfig> =
		network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
	let inclusions = track_inclusions(relay.clone());
	open_lanes(&relay, &hub, &penpal).await?;

	let (alice, bob) = (dev::alice(), dev::bob());
	let bob_id = bob.public_key().0;
	let to_penpal = || transfer_in(&hub, &alice, SENDER, WND / 5, "LocalReserve", bob_id);
	let to_hub = || transfer_in(&penpal, &bob, ASSET_HUB, WND / 10, "DestinationReserve", bob_id);
	let mut results = Vec::new();
	for (path, origin) in [("spec-msg", "SpecMsg"), ("HRMP", "Sibling")] {
		if origin == "Sibling" {
			for (from, to) in [(ASSET_HUB, SENDER), (SENDER, ASSET_HUB)] {
				log::info!("Force-opening HRMP {from} -> {to}");
				open_hrmp_channel(&relay, from, to, 8, 1024, &alice, 120).await?;
				wait_for("the HRMP channel to open on the relay chain", || {
					hrmp_channel_open(&relay, from, to)
				})
				.await?;
			}
		}
		// Penpal's WND come from Asset Hub, so that direction goes first.
		let out = measure(&hub, &penpal, &inclusions, origin, ASSET_HUB, to_penpal).await?;
		results.push((format!("{path} {ASSET_HUB} -> {SENDER}"), out));
		let back = measure(&penpal, &hub, &inclusions, origin, SENDER, to_hub).await?;
		results.push((format!("{path} {SENDER} -> {ASSET_HUB}"), back));
	}
	for (path, samples) in &results {
		report(path, samples);
	}
	Ok(())
}
