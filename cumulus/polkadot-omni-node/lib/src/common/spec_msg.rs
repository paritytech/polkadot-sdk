// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// 	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Speculative messaging in `NodeSpec::start_node`.
//!
//! Every node with `--enable-spec-msg` archives the own chain's sends and serves them over the
//! fetch protocol. A collator also runs the receiver: it fetches from the source chains, feeds the
//! messaging inherent and assembles the lifts of each collation. All of it stays idle while the
//! runtime has no `SpecMsgApi`.
//!
//! No peer is configured. The paras to fetch from are the ones the runtime's channels name, and
//! their peers are found through the relay chain DHT and each para's own DHT ([`RelayPeers`]).
//! The own chain's peers, which the archive backfills from, are the ones sync is connected to.

use crate::common::{
	discovery_metrics::Metrics as DiscoveryMetrics,
	relay_peers::{RelayPeers, RelayPeersParams},
	types::{ParachainBackend, ParachainClient},
	ConstructNodeRuntimeApi, NodeBlock,
};
use cumulus_client_spec_msg::{
	fetch_protocol_config, protocol_name, run_archiver, run_backfill, run_receiver,
	run_request_handler, Archive, AuxArchiveStore, Budget, Metrics as DeliveryMetrics,
	NetworkTransport, Outcome, Receiver, Transport, ARCHIVE_PRUNING,
};
use cumulus_primitives_core::{relay_chain::Hash as RelayHash, ParaId};
use cumulus_primitives_spec_messaging_protocol::SpecMsgApi;
use cumulus_relay_chain_interface::RelayChainInterface;
use futures::{Stream, StreamExt};
use parachains_common_types::Hash;
use prometheus_endpoint::Registry;
use sc_network::{
	config::{ClientKademlia, FullNetworkConfiguration, IncomingRequest},
	service::traits::NetworkService,
	Multiaddr, NetworkBackend, NetworkRequest, PeerId, ProtocolName,
};
use sc_network_sync::SyncingService;
use sc_service::TaskManager;
use sp_api::ProvideRuntimeApi;
use sp_runtime::generic::BlockId;
use std::{
	collections::{BTreeMap, BTreeSet, HashMap, HashSet},
	sync::Arc,
	time::Duration,
};

const LOG_TARGET: &str = "spec-msg";

/// How often the own chain's peers are read from sync.
const OWN_PEERS_INTERVAL: Duration = Duration::from_secs(5);
/// How often while sync has no peers, as at startup, so a new node can backfill soon.
const NO_OWN_PEERS_INTERVAL: Duration = Duration::from_secs(1);

/// Speculative messaging configuration.
#[derive(Clone, Debug)]
pub struct SpecMsgConfig {
	/// How many blocks behind the finalized one to keep roots and register history for.
	pub archive_pruning: u64,
}

impl Default for SpecMsgConfig {
	fn default() -> Self {
		Self { archive_pruning: ARCHIVE_PRUNING }
	}
}

/// What [`register_protocol`] set up before the network is built.
pub(crate) struct SpecMsgProtocol {
	/// The fetch protocol's name.
	protocol: ProtocolName,
	/// Its inbound requests.
	requests: async_channel::Receiver<IncomingRequest>,
	/// The relay chain's genesis hash, which also names its `/paranode` protocol.
	relay_chain_genesis: RelayHash,
	/// Opens instances on the other paras' DHTs.
	kademlia: ClientKademlia,
}

/// What [`start`] needs from the node beyond the parachain client.
pub(crate) struct SpecMsgNetwork<Block: NodeBlock> {
	/// The parachain network.
	pub network: Arc<dyn NetworkService>,
	/// The parachain network's sync, whose peers are the own chain's.
	pub sync_service: Arc<SyncingService<Block>>,
	/// The relay chain network, whose DHT names the other paras' nodes.
	pub relay_chain_network: Arc<dyn NetworkService>,
	pub relay_chain_fork_id: Option<String>,
	pub allow_private_ip: bool,
}

/// The receiver a collator feeds its inherent and collations from.
pub(crate) type SpecMsgReceiver = Arc<Receiver<Hash, dyn Transport>>;

/// Register the fetch protocol in the network configuration, and get the handle that opens other
/// paras' DHTs, for [`start`].
pub(crate) async fn register_protocol<Block: NodeBlock, Net: NetworkBackend<Block, Hash>>(
	net_config: &mut FullNetworkConfiguration<Block, Hash, Net>,
	relay_chain_interface: &dyn RelayChainInterface,
) -> Result<SpecMsgProtocol, String> {
	let relay_chain_genesis = relay_chain_interface
		.header(BlockId::Number(0))
		.await
		.map_err(|e| format!("spec-msg: cannot read the relay chain genesis: {e}"))?
		.ok_or("spec-msg: the relay chain has no genesis header")?
		.hash();
	let protocol = protocol_name(relay_chain_genesis);
	let (config, requests) = fetch_protocol_config::<Block, Net>(protocol.clone());
	net_config.add_request_response_protocol(config);
	Ok(SpecMsgProtocol {
		protocol,
		requests,
		relay_chain_genesis,
		kademlia: net_config.client_kademlia(),
	})
}

/// Spawn the archiver and the request handler and, on a collator, the receiver.
pub(crate) fn start<Block, RuntimeApi>(
	config: &SpecMsgConfig,
	client: Arc<ParachainClient<Block, RuntimeApi>>,
	backend: Arc<ParachainBackend<Block>>,
	net: SpecMsgNetwork<Block>,
	relay_chain_interface: Arc<dyn RelayChainInterface>,
	task_manager: &TaskManager,
	registered: SpecMsgProtocol,
	para_id: ParaId,
	collator: bool,
	registry: Option<&Registry>,
) -> Option<SpecMsgReceiver>
where
	Block: NodeBlock,
	RuntimeApi: ConstructNodeRuntimeApi<Block, ParachainClient<Block, RuntimeApi>>,
{
	let delivery_metrics = DeliveryMetrics::register(registry).unwrap_or_else(|error| {
		log::warn!(target: "spec-msg", "Failed to register spec-msg metrics: {error}");
		DeliveryMetrics::default()
	});
	let archive = Arc::new(parking_lot::RwLock::new(
		Archive::open(AuxArchiveStore::new(client.clone())).with_metrics(delivery_metrics.clone()),
	));

	let spawner = task_manager.spawn_handle();
	let discovery_metrics = DiscoveryMetrics::register(registry).unwrap_or_else(|error| {
		tracing::warn!(target: LOG_TARGET, "Could not register peer discovery metrics: {error}");
		DiscoveryMetrics::default()
	});
	let relay_peers = RelayPeers::new(RelayPeersParams {
		own: para_id,
		relay_chain_interface: relay_chain_interface.clone(),
		relay_chain_network: net.relay_chain_network,
		relay_chain_genesis: registered.relay_chain_genesis,
		relay_chain_fork_id: net.relay_chain_fork_id,
		parachain_network: net.network.clone(),
		kademlia: registered.kademlia,
		allow_private_ip: net.allow_private_ip,
		spawner: spawner.clone(),
		metrics: discovery_metrics,
	});
	let own_peers = Arc::new(parking_lot::Mutex::new(Vec::new()));
	spawner.spawn(
		"spec-msg-own-peers",
		Some("spec-msg"),
		read_own_peers(net.sync_service, own_peers.clone()),
	);
	let requests: Arc<dyn NetworkRequest + Send + Sync> = net.network.clone();
	let transport: Arc<dyn Transport> = Arc::new(DiscoveredTransport {
		us: para_id,
		network: net.network,
		requests: NetworkTransport::new(requests, registered.protocol, BTreeMap::new()),
		relay_peers: relay_peers.clone(),
		own_peers,
		known: Default::default(),
	});

	spawner.spawn_blocking(
		"spec-msg-archiver",
		Some("spec-msg"),
		run_archiver::<Block, _, _>(
			client.clone(),
			backend.clone(),
			archive.clone(),
			config.archive_pruning,
		),
	);
	spawner.spawn(
		"spec-msg-backfill",
		Some("spec-msg"),
		run_backfill::<Block, _, _, _>(client.clone(), archive.clone(), para_id, transport.clone()),
	);
	spawner.spawn_blocking(
		"spec-msg-request-handler",
		Some("spec-msg"),
		run_request_handler(archive, registered.requests),
	);
	if !collator {
		return None;
	}

	let receiver: SpecMsgReceiver = Arc::new(
		Receiver::new(para_id, Budget::default(), transport).with_metrics(delivery_metrics),
	);
	// Only the receiver, on a collator, fetches from other paras.
	spawner.spawn(
		"spec-msg-followed-paras",
		Some("spec-msg"),
		follow_watched_paras::<Block, _>(
			client.clone(),
			receiver.clone(),
			relay_chain_interface.clone(),
			relay_peers,
		),
	);
	spawner.spawn(
		"spec-msg-receiver",
		Some("spec-msg"),
		run_receiver::<Block, _, _, _>(client, backend, relay_chain_interface, receiver.clone()),
	);
	Some(receiver)
}
/// [`Transport`] to the peers [`RelayPeers`] found for other paras, and to the own chain's sync
/// peers.
struct DiscoveredTransport {
	us: ParaId,
	network: Arc<dyn NetworkService>,
	requests: NetworkTransport,
	relay_peers: RelayPeers,
	own_peers: Arc<parking_lot::Mutex<Vec<PeerId>>>,
	/// Per para, the addresses of its peers as last listed, which the network has been given.
	known: parking_lot::Mutex<HashMap<ParaId, HashSet<(PeerId, Multiaddr)>>>,
}

#[async_trait::async_trait]
impl Transport for DiscoveredTransport {
	fn peers(&self, source: ParaId) -> Vec<PeerId> {
		if source == self.us {
			return self.own_peers.lock().clone();
		}
		let Some(peers) = self.relay_peers.peers(source) else { return Vec::new() };
		let peers = peers.peers();
		let mut known = self.known.lock();
		for (peer_id, addr) in new_addresses(known.entry(source).or_default(), &peers) {
			self.network.add_known_address(peer_id, addr);
		}
		peers.into_iter().map(|(peer_id, _)| peer_id).collect()
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		self.requests.request(peer, request).await
	}

	fn report(&self, source: ParaId, peer: PeerId, outcome: Outcome) {
		if source == self.us {
			return;
		}
		if let Some(peers) = self.relay_peers.peers(source) {
			peers.report(peer, outcome);
		}
	}
}

/// The addresses of `peers` that `known` does not hold, which then holds exactly those of `peers`,
/// so that it does not grow beyond the peers listed.
fn new_addresses(
	known: &mut HashSet<(PeerId, Multiaddr)>,
	peers: &[(PeerId, Vec<Multiaddr>)],
) -> Vec<(PeerId, Multiaddr)> {
	let current = peers
		.iter()
		.flat_map(|(peer_id, addresses)| addresses.iter().map(|addr| (*peer_id, addr.clone())))
		.collect::<HashSet<_>>();
	let new = current.difference(known).cloned().collect();
	*known = current;
	new
}

/// Keep `own_peers` at the peers sync is connected to.
async fn read_own_peers<Block: NodeBlock>(
	sync_service: Arc<SyncingService<Block>>,
	own_peers: Arc<parking_lot::Mutex<Vec<PeerId>>>,
) {
	loop {
		let peers: Vec<PeerId> = match sync_service.peers_info().await {
			Ok(peers) => peers.into_iter().map(|(peer, _)| peer).collect(),
			Err(_) => return,
		};
		let wait = if peers.is_empty() { NO_OWN_PEERS_INTERVAL } else { OWN_PEERS_INTERVAL };
		*own_peers.lock() = peers;
		tokio::time::sleep(wait).await;
	}
}

/// The other paras the receiver fetches from at `at`: the senders of the channels it consumes and
/// the recipients of the registers it reads. None without a runtime that has `SpecMsgApi`, and
/// `None` if the runtime cannot be asked.
fn channel_paras<Block, RuntimeApi>(
	client: &ParachainClient<Block, RuntimeApi>,
	at: Block::Hash,
) -> Option<BTreeSet<ParaId>>
where
	Block: NodeBlock,
	RuntimeApi: ConstructNodeRuntimeApi<Block, ParachainClient<Block, RuntimeApi>>,
{
	use sp_api::ApiExt;
	let api = client.runtime_api();
	if !api.has_api::<dyn SpecMsgApi<Block>>(at).ok()? {
		return Some(BTreeSet::new());
	}
	let consumed = api.consumed_streams(at).ok()?;
	let senders = consumed.channels.keys().map(|id| id.sender);
	Some(senders.chain(consumed.registers.keys().map(|id| id.recipient)).collect())
}

/// Follow the paras the receiver may fetch from: those the best block's channels name, and the
/// sources of unfinalized consumption records, which a resubmission may still need. Read at
/// startup and at each relay best head, so a record replayed after startup is followed while the
/// parachain best is unchanged.
async fn follow_watched_paras<Block, RuntimeApi>(
	client: Arc<ParachainClient<Block, RuntimeApi>>,
	receiver: SpecMsgReceiver,
	relay_chain_interface: Arc<dyn RelayChainInterface>,
	relay_peers: RelayPeers,
) where
	Block: NodeBlock,
	RuntimeApi: ConstructNodeRuntimeApi<Block, ParachainClient<Block, RuntimeApi>>,
{
	let heads = match relay_chain_interface.new_best_notification_stream().await {
		Ok(heads) => heads,
		Err(error) => {
			tracing::error!(target: LOG_TARGET, %error, "No relay chain heads: following no para.");
			return;
		},
	};
	let watched = || {
		let mut paras = channel_paras(&client, client.chain_info().best_hash)?;
		paras.extend(receiver.live_sources());
		Some(paras)
	};
	follow_on_heads(heads, watched, |paras| relay_peers.follow(paras)).await
}

/// Call `follow` with `watched()` now and after each of `heads`, whenever it changes. `None` keeps
/// the last set.
async fn follow_on_heads<H>(
	mut heads: impl Stream<Item = H> + Unpin,
	watched: impl Fn() -> Option<BTreeSet<ParaId>>,
	follow: impl Fn(&BTreeSet<ParaId>),
) {
	let mut current = None;
	loop {
		if let Some(paras) = watched().filter(|paras| current.as_ref() != Some(paras)) {
			tracing::debug!(target: LOG_TARGET, ?paras, "Following these paras.");
			follow(&paras);
			current = Some(paras);
		}
		if heads.next().await.is_none() {
			return;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn addr(port: u16) -> Multiaddr {
		format!("/ip4/8.8.8.8/tcp/{port}").parse().expect("a test address; qed")
	}

	#[test]
	fn watched_paras_are_followed_at_startup_and_on_each_relay_head() {
		let (a, b) = (ParaId::from(2000), ParaId::from(2001));
		// Startup: a channel from A. Then a replayed record needs B while the best block's
		// channels are unchanged, a head changes nothing, the record finalizes, and the runtime
		// cannot be asked.
		let views = parking_lot::Mutex::new(std::collections::VecDeque::from([
			Some(BTreeSet::from([a])),
			Some(BTreeSet::from([a, b])),
			Some(BTreeSet::from([a, b])),
			Some(BTreeSet::from([a])),
			None,
		]));
		let followed = parking_lot::Mutex::new(Vec::new());
		futures::executor::block_on(follow_on_heads(
			futures::stream::iter([(); 4]),
			|| views.lock().pop_front().flatten(),
			|paras| followed.lock().push(paras.clone()),
		));
		assert_eq!(
			*followed.lock(),
			[BTreeSet::from([a]), BTreeSet::from([a, b]), BTreeSet::from([a])]
		);
	}

	#[test]
	fn only_new_addresses_are_given_and_known_holds_the_latest_peers_only() {
		let (a, b) = (PeerId::random(), PeerId::random());
		let mut known = HashSet::new();
		let mut given = new_addresses(&mut known, &[(a, vec![addr(1), addr(2)])]);
		given.sort_by_key(|(_, addr)| addr.to_string());
		assert_eq!(given, vec![(a, addr(1)), (a, addr(2))]);
		assert!(new_addresses(&mut known, &[(a, vec![addr(1), addr(2)])]).is_empty());

		// A peer that left is forgotten, and given again if it comes back.
		assert_eq!(new_addresses(&mut known, &[(b, vec![addr(1)])]), vec![(b, addr(1))]);
		assert_eq!(known, HashSet::from([(b, addr(1))]));
		assert_eq!(new_addresses(&mut known, &[(a, vec![addr(2)])]), vec![(a, addr(2))]);
	}
}
