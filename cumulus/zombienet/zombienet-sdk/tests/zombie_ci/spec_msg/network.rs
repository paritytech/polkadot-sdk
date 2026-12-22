// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! The network: para and node ids, ports, and [`spawn_network`] for each [`NetworkMode`].

use super::*;

pub(super) const SENDER: u32 = 2000;

pub(super) const RECEIVER: u32 = 2001;

pub(super) const THIRD: u32 = 2002;

pub(super) const SENDER_COLLATOR: &str = "charlie";

pub(super) const RECEIVER_COLLATOR: &str = "dave";

pub(super) const SECOND_RECEIVER_COLLATOR: &str = "ferdie";

pub(super) const SENDER_P2P_PORT: u16 = 30_500;

pub(super) const RECEIVER_P2P_PORT: u16 = 30_501;

pub(super) const RELAY_RPC_PORT: u16 = 30_510;

pub(super) const SENDER_RPC_PORT: u16 = 30_511;

pub(super) const RECEIVER_RPC_PORT: u16 = 30_512;

/// Log at `info` unless `RUST_LOG` says otherwise.
pub(super) fn init_logger() {
	let _ = env_logger::try_init_from_env(
		env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
	);
}

pub(super) async fn client(
	network: &Network<LocalFileSystem>,
	name: &str,
) -> Result<OnlineClient<PolkadotConfig>, anyhow::Error> {
	Ok(network.get_node(name)?.wait_client().await?)
}

/// The relay chain's, the sender's and the receiver's clients.
pub(super) async fn clients(
	network: &Network<LocalFileSystem>,
) -> Result<
	(OnlineClient<PolkadotConfig>, OnlineClient<PolkadotConfig>, OnlineClient<PolkadotConfig>),
	anyhow::Error,
> {
	Ok((
		client(network, "alice").await?,
		client(network, SENDER_COLLATOR).await?,
		client(network, RECEIVER_COLLATOR).await?,
	))
}

pub(super) fn flag(name: &str) -> bool {
	std::env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// The relay chain the network runs on: `SPEC_MSG_RELAY=westend`, else Rococo.
pub(super) fn relay() -> &'static str {
	match std::env::var("SPEC_MSG_RELAY").as_deref() {
		Ok("westend") => "westend",
		Ok("rococo") | Err(_) => "rococo",
		Ok(other) => panic!("SPEC_MSG_RELAY must be rococo or westend, not {other}"),
	}
}

/// The number of a chain's latest finalized block.
pub(super) async fn finalized_number(
	client: &OnlineClient<PolkadotConfig>,
) -> Result<u32, anyhow::Error> {
	Ok(client.blocks().at_latest().await?.number())
}

/// Whether both chains have finalized at least the given block numbers.
pub(super) async fn advanced(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	(sender_at, receiver_at): (u32, u32),
) -> Result<bool, anyhow::Error> {
	Ok(finalized_number(sender).await? >= sender_at &&
		finalized_number(receiver).await? >= receiver_at)
}

#[derive(PartialEq, Eq)]
pub(super) enum NetworkMode {
	Ordinary,
	TwoAuthors,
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
pub(super) const HIDDEN_NODE: &str = "eve";

pub(super) const HIDDEN_P2P_PORT: u16 = 30_502;

pub(super) const HIDDEN_RPC_PORT: u16 = 30_513;

/// No node is told any peer: each finds the other chains' nodes through the relay chain DHT.
pub(super) async fn spawn_network(
	mode: NetworkMode,
) -> Result<Network<LocalFileSystem>, anyhow::Error> {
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
			if mode == NetworkMode::TwoAuthors {
				let second = if id == SENDER { "eve" } else { SECOND_RECEIVER_COLLATOR };
				return p.with_collator(|n| n.with_name(second));
			}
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
			// The monitor takes a node a test restarts for a crashed one.
			let restarts = matches!(mode, NetworkMode::Restarts | NetworkMode::Withhold { .. });
			let settings = settings.with_tear_down_on_failure(!restarts);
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
	let relay = client(&network, "alice").await?;
	// Each registered parachain already has a dedicated core after the two extra genesis cores.
	assign_cores(&relay, SENDER, vec![0]).await?;
	assign_cores(&relay, receiver, vec![1]).await?;
	Ok(network)
}
