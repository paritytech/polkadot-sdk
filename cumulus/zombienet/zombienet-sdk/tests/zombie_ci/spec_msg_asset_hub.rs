// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Reserve transfers of WND between Asset Hub Westend and Penpal over spec-msg.

use super::*;

pub(super) const ASSET_HUB: u32 = 1000;

/// One WND on Westend.
const WND: u128 = 1_000_000_000_000;

#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_reserve_transfers_wnd_between_asset_hub_and_penpal() -> Result<(), anyhow::Error>
{
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
	let test = async {
		let network = spawn_network(NetworkMode::AssetHub).await?;
		let relay: OnlineClient<PolkadotConfig> = network.get_node("alice")?.wait_client().await?;
		let penpal: OnlineClient<PolkadotConfig> =
			network.get_node(SENDER_COLLATOR)?.wait_client().await?;
		let hub: OnlineClient<PolkadotConfig> =
			network.get_node(RECEIVER_COLLATOR)?.wait_client().await?;
		open_lanes(&relay, &hub, &penpal).await?;

		let bob = dev::bob();
		let bob_id = bob.public_key().0;

		// Asset Hub is the reserve of WND: Penpal mints its foreign WND for Bob.
		let at_penpal = penpal.blocks().subscribe_finalized().await?;
		let sent = transfer(&hub, &dev::alice(), SENDER, 2 * WND, "LocalReserve", bob_id).await?;
		let route = BTreeMap::from([(sent, (ASSET_HUB, SENDER))]);
		check_destination(at_penpal, SENDER, &route).await?;

		// Penpal burns Bob's foreign WND, and Asset Hub pays him from Penpal's sovereign account.
		let before = free_balance(&hub, bob_id).await?;
		let at_hub = hub.blocks().subscribe_finalized().await?;
		let sent = transfer(&penpal, &bob, ASSET_HUB, WND, "DestinationReserve", bob_id).await?;
		let route = BTreeMap::from([(sent, (SENDER, ASSET_HUB))]);
		check_destination(at_hub, ASSET_HUB, &route).await?;
		let after = free_balance(&hub, bob_id).await?;
		anyhow::ensure!(
			after > before && after - before <= WND,
			"Bob's WND on {ASSET_HUB} went from {before} to {after}"
		);
		Ok(())
	};
	tokio::time::timeout(Duration::from_secs(1200), test)
		.await
		.map_err(|_| anyhow!("Asset Hub transfers exceeded twenty minutes"))?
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

/// Open lane 0 both ways between Asset Hub and Penpal, and wait until both chains finalize it.
async fn open_lanes(
	relay: &OnlineClient<PolkadotConfig>,
	hub: &OnlineClient<PolkadotConfig>,
	penpal: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	// Asset Hub has no sudo: its root calls come from the relay chain as superuser.
	log::info!("Opening channels {ASSET_HUB} <-> {SENDER}");
	tokio::try_join!(
		hub_root(relay, hub, open_tx(SENDER, 0)),
		hub_root(relay, hub, accept_tx(SENDER, 0)),
		sudo_in_block(penpal, open_call(ASSET_HUB, 0)),
		sudo_in_block(penpal, accept_call(ASSET_HUB, 0)),
	)?;
	tokio::try_join!(
		wait_open_finalized(hub, penpal, ASSET_HUB, SENDER, 0),
		wait_open_finalized(penpal, hub, SENDER, ASSET_HUB, 0),
	)?;
	Ok(())
}

/// Penpal's genesis PEN/WND pool, from Alice's genesis WND: Penpal buys execution with a foreign
/// asset only through a pool with its native asset.
pub(super) fn penpal_wnd_pool() -> serde_json::Value {
	serde_json::json!({ "assetConversion": { "pools": [[
		{ "parents": 0, "interior": "Here" },
		{ "parents": 1, "interior": "Here" },
		"5GrwvaEF5zXb26Fz9rcQpDWS57CtERHpNehXCPcNoHGKutQY",
		1_000_000_000_000_u64,
		2_000_000_000_000_u64,
	]] } })
}

/// Dispatch `call` on Asset Hub as root: the relay chain's sudo sends it in an unpaid `Transact`
/// with origin kind `Superuser`.
async fn hub_root(
	relay: &OnlineClient<PolkadotConfig>,
	hub: &OnlineClient<PolkadotConfig>,
	call: subxt::tx::DynamicPayload,
) -> Result<H256, anyhow::Error> {
	let encoded = hub.tx().call_data(&call)?;
	let dest = Value::unnamed_variant(
		"V5",
		[Value::named_composite([
			("parents", Value::u128(0)),
			(
				"interior",
				Value::unnamed_variant(
					"X1",
					[Value::unnamed_composite([Value::unnamed_variant(
						"Parachain",
						[Value::u128(ASSET_HUB.into())],
					)])],
				),
			),
		])],
	);
	let message = xcm(vec![
		Value::named_variant(
			"UnpaidExecution",
			[
				("weight_limit", Value::unnamed_variant("Unlimited", [])),
				("check_origin", Value::unnamed_variant("None", [])),
			],
		),
		Value::named_variant(
			"Transact",
			[
				("origin_kind", Value::unnamed_variant("Superuser", [])),
				("fallback_max_weight", Value::unnamed_variant("None", [])),
				("call", Value::named_composite([("encoded", Value::from_bytes(encoded))])),
			],
		),
	]);
	sudo_in_block(
		relay,
		Value::unnamed_variant(
			"XcmPallet",
			[Value::named_variant("send", [("dest", dest), ("message", message)])],
		),
	)
	.await
}

/// A `VersionedXcm` V5 of `instructions`.
fn xcm(instructions: Vec<Value>) -> Value {
	Value::unnamed_variant(
		"V5",
		[Value::unnamed_composite([Value::unnamed_composite(instructions)])],
	)
}

/// The relay chain's native asset, as a sibling parachain names it.
fn wnd() -> Value {
	Value::named_composite([
		("parents", Value::u128(1)),
		("interior", Value::unnamed_variant("Here", [])),
	])
}

/// [`transfer_in`], checking that the spec-msg lane carried the XCM. Returns its id.
async fn transfer(
	client: &OnlineClient<PolkadotConfig>,
	signer: &zombienet_sdk::subxt_signer::sr25519::Keypair,
	to: u32,
	amount: u128,
	kind: &str,
	beneficiary: [u8; 32],
) -> Result<Vec<u8>, anyhow::Error> {
	let block = client
		.blocks()
		.at(transfer_in(client, signer, to, amount, kind, beneficiary).await?)
		.await?;
	event_field(&block, "SpecMessaging", "XcmSent", "message_id")
		.await?
		.map(|id| flatten(&id))
		.ok_or_else(|| anyhow!("the transfer to {to} sent no XCM over spec-msg"))
}

/// Transfer `amount` WND from `signer` to `beneficiary` on sibling `to`, paying the remote fee in
/// WND, with `kind` the transfer type of both the asset and the fee. Returns the finalized block
/// that holds it.
async fn transfer_in(
	client: &OnlineClient<PolkadotConfig>,
	signer: &zombienet_sdk::subxt_signer::sr25519::Keypair,
	to: u32,
	amount: u128,
	kind: &str,
	beneficiary: [u8; 32],
) -> Result<H256, anyhow::Error> {
	let asset = Value::named_composite([
		("id", Value::unnamed_composite([wnd()])),
		("fun", Value::unnamed_variant("Fungible", [Value::u128(amount)])),
	]);
	let deposit = Value::named_variant(
		"DepositAsset",
		[
			(
				"assets",
				Value::unnamed_variant(
					"Wild",
					[Value::unnamed_variant("AllCounted", [Value::u128(1)])],
				),
			),
			(
				"beneficiary",
				Value::named_composite([
					("parents", Value::u128(0)),
					(
						"interior",
						Value::unnamed_variant(
							"X1",
							[Value::unnamed_composite([Value::named_variant(
								"AccountId32",
								[
									("network", Value::unnamed_variant("None", [])),
									("id", Value::from_bytes(beneficiary)),
								],
							)])],
						),
					),
				]),
			),
		],
	);
	let call = tx(
		"PolkadotXcm",
		"transfer_assets_using_type_and_then",
		vec![
			sibling(to),
			Value::unnamed_variant(
				"V5",
				[Value::unnamed_composite([Value::unnamed_composite([asset])])],
			),
			Value::unnamed_variant(kind, []),
			Value::unnamed_variant("V5", [Value::unnamed_composite([wnd()])]),
			Value::unnamed_variant(kind, []),
			xcm(vec![deposit]),
			Value::unnamed_variant("Unlimited", []),
		],
	);
	log::info!("Transferring {amount} planck of WND to {to} ({kind})");
	let mut progress = client.tx().sign_and_submit_then_watch_default(&call, signer).await?;
	while let Some(status) = progress.next().await {
		let in_block = match status? {
			TxStatus::InFinalizedBlock(in_block) => in_block,
			TxStatus::Error { message } |
			TxStatus::Invalid { message } |
			TxStatus::Dropped { message } => return Err(anyhow!("transfer failed: {message}")),
			_ => continue,
		};
		in_block.wait_for_success().await?;
		return Ok(in_block.block_hash());
	}
	Err(anyhow!("transfer status stream ended"))
}

/// `who`'s free native balance at the finalized block.
async fn free_balance(
	client: &OnlineClient<PolkadotConfig>,
	who: [u8; 32],
) -> Result<u128, anyhow::Error> {
	let query = subxt::dynamic::storage("System", "Account", vec![Value::from_bytes(who)]);
	let Some(account) = client.storage().at_latest().await?.fetch(&query).await? else {
		return Ok(0);
	};
	let value = account.to_value()?;
	let free = value
		.at("data")
		.and_then(|data| data.at("free"))
		.and_then(|free| free.as_u128())
		.ok_or_else(|| anyhow!("no free balance in {value:?}"))?;
	Ok(free)
}
