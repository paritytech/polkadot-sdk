// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Throughput of a V4 parachain: V3 descriptors, experimental collator protocol, and slot-based
//! authoring with per-core resubmission.
//!
//! One or three collators author for a parachain elastic-scaled onto two cores on the
//! `elastic-scaling-v3` runtime, at relay parent offset 0 and 1. Over a 100-relay-block window
//! both cores stay fed, backing 255-300 candidates while finality stays close. The range is a
//! loose throughput band, not a gate on any single mechanism.

use crate::utils::babe_secondary_slots_only;
use anyhow::anyhow;
use cumulus_zombienet_sdk_helpers::{
	assert_finality_lag, assert_para_throughput_with, assign_cores,
};
use polkadot_primitives::Id as ParaId;
use regex::Regex;
use rstest::rstest;
use serde_json::json;
use sp_core::H256;
use std::{
	collections::{BTreeMap, HashMap, HashSet},
	sync::{Arc, Mutex},
};
use zombienet_sdk::{
	subxt::{config::substrate::DigestItem, OnlineClient, PolkadotConfig},
	NetworkConfigBuilder,
};

/// A relay chain block seen by the fork monitor.
#[derive(Clone, Copy)]
struct RelayBlock {
	number: u32,
	parent: H256,
	/// The BABE pre-digest variant: 1 is primary, 2 is secondary plain, 3 is secondary VRF.
	babe_claim: u8,
}

type RelayBlocks = Arc<Mutex<HashMap<H256, RelayBlock>>>;

/// Records every relay chain block that the node imports, including the blocks on forks.
fn spawn_relay_fork_monitor(relay_client: OnlineClient<PolkadotConfig>) -> RelayBlocks {
	let blocks = RelayBlocks::default();
	let blocks_clone = blocks.clone();
	tokio::spawn(async move {
		let mut sub = match relay_client.blocks().subscribe_all().await {
			Ok(sub) => sub,
			Err(e) => return log::error!("Fork monitor failed to subscribe: {e}"),
		};
		while let Some(Ok(block)) = sub.next().await {
			let header = block.header();
			let babe_claim = header
				.digest
				.logs
				.iter()
				.find_map(|item| match item {
					DigestItem::PreRuntime(id, data) if id == b"BABE" => data.first().copied(),
					_ => None,
				})
				.unwrap_or(0);
			blocks_clone.lock().unwrap().insert(
				H256(block.hash().0),
				RelayBlock {
					number: header.number,
					parent: H256(header.parent_hash.0),
					babe_claim,
				},
			);
		}
		log::error!("Fork monitor subscription ended");
	});
	blocks
}

/// Logs the relay chain forks and how they relate to the given scheduling parents.
///
/// `submitted` holds the scheduling parent of each collator submission, in log order.
/// `backed` holds the scheduling parent of each backed candidate.
fn report_relay_forks(blocks: &RelayBlocks, finalized: H256, submitted: &[H256], backed: &[H256]) {
	let blocks = blocks.lock().unwrap().clone();

	let mut canonical = HashSet::new();
	let mut current = finalized;
	while let Some(block) = blocks.get(&current) {
		canonical.insert(current);
		current = block.parent;
	}

	let mut by_height: BTreeMap<u32, Vec<H256>> = BTreeMap::new();
	let mut claims: BTreeMap<u8, u32> = BTreeMap::new();
	for (hash, block) in &blocks {
		by_height.entry(block.number).or_default().push(*hash);
		*claims.entry(block.babe_claim).or_default() += 1;
	}
	let forked_heights: Vec<u32> =
		by_height.iter().filter(|(_, h)| h.len() > 1).map(|(n, _)| *n).collect();
	let has_sibling = |hash: &H256| {
		blocks
			.get(hash)
			.and_then(|b| by_height.get(&b.number))
			.is_some_and(|h| h.len() > 1)
	};

	let distinct_submitted: HashSet<H256> = submitted.iter().copied().collect();
	// A block above the finalized head is not in `canonical`, so only count blocks at or below it.
	let finalized_number = blocks.get(&finalized).map(|b| b.number).unwrap_or(0);
	let abandoned: Vec<&H256> = distinct_submitted
		.iter()
		.filter(|h| {
			blocks.get(*h).is_some_and(|b| b.number <= finalized_number) && !canonical.contains(*h)
		})
		.collect();
	let unknown = distinct_submitted.iter().filter(|h| !blocks.contains_key(*h)).count();
	let distinct_backed: HashSet<H256> = backed.iter().copied().collect();

	log::info!(
		"FORK-REPORT relay_blocks_seen={} heights={} forked_heights={} {:?} \
		 babe_primary={} babe_secondary_plain={} babe_secondary_vrf={} babe_unknown={}",
		blocks.len(),
		by_height.len(),
		forked_heights.len(),
		forked_heights,
		claims.get(&1).unwrap_or(&0),
		claims.get(&2).unwrap_or(&0),
		claims.get(&3).unwrap_or(&0),
		claims.get(&0).unwrap_or(&0),
	);
	log::info!(
		"FORK-REPORT submissions={} distinct_scheduling_parents={} with_sibling={} \
		 abandoned={} {:?} not_seen_by_monitor={}",
		submitted.len(),
		distinct_submitted.len(),
		distinct_submitted.iter().filter(|h| has_sibling(h)).count(),
		abandoned.len(),
		abandoned,
		unknown,
	);
	log::info!(
		"FORK-REPORT backed_candidates={} distinct_scheduling_parents={} with_sibling={}",
		backed.len(),
		distinct_backed.len(),
		distinct_backed.iter().filter(|h| has_sibling(h)).count(),
	);
}

#[rstest]
#[case::single(1, "elastic-scaling-v3")]
#[case::three(3, "elastic-scaling-v3")]
#[case::single_rpo1(1, "elastic-scaling-v3-rpo-1")]
#[case::three_rpo1(3, "elastic-scaling-v3-rpo-1")]
#[tokio::test(flavor = "multi_thread")]
async fn v4_parachain_throughput(
	#[case] num_collators: usize,
	#[case] chain: &str,
) -> Result<(), anyhow::Error> {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);

	let images = zombienet_sdk::environment::get_images_from_env();
	let collator_names: Vec<String> =
		(0..num_collators).map(|i| format!("collator-2900-{i}")).collect();

	let config = NetworkConfigBuilder::new()
		.with_relaychain(|r| {
			let r = r
				.with_chain("rococo-local")
				.with_default_command("polkadot")
				.with_default_image(images.polkadot.as_str())
				.with_default_args(vec![
					("-lparachain=debug,runtime=debug,parachain::collator-protocol=trace,parachain::candidate-backing=debug,parachain::statement-distribution=debug,parachain::prospective-parachains=trace").into(),
					"--experimental-collator-protocol".into(),
					// Keep the nodes away from other local networks, which reuse the same peer ids.
					"--no-mdns".into(),
				])
				.with_genesis_overrides(json!({
					"babe": babe_secondary_slots_only(),
					"configuration": {
						"config": {
							"scheduler_params": {
								"num_cores": 2,
								"max_validators_per_core": 2,
								"group_rotation_frequency": 4,
								"lookahead": 5
							},
							// V2 (bit 4) and V3 (bit 3) descriptors enabled.
							"node_features": {"bits": 8, "data": [0b00011000]},
							"max_relay_parent_session_age": 10,
						}
					}
				}))
				.with_validator(|node| node.with_name("validator-0"));

			(1..6).fold(r, |acc, i| {
				acc.with_validator(|node| node.with_name(&format!("validator-{i}")))
			})
		})
		.with_parachain(|p| {
			let p = p
				.with_id(2900)
				.with_default_command("test-parachain")
				.with_default_image(images.cumulus.as_str())
				.with_chain(chain)
				.with_default_args(vec![
					("-lparachain=debug,aura=debug,parachain::collator-protocol=trace,aura::cumulus=debug,basic-authorship=debug,aura::resubmission=trace").into(),
					"--authoring=slot-based".into(),
					"--no-mdns".into(),
					"--".into(),
					"--no-mdns".into(),
					"--state-pruning=archive".into(),
					"--blocks-pruning=archive".into(),
					"--network-backend=libp2p".into(),
				])
				.with_collator(|n| n.with_name(collator_names[0].as_str()));
			collator_names.iter().skip(1).fold(p, |acc, name| {
				acc.with_collator(|n| n.with_name(name.as_str()))
			})
		})
		.with_global_settings(|global_settings| match std::env::var("ZOMBIENET_SDK_BASE_DIR") {
			Ok(val) => global_settings.with_base_dir(val),
			_ => global_settings,
		})
		.build()
		.map_err(|e| {
			let errs = e.into_iter().map(|e| e.to_string()).collect::<Vec<_>>().join(" ");
			anyhow!("config errs: {errs}")
		})?;

	let spawn_fn = zombienet_sdk::environment::get_spawn_fn();
	let network = spawn_fn(config).await?;

	let relay_node = network.get_node("validator-0")?;
	let collator_node = network.get_node(collator_names[0].as_str())?;
	let relay_client: OnlineClient<PolkadotConfig> = relay_node.wait_client().await?;
	let relay_blocks = spawn_relay_fork_monitor(relay_client.clone());

	assign_cores(&relay_client, 2900, vec![0, 1]).await?;
	log::info!("Para 2900 elastic-scaled to 2 cores (V3 descriptors, resubmission on)");

	let backed = Mutex::new(Vec::new());
	let throughput = assert_para_throughput_with(
		&relay_client,
		100,
		[(ParaId::from(2900), 255..300)],
		|receipt| {
			backed.lock().unwrap().push(receipt.descriptor.scheduling_parent());
			Ok(true)
		},
	)
	.await;

	let backed = backed.into_inner().unwrap();
	let submission_re =
		Regex::new(r"Submitting V3 segment.*scheduling_parent=0x([0-9a-f]{64})").unwrap();
	let mut submitted = Vec::new();
	for name in &collator_names {
		let logs = network.get_node(name.as_str())?.logs().await?;
		submitted.extend(submission_re.captures_iter(&logs).map(|c| {
			let mut hash = [0u8; 32];
			hex::decode_to_slice(&c[1], &mut hash).expect("the regex matches 64 hex digits");
			H256(hash)
		}));
	}
	let finalized = H256(relay_client.backend().latest_finalized_block_ref().await?.hash().0);
	log::info!("THROUGHPUT backed_candidates={} relay_blocks=100", backed.len());
	report_relay_forks(&relay_blocks, finalized, &submitted, &backed);
	throughput?;

	let collator_client: OnlineClient<PolkadotConfig> = collator_node.wait_client().await?;
	assert_finality_lag(&collator_client, 30).await?;

	log::info!("V4 parachain throughput ({num_collators} collators) finished");
	Ok(())
}
