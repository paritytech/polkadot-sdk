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

//! The peers of other paras, found on their DHTs.
//!
//! For every para this node exchanges messages with, `relay_peers` builds a [`BootnodeRecord`]
//! from the para's providers on the relay chain DHT (RFC-0008): the para's DHT and some of its
//! nodes. [`discover`] runs a client-mode Kademlia instance on the DHT the latest record names,
//! seeded with the record's nodes, to find more of the para's peers.
//!
//! It opens the instance when a record first appears, and a new one when a record names another
//! genesis hash or fork id. When the record is cleared, it closes the instance and forgets the
//! para's peers, the ones it found included. Peers it banned stay banned. If a record appears
//! again, it opens a new instance and starts over.
//!
//! The peers are kept in an [`AddressRecord`], for the messaging layer to dial through [`Peers`]:
//! the record's nodes (its bootnodes), and up to [`MAX_DISCOVERED_PEERS`] peers found on the DHT.
//! Any provider on the relay chain DHT can name a bootnode, so both follow the same rules. The
//! messaging layer reports how each request went: a peer that fails [`FAILURES_TO_REMOVE`] times
//! in a row is removed, as is one that has not served for [`UNSERVED_FOR`] over at least
//! [`UNSERVED_ASKS`] requests, and one whose data fails verification is banned.
//!
//! An address is used only if any `/p2p/<peer id>` in it names its peer and, unless
//! `--allow-private-ip` applies, its host is global.

use super::discovery_metrics::{Metrics, PeerGauge};
use cumulus_client_spec_msg::Outcome;
use futures::{Stream, StreamExt};
use sc_network::{
	config::{ClientKademlia, Litep2pKademliaEvent, Litep2pKademliaHandle, Litep2pKademliaQueryId},
	multiaddr::Protocol,
	utils::{is_global_address, LruHashSet},
	Multiaddr, NetworkStateInfo, PeerId,
};
use std::{
	collections::HashSet,
	future::Future,
	num::NonZeroUsize,
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	time::{Duration, Instant},
};

/// Log target for this module.
pub(crate) const LOG_TARGET: &str = "para-peers";

/// How often the reader asks a para's DHT for more of its peers: one discovery round.
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(30);

/// The most peers of a para found on its DHT that are kept, bootnodes not counted: enough to
/// survive a few going away between rounds, few enough to keep the dials they cost small.
const MAX_DISCOVERED_PEERS: usize = 20;

/// The most new peers one discovery round adds, so that one response cannot fill the record and
/// the slots fill from the answers of several rounds.
const MAX_NEW_PEERS_PER_ROUND: usize = 5;

/// The most nodes a record names, and so the most bootnodes: as many as a relay chain DHT round
/// asks.
pub(crate) const MAX_BOOTNODES: usize = 16;

/// The most addresses kept for a peer.
pub(crate) const MAX_ADDRESSES_PER_PEER: usize = 8;

/// The most banned peers of a para remembered; the least recently banned is forgotten first.
const MAX_BANNED: usize = 1024;

/// Failures in a row after which a peer is removed: one timeout does not cost a peer its slot,
/// while a dead one is gone after a few requests.
const FAILURES_TO_REMOVE: u32 = 3;

/// With [`UNSERVED_FOR`], when a peer that keeps not serving is removed, whatever the reason:
/// refusing, busy or silent. Enough requests that an honest peer that is behind for a while is
/// kept.
const UNSERVED_ASKS: u32 = 10;

/// How long a peer may go without serving, over at least [`UNSERVED_ASKS`] requests, before it
/// is removed: two rounds on the relay chain DHT, so its slot goes to a peer that may serve.
const UNSERVED_FOR: Duration = Duration::from_secs(10 * 60);

/// The most other paras followed, each with its own instance and connections: more than a para
/// exchanges messages with, few enough to bound what following them costs.
const MAX_FOLLOWED_PARAS: usize = 16;

/// The fork id of a chain. Empty for a chain without one.
pub(crate) type ForkId = Vec<u8>;

/// A para's DHT and some of its nodes, each with the addresses it can be dialled at.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct BootnodeRecord {
	/// Genesis hash of the chain.
	pub genesis: [u8; 32],
	/// Fork id of the chain: only letters, digits, `-` and `_`, as `relay_peers` checks.
	pub fork_id: ForkId,
	/// At most [`MAX_BOOTNODES`], each with at most [`MAX_ADDRESSES_PER_PEER`] addresses that
	/// [`is_usable`] accepts.
	pub nodes: Vec<(PeerId, Vec<Multiaddr>)>,
}

/// The paras of `from` to follow, each once, without `own`, ours, and at most
/// [`MAX_FOLLOWED_PARAS`] of them, the lowest ids first.
pub(crate) fn paras_to_follow(from: &[u32], own: u32) -> Vec<u32> {
	let mut paras = from.to_vec();
	paras.sort_unstable();
	paras.dedup();
	paras.retain(|&para_id| {
		if para_id == own {
			tracing::warn!(target: LOG_TARGET, para_id, "Not following the bootnodes of our own para.");
		}
		para_id != own
	});
	if paras.len() > MAX_FOLLOWED_PARAS {
		let skipped = paras.split_off(MAX_FOLLOWED_PARAS);
		tracing::warn!(target: LOG_TARGET, ?skipped, max = MAX_FOLLOWED_PARAS, "Too many paras to follow the bootnodes of; skipping those with the highest ids.");
	}
	paras
}

/// A bootnode or a peer found on the DHT.
struct Discovered {
	peer_id: PeerId,
	addresses: Vec<Multiaddr>,
	/// Failed or refused requests since the last success.
	failures: u32,
	/// Requests it did not serve since it last served or was added.
	unserved: u32,
	/// When it last served or was added.
	since: Instant,
}

impl Discovered {
	fn new(peer_id: PeerId, addresses: Vec<Multiaddr>, now: Instant) -> Self {
		Self { peer_id, addresses, failures: 0, unserved: 0, since: now }
	}

	/// Note `outcome`, at `now`. Returns whether the peer is to be removed.
	fn note(&mut self, outcome: Outcome, now: Instant) -> bool {
		match outcome {
			Outcome::Served => {
				self.failures = 0;
				self.unserved = 0;
				self.since = now;
				return false;
			},
			Outcome::Failed | Outcome::Refused => self.failures += 1,
			Outcome::Declined | Outcome::Bad => {},
		}
		self.unserved += 1;
		self.failures >= FAILURES_TO_REMOVE ||
			(self.unserved >= UNSERVED_ASKS &&
				now.saturating_duration_since(self.since) >= UNSERVED_FOR)
	}
}

/// The peers of a para this node knows, each with its addresses: the bootnodes of the latest
/// record, and up to [`MAX_DISCOVERED_PEERS`] peers found on the para's DHT, never this node.
///
/// A peer found on the DHT only takes a free slot, and never pushes out another; at most
/// [`MAX_NEW_PEERS_PER_ROUND`] take one per discovery round. The bootnodes are kept in a list of
/// their own, so that peers found on the DHT cannot push them out. Either kind is removed by the
/// rules of [`Discovered::note`], and may come back if a record names it or the DHT finds it
/// again; one whose data fails verification is banned.
struct AddressRecord {
	para_id: u32,
	allow_private_ip: bool,
	local_peer_id: PeerId,
	/// This node's own addresses, without `/p2p`, as last told.
	own_addresses: HashSet<Multiaddr>,
	/// The bootnodes of the latest record, apart from the discovered peers.
	bootnodes: Vec<Discovered>,
	/// In the order they were found.
	discovered: Vec<Discovered>,
	/// Discovered peers added since the current discovery round started.
	added_this_round: usize,
	banned: LruHashSet<PeerId>,
	metrics: Metrics,
	gauge: Option<PeerGauge>,
}

impl AddressRecord {
	fn new(para_id: u32, allow_private_ip: bool, local_peer_id: PeerId, metrics: Metrics) -> Self {
		Self {
			para_id,
			allow_private_ip,
			local_peer_id,
			own_addresses: HashSet::new(),
			bootnodes: Vec::new(),
			discovered: Vec::new(),
			added_this_round: 0,
			metrics,
			gauge: None,
			// The limit of an `LruHashSet` is exclusive.
			banned: LruHashSet::new(
				NonZeroUsize::new(MAX_BANNED + 1).expect("one more than a count is not zero; qed"),
			),
		}
	}

	fn update_gauge(&self) {
		if let Some(gauge) = &self.gauge {
			gauge.set(self.bootnodes.len(), self.discovered.len());
		}
	}

	/// Replace the bootnodes with the first [`MAX_BOOTNODES`] of `nodes` other than this node and
	/// not banned, keeping the discovered peers. A discovered peer that is now a bootnode leaves
	/// its slot, and its addresses are added to the record's. A peer that stays a bootnode
	/// keeps its counts.
	fn set_bootnodes(&mut self, nodes: Vec<(PeerId, Vec<Multiaddr>)>, now: Instant) {
		let mut previous = std::mem::take(&mut self.bootnodes);
		let mut bootnodes: Vec<Discovered> = Vec::new();
		for (peer_id, addresses) in nodes {
			if peer_id == self.local_peer_id || self.banned.contains(&peer_id) {
				continue;
			}
			if let Some(known) = bootnodes.iter_mut().find(|known| known.peer_id == peer_id) {
				merge(&mut known.addresses, addresses);
			} else if bootnodes.len() < MAX_BOOTNODES {
				let mut bootnode = match previous.iter().position(|known| known.peer_id == peer_id)
				{
					Some(index) => previous.swap_remove(index),
					None => Discovered::new(peer_id, Vec::new(), now),
				};
				bootnode.addresses.clear();
				merge(&mut bootnode.addresses, addresses);
				bootnodes.push(bootnode);
			}
		}
		self.discovered.retain(|peer| {
			let Some(bootnode) =
				bootnodes.iter_mut().find(|bootnode| bootnode.peer_id == peer.peer_id)
			else {
				return true;
			};
			merge(&mut bootnode.addresses, peer.addresses.iter().cloned());
			false
		});
		self.bootnodes = bootnodes;
		self.update_gauge();
	}

	/// Forget the bootnodes and the discovered peers. The banned peers stay banned.
	fn clear(&mut self) {
		self.bootnodes.clear();
		self.discovered.clear();
		self.update_gauge();
	}

	/// Make `addresses` this node's own, which no discovered peer keeps.
	fn set_own_addresses(&mut self, addresses: impl IntoIterator<Item = Multiaddr>) {
		self.own_addresses = addresses.into_iter().map(without_peer_id).collect();
	}

	/// Start a discovery round, in which up to [`MAX_NEW_PEERS_PER_ROUND`] peers may be added.
	fn start_round(&mut self) {
		self.added_this_round = 0;
	}

	/// Note `peer_id` found on the DHT at `addresses`, at `now`. Of those, only the ones
	/// [`is_usable`] accepts and that are not this node's own are kept. A known peer, a bootnode
	/// included, gets the new addresses; a new one with any is added if a slot is free, this round
	/// has added fewer than [`MAX_NEW_PEERS_PER_ROUND`], and it is neither banned nor this node.
	/// Returns whether it was added.
	fn discovered(
		&mut self,
		peer_id: PeerId,
		addresses: impl IntoIterator<Item = Multiaddr>,
		now: Instant,
	) -> bool {
		if peer_id == self.local_peer_id || self.banned.contains(&peer_id) {
			return false;
		}
		let usable = addresses
			.into_iter()
			.filter(|addr| {
				is_usable(addr, &peer_id, self.allow_private_ip) &&
					!self.own_addresses.contains(&without_peer_id(addr.clone()))
			})
			.collect::<Vec<_>>();
		if let Some(known) = self
			.bootnodes
			.iter_mut()
			.chain(&mut self.discovered)
			.find(|peer| peer.peer_id == peer_id)
		{
			merge(&mut known.addresses, usable);
			return false;
		}
		let mut addresses = Vec::new();
		merge(&mut addresses, usable);
		if addresses.is_empty() ||
			self.is_full() ||
			self.added_this_round >= MAX_NEW_PEERS_PER_ROUND
		{
			return false;
		}
		tracing::debug!(target: LOG_TARGET, para_id = self.para_id, %peer_id, "Discovered a peer of the para.");
		self.discovered.push(Discovered::new(peer_id, addresses, now));
		self.added_this_round += 1;
		self.metrics.peer_event("discovered");
		self.update_gauge();
		true
	}

	/// Whether every slot for a discovered peer is taken.
	fn is_full(&self) -> bool {
		self.discovered.len() >= MAX_DISCOVERED_PEERS
	}

	/// Act on how a request to `peer_id` went, at `now`.
	fn report(&mut self, peer_id: PeerId, outcome: Outcome, now: Instant) {
		let para_id = self.para_id;
		if outcome == Outcome::Bad {
			// A peer that already left the record, e.g. after failures, is banned too.
			tracing::debug!(target: LOG_TARGET, para_id, %peer_id, "A peer of the para returned data that fails verification; banning it.");
			if self.bootnodes.iter().any(|peer| peer.peer_id == peer_id) {
				self.metrics.peer_event("bad_bootnode");
			}
			if self.banned.insert(peer_id) {
				self.metrics.peer_event("banned");
			}
			self.bootnodes.retain(|peer| peer.peer_id != peer_id);
			self.discovered.retain(|peer| peer.peer_id != peer_id);
			self.update_gauge();
			return;
		}
		for peers in [&mut self.bootnodes, &mut self.discovered] {
			if let Some(index) = peers.iter().position(|peer| peer.peer_id == peer_id) {
				if peers[index].note(outcome, now) {
					tracing::debug!(target: LOG_TARGET, para_id, %peer_id, ?outcome, "Removing a peer of the para that does not serve.");
					peers.remove(index);
					self.metrics.peer_event("evicted");
					break;
				}
				return;
			}
		}
		self.update_gauge();
	}

	/// The peers to dial, each with its addresses: the bootnodes first, then the discovered peers.
	fn peers(&self) -> Vec<(PeerId, Vec<Multiaddr>)> {
		self.bootnodes
			.iter()
			.chain(&self.discovered)
			.map(|peer| (peer.peer_id, peer.addresses.clone()))
			.collect()
	}
}

/// Add each of `new` to `addresses`, or move it to the end if `addresses` has it. Beyond
/// [`MAX_ADDRESSES_PER_PEER`], the address that has gone longest without being added again is
/// dropped.
fn merge(addresses: &mut Vec<Multiaddr>, new: impl IntoIterator<Item = Multiaddr>) {
	for addr in new {
		addresses.retain(|known| *known != addr);
		if addresses.len() >= MAX_ADDRESSES_PER_PEER {
			addresses.remove(0);
		}
		addresses.push(addr);
	}
}

/// `addr` without a trailing `/p2p/<peer id>`.
fn without_peer_id(mut addr: Multiaddr) -> Multiaddr {
	if matches!(addr.iter().last(), Some(Protocol::P2p(_))) {
		addr.pop();
	}
	addr
}

/// Whether `addr`, given for `peer_id`, names no other peer and, unless `allow_private_ip`, has a
/// global host.
pub(crate) fn is_usable(addr: &Multiaddr, peer_id: &PeerId, allow_private_ip: bool) -> bool {
	PeerId::try_from_multiaddr(addr).is_none_or(|named| named == *peer_id) &&
		(allow_private_ip || is_global(addr))
}

/// Whether `addr` starts with a host, an IP or a DNS name, and every IP in it is global.
fn is_global(addr: &Multiaddr) -> bool {
	matches!(
		addr.iter().next(),
		Some(
			Protocol::Ip4(_) |
				Protocol::Ip6(_) |
				Protocol::Dns(_) |
				Protocol::Dns4(_) |
				Protocol::Dns6(_)
		)
	) && is_global_address(addr)
}

/// A para's [`AddressRecord`], shared by the reader that fills it and the messaging layer that
/// dials its peers.
#[derive(Clone)]
pub(crate) struct Peers(Arc<Mutex<AddressRecord>>);

impl Peers {
	/// The peers of `para_id`, never `local_peer_id`, keeping non-global addresses only with
	/// `allow_private_ip`.
	pub(crate) fn with_metrics(
		para_id: u32,
		allow_private_ip: bool,
		local_peer_id: PeerId,
		metrics: Metrics,
	) -> Self {
		Self(Arc::new(Mutex::new(AddressRecord::new(
			para_id,
			allow_private_ip,
			local_peer_id,
			metrics,
		))))
	}

	#[cfg(test)]
	fn new(para_id: u32, allow_private_ip: bool, local_peer_id: PeerId) -> Self {
		Self::with_metrics(para_id, allow_private_ip, local_peer_id, Metrics::default())
	}

	/// Expose this record's current peer counts while following its para.
	pub(crate) fn set_gauge(&self, gauge: Option<PeerGauge>) {
		let mut record = self.lock();
		record.gauge = gauge;
		record.update_gauge();
	}

	fn lock(&self) -> MutexGuard<'_, AddressRecord> {
		// The record is left consistent by every method, so one that panicked left it usable.
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Report how a request to `peer_id` went.
	pub(crate) fn report(&self, peer_id: PeerId, outcome: Outcome) {
		self.lock().report(peer_id, outcome, Instant::now())
	}

	/// The peers to dial, each with its addresses: the bootnodes first, then the discovered peers.
	pub(crate) fn peers(&self) -> Vec<(PeerId, Vec<Multiaddr>)> {
		self.lock().peers()
	}
}

/// Opens client-mode Kademlia instances: [`ClientKademlia`], or a stand-in in the tests.
pub(crate) trait Join {
	/// Open an instance on the DHT of the chain with `genesis` and `fork_id`; `None` if it
	/// cannot be opened.
	fn join(
		&self,
		genesis: &[u8],
		fork_id: Option<&str>,
		allow_private_ip: bool,
	) -> impl Future<Output = Option<Litep2pKademliaHandle>> + Send;
}

impl Join for ClientKademlia {
	fn join(
		&self,
		genesis: &[u8],
		fork_id: Option<&str>,
		allow_private_ip: bool,
	) -> impl Future<Output = Option<Litep2pKademliaHandle>> + Send {
		self.open(genesis, fork_id, allow_private_ip)
	}
}

/// A client-mode Kademlia instance on a para's DHT.
struct Dht {
	handle: Litep2pKademliaHandle,
	/// The genesis hash and fork id of the record the instance was opened for.
	genesis: [u8; 32],
	fork_id: ForkId,
	/// The discovery query in flight.
	query: Option<PendingQuery>,
}

struct PendingQuery {
	id: Litep2pKademliaQueryId,
	metrics: Metrics,
	result: &'static str,
}

impl Drop for PendingQuery {
	fn drop(&mut self) {
		self.metrics.dht_query(self.result);
	}
}

impl Dht {
	/// Whether `record` names the DHT this instance is on.
	fn serves(&self, record: &BootnodeRecord) -> bool {
		self.genesis == record.genesis && self.fork_id == record.fork_id
	}

	/// Add `nodes` to the routing table.
	async fn seed(&mut self, nodes: &[(PeerId, Vec<Multiaddr>)]) {
		for (peer_id, addresses) in nodes {
			let addresses = addresses.iter().cloned().map(Into::into).collect();
			self.handle.add_known_peer((*peer_id).into(), addresses).await;
		}
	}

	/// Ask the DHT for more peers, unless a query of this instance is still in flight.
	async fn query(&mut self, metrics: &Metrics) {
		if self.query.is_none() {
			self.query = Some(PendingQuery {
				id: self.handle.find_node(PeerId::random().into()).await,
				metrics: metrics.clone(),
				result: "abandoned",
			});
		} else {
			metrics.dht_query("skipped_in_flight");
		}
	}

	/// Note that the query `query_id` ended.
	fn ended(&mut self, query_id: Litep2pKademliaQueryId, result: &'static str) {
		if let Some(query) = self.query.as_mut().filter(|query| query.id == query_id) {
			query.result = result;
			self.query = None;
		}
	}
}

/// The next event of `dht`, or never without one.
async fn next_event(dht: &mut Option<Dht>) -> Option<Litep2pKademliaEvent> {
	match dht {
		Some(dht) => dht.handle.next().await,
		None => futures::future::pending().await,
	}
}

/// Act on each of `records`, `None` clearing it, while discovering the para's peers on the DHT
/// the latest record names. Returns when `records` ends. `peers` outlives evictions from the
/// routing table, changes of DHT and this run, for the messaging layer; its para and
/// `allow_private_ip` are the run's.
pub(crate) async fn discover(
	peers: Peers,
	mut records: impl Stream<Item = Option<BootnodeRecord>> + Unpin,
	kademlia: impl Join,
	local: impl NetworkStateInfo,
) {
	let (para_id, allow_private_ip, metrics) = {
		let record = peers.lock();
		(record.para_id, record.allow_private_ip, record.metrics.clone())
	};
	let mut dht = None;
	let mut discovery = tokio::time::interval(DISCOVERY_INTERVAL);
	// A DHT opened late is queried once, not once for every interval it missed.
	discovery.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	loop {
		tokio::select! {
			record = records.next() => {
				let Some(record) = record else { break };
				if on_record(&mut dht, &kademlia, &peers, para_id, allow_private_ip, record).await {
					discovery.reset_immediately();
				}
			},
			event = next_event(&mut dht) => match event {
				Some(Litep2pKademliaEvent::FindNodeSuccess { query_id, peers: found, .. }) => {
					if let Some(dht) = dht.as_mut() {
						dht.ended(query_id, "succeeded");
					}
					let mut record = peers.lock();
					record.set_own_addresses(
						local.listen_addresses().into_iter().chain(local.external_addresses()),
					);
					let now = Instant::now();
					for (peer, addresses) in found {
						let addresses = addresses.into_iter().map(Multiaddr::from);
						record.discovered(peer.into(), addresses, now);
					}
				},
				Some(Litep2pKademliaEvent::QueryFailed { query_id }) => {
					if let Some(dht) = dht.as_mut() {
						dht.ended(query_id, "failed");
					}
				},
				Some(_) => {},
				None => {
					tracing::warn!(target: LOG_TARGET, para_id, "The instance on the para's DHT ended; the next record joins it again.");
					dht = None;
				},
			},
			_ = discovery.tick(), if dht.is_some() => {
				let full = {
					let mut record = peers.lock();
					record.start_round();
					record.is_full()
				};
				if let Some(dht) = dht.as_mut().filter(|_| !full) {
					dht.query(&metrics).await;
				}
			},
		}
	}
}

/// Seed `dht` with `record`, opening an instance first if the record names a DHT `dht` is not
/// on, and make the record's nodes the bootnodes in `peers`. A cleared record closes the instance
/// and forgets the para's peers, except the banned ones. An instance that cannot be opened leaves
/// `dht` as it is. Returns whether an instance was opened.
async fn on_record(
	dht: &mut Option<Dht>,
	kademlia: &impl Join,
	peers: &Peers,
	para_id: u32,
	allow_private_ip: bool,
	record: Option<BootnodeRecord>,
) -> bool {
	let Some(record) = record else {
		if let Some(previous) = dht.take() {
			tracing::info!(target: LOG_TARGET, para_id, "No longer following the para; left its DHT.");
			// Waits until the instance has released its protocol names, so that following the
			// para again can reopen the same DHT.
			previous.handle.shutdown().await;
		}
		peers.lock().clear();
		return false;
	};
	let mut opened = false;
	if !dht.as_ref().is_some_and(|dht| dht.serves(&record)) {
		let fork_id = core::str::from_utf8(&record.fork_id)
			.expect("relay_peers checks a fork id is ASCII; qed");
		let fork_id = Some(fork_id).filter(|id| !id.is_empty());
		match kademlia.join(&record.genesis, fork_id, allow_private_ip).await {
			Some(handle) => {
				peers.lock().metrics.dht_join("joined");
				tracing::info!(target: LOG_TARGET, para_id, "Joined the para's DHT.");
				let new = Dht {
					handle,
					genesis: record.genesis,
					fork_id: record.fork_id.clone(),
					query: None,
				};
				if let Some(previous) = dht.replace(new) {
					// Waits until the instance has released its protocol names.
					previous.handle.shutdown().await;
				}
				opened = true;
			},
			// The libp2p backend cannot open one. The record's nodes are still the para's peers:
			// only the peers the para's DHT would add are missing.
			None => {
				peers.lock().metrics.dht_join("failed");
				tracing::error!(target: LOG_TARGET, para_id, "Unable to join the para's DHT; using only the nodes of its record.")
			},
		}
	}
	let nodes = {
		let mut record_peers = peers.lock();
		record_peers.set_bootnodes(record.nodes, Instant::now());
		record_peers.peers()[..record_peers.bootnodes.len()].to_vec()
	};
	if let Some(dht) = dht {
		dht.seed(&nodes).await;
	}
	opened
}

#[cfg(test)]
mod tests {
	use super::*;
	use sp_core::{ed25519, Pair as _};

	fn peer(seed: u32) -> PeerId {
		let mut secret = [0; 32];
		secret[..4].copy_from_slice(&seed.to_le_bytes());
		let pair = ed25519::Pair::from_seed(&secret);
		PeerId::from_ed25519(&pair.public().0).expect("an ed25519 key is a peer id; qed")
	}

	/// A peer seed above those of the peers a test fills a record with.
	const NEW: u32 = 1 << 20;

	/// This node's peer.
	fn ours() -> PeerId {
		peer(u32::MAX)
	}

	/// This node's network: [`ours`], listening on [`at`] port 1000, reachable at port 1001.
	struct Local;

	impl NetworkStateInfo for Local {
		fn external_addresses(&self) -> Vec<Multiaddr> {
			vec![at(1001).with(Protocol::P2p(ours().into()))]
		}

		fn listen_addresses(&self) -> Vec<Multiaddr> {
			vec![at(1000)]
		}

		fn local_peer_id(&self) -> PeerId {
			ours()
		}
	}

	impl AddressRecord {
		/// [`Self::discovered`] in a round of its own.
		fn found(
			&mut self,
			peer_id: PeerId,
			addresses: impl IntoIterator<Item = Multiaddr>,
		) -> bool {
			self.start_round();
			self.discovered(peer_id, addresses, Instant::now())
		}
	}

	fn address_record(allow_private_ip: bool) -> AddressRecord {
		AddressRecord::new(0, allow_private_ip, ours(), Metrics::default())
	}

	fn shared_peers() -> Peers {
		Peers::new(0, false, ours())
	}

	fn parse(addr: &str) -> Multiaddr {
		addr.parse().expect("the test's addresses parse; qed")
	}

	fn address(seed: u32, addr: &str) -> Multiaddr {
		parse(&format!("{addr}/p2p/{}", peer(seed)))
	}

	/// A global address of a discovered peer; Kademlia reports addresses without the peer id.
	fn at(port: u16) -> Multiaddr {
		parse(&format!("/ip4/8.8.8.8/tcp/{port}"))
	}

	/// The node of `seed` at `addr`.
	fn node(seed: u32, addr: &str) -> (PeerId, Vec<Multiaddr>) {
		(peer(seed), vec![address(seed, addr)])
	}

	fn record(nodes: &[(u32, &str)]) -> BootnodeRecord {
		BootnodeRecord {
			genesis: [1; 32],
			fork_id: Default::default(),
			nodes: nodes.iter().map(|(seed, addr)| node(*seed, addr)).collect(),
		}
	}

	fn ids(record: &AddressRecord) -> Vec<PeerId> {
		record.peers().into_iter().map(|(peer_id, _)| peer_id).collect()
	}

	/// A record with the discovered peers of seeds `10..10 + MAX_DISCOVERED_PEERS`.
	fn full(allow_private_ip: bool) -> AddressRecord {
		let mut record = address_record(allow_private_ip);
		for seed in 10..10 + MAX_DISCOVERED_PEERS as u32 {
			assert!(record.found(peer(seed), [at(1)]));
		}
		record
	}

	/// Report `outcome` for `peer_id` `times` times, at `now`.
	fn report(record: &mut AddressRecord, peer_id: PeerId, outcome: Outcome, times: u32) {
		let now = Instant::now();
		for _ in 0..times {
			record.report(peer_id, outcome, now);
		}
	}

	#[test]
	fn peer_events_and_gauges_follow_removals_from_both_sources() {
		let registry = prometheus_endpoint::Registry::new();
		let metrics = Metrics::register(Some(&registry)).expect("fresh registry; qed");
		let peers = Peers::with_metrics(1, false, ours(), metrics.clone());
		peers.set_gauge(metrics.follow(1.into()));
		let mut record = peers.lock();
		assert!(record.found(peer(2), [at(1)]));
		record.set_bootnodes(vec![(peer(1), vec![at(1)])], Instant::now());
		report(&mut record, peer(1), Outcome::Bad, 2);
		report(&mut record, peer(2), Outcome::Failed, FAILURES_TO_REMOVE);
		let samples = crate::common::discovery_metrics::scrape(&registry);
		for event in ["discovered", "bad_bootnode", "banned", "evicted"] {
			assert!(samples.contains(&format!("peer_events_total{{event=\"{event}\"}} 1\n")));
		}
		for origin in ["para_dht", "relay_bootnode"] {
			assert!(samples
				.contains(&format!("discovery_peers{{origin=\"{origin}\",para_id=\"1\"}} 0\n")));
		}
	}

	#[tokio::test]
	async fn counts_queries_skipped_while_busy_and_abandoned_on_drop() {
		let registry = prometheus_endpoint::Registry::new();
		let metrics = Metrics::register(Some(&registry)).expect("fresh registry; qed");
		let (_config, handle) = litep2p::protocol::libp2p::kademlia::ConfigBuilder::new().build();
		let mut dht = Dht { handle, genesis: [1; 32], fork_id: Vec::new(), query: None };
		for result in ["succeeded", "failed"] {
			dht.query(&metrics).await;
			let id = dht.query.as_ref().expect("a query was started; qed").id;
			dht.ended(id, result);
		}
		dht.query(&metrics).await;
		dht.query(&metrics).await;
		drop(dht);
		let samples = crate::common::discovery_metrics::scrape(&registry);
		for result in ["succeeded", "failed", "skipped_in_flight", "abandoned"] {
			assert!(samples.contains(&format!("dht_queries_total{{result=\"{result}\"}} 1\n")));
		}
	}

	#[test]
	fn an_address_is_usable_if_it_names_its_peer_or_none_and_is_global_unless_allowed() {
		let usable =
			|addr: &str, allow_private_ip| is_usable(&parse(addr), &peer(1), allow_private_ip);
		for global in
			["/ip4/8.8.8.8/tcp/1", "/dns/b.example.org/tcp/1/wss", "/ip4/8.8.8.8/udp/1/quic-v1"]
		{
			assert!(usable(global, false), "{global}");
			assert!(usable(&format!("{global}/p2p/{}", peer(1)), false), "{global} with its peer");
			assert!(!usable(&format!("{global}/p2p/{}", peer(2)), true), "{global}, another peer");
		}
		for private in ["/ip4/127.0.0.1/tcp/1", "/ip4/10.0.0.1/tcp/1", "/ip6/::1/tcp/1"] {
			assert!(!usable(private, false), "{private}");
			assert!(usable(private, true), "{private} allowed");
		}
	}

	#[test]
	fn an_address_without_a_host_is_not_global() {
		assert!(!is_global(&parse("/memory/1")));
		assert!(!is_global(&parse("/tcp/1")));
		assert!(is_global(&at(1)));
		assert!(is_global(&parse("/dns4/b.example.org/tcp/1")));
	}

	/// A network configuration whose backend never runs, and its handle. While the configuration
	/// lives, opening an instance waits forever; once it is dropped, opening fails.
	type Block = sp_runtime::generic::Block<
		sp_runtime::generic::Header<u32, sp_runtime::traits::BlakeTwo256>,
		sp_runtime::OpaqueExtrinsic,
	>;
	type Config = sc_network::config::FullNetworkConfiguration<
		Block,
		sp_core::H256,
		sc_network::Litep2pNetworkBackend,
	>;

	fn kademlia() -> (Config, ClientKademlia) {
		let mut config = Config::new(&sc_network::config::NetworkConfiguration::new_local(), None);
		let kademlia = config.client_kademlia();
		(config, kademlia)
	}

	/// A cleared record opens no instance, so this run reaches the end of the stream although
	/// opening one would wait forever.
	#[tokio::test]
	async fn a_cleared_record_opens_no_dht() {
		let (_config, kademlia) = kademlia();
		let records = futures::stream::iter([None]);

		let run = discover(shared_peers(), records, kademlia, Local);
		tokio::time::timeout(Duration::from_secs(5), run)
			.await
			.expect("no instance is opened");
	}

	/// A DHT that cannot be joined, as on the libp2p backend, is logged, and the record's nodes
	/// are still the para's peers. With no instance this run reaches the end of the stream.
	#[tokio::test]
	async fn a_record_whose_dht_cannot_be_joined_still_gives_its_nodes() {
		let (config, kademlia) = kademlia();
		drop(config);
		let record = record(&[(1, "/ip4/8.8.8.8/tcp/1"), (2, "/ip4/8.8.4.4/tcp/2")]);
		let records = futures::stream::iter([Some(record)]);
		let registry = prometheus_endpoint::Registry::new();
		let metrics = Metrics::register(Some(&registry)).expect("fresh registry; qed");
		let peers = Peers::with_metrics(0, true, ours(), metrics.clone());
		peers.set_gauge(metrics.follow(0.into()));

		let run = discover(peers.clone(), records, kademlia, Local);
		tokio::time::timeout(Duration::from_secs(5), run).await.expect("the run ends");
		let found: Vec<PeerId> = peers.peers().into_iter().map(|(peer_id, _)| peer_id).collect();
		assert_eq!(found, vec![peer(1), peer(2)]);
		let exported = crate::common::discovery_metrics::scrape(&registry);
		assert!(exported.contains("discovery_dht_joins_total{result=\"failed\"} 1\n"));
		assert!(exported.contains("discovery_peers{origin=\"relay_bootnode\",para_id=\"0\"} 2\n"));
	}

	#[test]
	fn discovered_peers_stop_at_the_cap_and_new_ones_are_ignored() {
		let mut record = full(false);
		let first = ids(&record);
		assert_eq!(first.len(), MAX_DISCOVERED_PEERS);

		assert!(!record.found(peer(NEW), [at(1)]));
		assert_eq!(ids(&record), first, "no peer was pushed out");
		// A known peer still gets new addresses.
		assert!(!record.found(peer(10), [at(2)]));
		assert_eq!(record.peers()[0].1, vec![at(1), at(2)]);
	}

	#[test]
	fn bootnodes_are_kept_apart_from_the_discovered_peers_and_come_first() {
		let mut record = address_record(false);
		let nodes = (1..=MAX_BOOTNODES as u32).map(|seed| node(seed, "/ip4/8.8.8.8/tcp/1"));
		record.set_bootnodes(nodes.collect(), Instant::now());
		for seed in 100..100 + MAX_DISCOVERED_PEERS as u32 {
			assert!(record.found(peer(seed), [at(1)]));
		}
		assert!(!record.found(peer(NEW), [at(1)]));

		let peers = ids(&record);
		assert_eq!(peers.len(), MAX_BOOTNODES + MAX_DISCOVERED_PEERS);
		let bootnodes = (1..=MAX_BOOTNODES as u32).map(peer).collect::<Vec<_>>();
		assert_eq!(peers[..MAX_BOOTNODES], bootnodes, "bootnodes come first");
		// A bootnode found on the DHT takes no slot.
		assert!(!record.found(peer(1), [at(1)]));
		assert_eq!(ids(&record), peers);
	}

	#[test]
	fn the_bootnodes_and_each_ones_addresses_are_capped_apart() {
		let mut record = address_record(false);
		let addresses = (1..=MAX_ADDRESSES_PER_PEER as u16 + 2).map(at).collect::<Vec<_>>();
		let nodes = (1..=MAX_BOOTNODES as u32 + 2).map(|seed| (peer(seed), addresses.clone()));
		record.set_bootnodes(nodes.collect(), Instant::now());

		assert_eq!(record.bootnodes.len(), MAX_BOOTNODES);
		assert!(record.peers().iter().all(|(_, addresses)| {
			*addresses == (3..=MAX_ADDRESSES_PER_PEER as u16 + 2).map(at).collect::<Vec<_>>()
		}));
	}

	#[test]
	fn a_bootnode_keeps_the_addresses_it_was_discovered_at_and_gets_new_ones() {
		let mut record = address_record(false);
		assert!(record.found(peer(1), [at(1)]));
		let listed = address(1, "/ip4/8.8.4.4/tcp/1");
		record.set_bootnodes(vec![(peer(1), vec![listed.clone()])], Instant::now());
		assert_eq!(record.peers(), vec![(peer(1), vec![listed.clone(), at(1)])]);
		assert!(record.discovered.is_empty(), "it left its slot");

		assert!(!record.found(peer(1), [at(2)]));
		assert_eq!(record.peers(), vec![(peer(1), vec![listed, at(1), at(2)])]);
	}

	#[test]
	fn a_peer_that_fails_too_often_in_a_row_frees_its_slot() {
		let mut record = full(false);
		report(&mut record, peer(10), Outcome::Served, 1);
		report(&mut record, peer(11), Outcome::Failed, FAILURES_TO_REMOVE);
		report(&mut record, peer(12), Outcome::Refused, FAILURES_TO_REMOVE);
		let peers = ids(&record);
		assert_eq!(peers.len(), MAX_DISCOVERED_PEERS - 2);
		assert!(peers.contains(&peer(10)));
		assert!(!peers.contains(&peer(11)) && !peers.contains(&peer(12)));

		assert!(record.found(peer(NEW), [at(1)]));
		// A removed peer comes back when found again.
		assert!(record.found(peer(11), [at(1)]));
		assert!(!record.found(peer(12), [at(1)]), "the record is full again");
	}

	#[test]
	fn a_peer_is_removed_on_its_last_failure_in_a_row_and_a_success_starts_over() {
		let mut record = address_record(false);
		assert!(record.found(peer(10), [at(1)]));
		report(&mut record, peer(10), Outcome::Failed, FAILURES_TO_REMOVE - 1);
		assert_eq!(ids(&record), vec![peer(10)], "one failure short");

		report(&mut record, peer(10), Outcome::Served, 1);
		report(&mut record, peer(10), Outcome::Failed, FAILURES_TO_REMOVE - 1);
		assert_eq!(ids(&record), vec![peer(10)], "the success started the count over");

		report(&mut record, peer(10), Outcome::Failed, 1);
		assert_eq!(ids(&record), vec![]);
	}

	/// A peer that declines what no peer serves is no worse than the others, until it has not
	/// served for long, over many requests.
	#[test]
	fn a_peer_that_does_not_serve_for_long_over_many_requests_is_removed() {
		let mut record = address_record(false);
		assert!(record.found(peer(10), [at(1)]));
		assert!(record.found(peer(11), [at(1)]));
		let start = Instant::now();
		for _ in 0..2 * UNSERVED_ASKS {
			record.report(peer(10), Outcome::Declined, start);
			record.report(peer(11), Outcome::Declined, start);
		}
		assert_eq!(ids(&record), vec![peer(10), peer(11)], "not for long");

		// Served once, a peer starts over.
		let later = start + UNSERVED_FOR;
		record.report(peer(11), Outcome::Served, later);
		record.report(peer(10), Outcome::Declined, later);
		record.report(peer(11), Outcome::Declined, later);
		assert_eq!(ids(&record), vec![peer(11)]);

		for _ in 0..UNSERVED_ASKS - 2 {
			record.report(peer(11), Outcome::Declined, later + UNSERVED_FOR);
		}
		assert_eq!(ids(&record), vec![peer(11)], "not over enough requests");
		record.report(peer(11), Outcome::Declined, later + UNSERVED_FOR);
		assert_eq!(ids(&record), vec![]);

		// It is not banned.
		assert!(record.found(peer(10), [at(1)]));
	}

	#[test]
	fn a_peer_that_returns_bad_data_is_banned_and_not_added_again() {
		let mut record = full(false);
		report(&mut record, peer(10), Outcome::Bad, 1);
		assert!(!ids(&record).contains(&peer(10)));

		assert!(!record.found(peer(10), [at(1)]), "a banned peer is not added again");
		assert!(record.found(peer(NEW), [at(1)]), "its slot is free");
		report(&mut record, peer(NEW), Outcome::Failed, FAILURES_TO_REMOVE);
		assert!(!record.found(peer(10), [at(1)]), "even into a free slot");

		// A peer that has already left the record is banned too.
		report(&mut record, peer(11), Outcome::Failed, FAILURES_TO_REMOVE);
		assert!(!ids(&record).contains(&peer(11)));
		report(&mut record, peer(11), Outcome::Bad, 1);
		assert!(!record.found(peer(11), [at(1)]), "a former peer that returned bad data");
	}

	#[test]
	fn only_usable_addresses_are_kept_and_unless_private_ips_are_allowed_global_ones() {
		let private = parse("/ip4/10.0.0.1/tcp/1");
		let loopback = parse("/ip6/::1/tcp/1");
		let dns = parse("/dns/b.example.org/tcp/1");

		let mut record = address_record(false);
		assert!(!record.found(peer(10), [private.clone(), loopback.clone()]));
		assert!(record.found(peer(11), [private.clone(), at(1), dns.clone(), at(1)]));
		assert_eq!(
			record.peers(),
			vec![(peer(11), vec![dns.clone(), at(1)])],
			"a repeat moves last"
		);

		let mut record = address_record(true);
		assert!(record.found(peer(10), [private.clone(), loopback.clone(), private.clone()]));
		assert_eq!(record.peers(), vec![(peer(10), vec![loopback, private])]);
		// A DHT responder must not get this node to dial another peer.
		assert!(!record.found(peer(11), [address(12, "/ip4/8.8.8.8/tcp/3")]));
	}

	/// A responder that fills a peer's addresses with bogus ones is displaced by later reports.
	#[test]
	fn new_addresses_of_a_known_peer_push_out_its_oldest() {
		let mut record = address_record(false);
		assert!(record.found(peer(10), (1..=MAX_ADDRESSES_PER_PEER as u16).map(at)));
		// An address reported again counts as new.
		assert!(!record.found(peer(10), [at(100), at(2)]));

		let mut expected = (3..=MAX_ADDRESSES_PER_PEER as u16).map(at).collect::<Vec<_>>();
		expected.extend([at(100), at(2)]);
		assert_eq!(record.peers()[0].1, expected);
	}

	#[test]
	fn a_bootnode_that_returns_bad_data_is_banned_and_not_listed_again() {
		let mut record = address_record(false);
		let nodes = vec![node(1, "/ip4/8.8.8.8/tcp/1"), node(2, "/ip4/8.8.8.8/tcp/2")];
		record.set_bootnodes(nodes.clone(), Instant::now());
		report(&mut record, peer(1), Outcome::Bad, 1);
		assert_eq!(ids(&record), vec![peer(2)]);

		record.set_bootnodes(nodes, Instant::now());
		assert_eq!(ids(&record), vec![peer(2)], "a banned peer is no bootnode");
		assert!(!record.found(peer(1), [at(1)]), "nor found on the DHT");

		// So is one the latest clear forgot.
		record.clear();
		report(&mut record, peer(2), Outcome::Bad, 1);
		assert!(!record.found(peer(2), [at(1)]));
	}

	#[test]
	fn a_bootnode_that_fails_too_often_is_removed_until_listed_again() {
		let mut record = address_record(false);
		let nodes = vec![node(1, "/ip4/8.8.8.8/tcp/1"), node(2, "/ip4/8.8.8.8/tcp/2")];
		record.set_bootnodes(nodes.clone(), Instant::now());
		report(&mut record, peer(1), Outcome::Failed, FAILURES_TO_REMOVE - 1);
		report(&mut record, peer(1), Outcome::Served, 1);
		report(&mut record, peer(1), Outcome::Failed, FAILURES_TO_REMOVE - 1);
		assert_eq!(ids(&record), vec![peer(1), peer(2)], "the success started the count over");

		// A record that lists it again keeps its failures.
		record.set_bootnodes(nodes.clone(), Instant::now());
		report(&mut record, peer(1), Outcome::Failed, 1);
		assert_eq!(ids(&record), vec![peer(2)]);

		// It is not banned: a record lists it again, or the DHT finds it.
		record.set_bootnodes(nodes, Instant::now());
		assert_eq!(ids(&record), vec![peer(1), peer(2)]);
		report(&mut record, peer(1), Outcome::Failed, FAILURES_TO_REMOVE);
		assert!(record.found(peer(1), [at(1)]));
		assert_eq!(ids(&record), vec![peer(2), peer(1)]);
	}

	#[test]
	fn the_paras_to_follow_are_deduplicated_without_our_own() {
		assert_eq!(paras_to_follow(&[3, 1, 3, 2, 1], 2), vec![1, 3]);
		assert_eq!(paras_to_follow(&[2, 2], 2), Vec::<u32>::new());
	}

	#[test]
	fn the_paras_to_follow_stop_at_the_cap_lowest_ids_first() {
		let max = MAX_FOLLOWED_PARAS as u32;
		let from = (0..max + 3).rev().collect::<Vec<_>>();
		assert_eq!(paras_to_follow(&from, u32::MAX), (0..max).collect::<Vec<_>>());
		// Our own para takes no place.
		assert_eq!(paras_to_follow(&from, 0), (1..=max).collect::<Vec<_>>());
	}

	/// Joins every DHT at once, with a handle whose instance never runs.
	#[derive(Default)]
	struct Joined(Mutex<Vec<([u8; 32], Option<String>)>>);

	impl Join for &Joined {
		fn join(
			&self,
			genesis: &[u8],
			fork_id: Option<&str>,
			_allow_private_ip: bool,
		) -> impl Future<Output = Option<Litep2pKademliaHandle>> + Send {
			let genesis = genesis.try_into().expect("a genesis hash has 32 bytes; qed");
			self.0
				.lock()
				.expect("no test panics while holding it; qed")
				.push((genesis, fork_id.map(Into::into)));
			// The configuration is dropped, so shutting the handle down returns at once.
			let (_config, handle) =
				litep2p::protocol::libp2p::kademlia::ConfigBuilder::new().build();
			futures::future::ready(Some(handle))
		}
	}

	fn joins(joined: &Joined) -> Vec<([u8; 32], Option<String>)> {
		joined.0.lock().expect("no test panics while holding it; qed").clone()
	}

	/// The instances [`Joined`] opens end at once. The run drops each instead of polling it again,
	/// and joins the DHT again for the next record, the same one.
	#[tokio::test]
	async fn an_instance_that_ended_is_dropped_and_the_next_record_joins_again() {
		let joined = Joined::default();
		let published = record(&[(1, "/ip4/8.8.8.8/tcp/1")]);
		let again = published.clone();
		let records = Box::pin(futures::stream::iter([Some(published)]).chain(
			futures::stream::once(async move {
				tokio::time::sleep(Duration::from_millis(100)).await;
				Some(again)
			}),
		));

		let run = discover(shared_peers(), records, &joined, Local);
		tokio::time::timeout(Duration::from_secs(5), run).await.expect("the run ends");
		assert_eq!(joins(&joined), vec![([1; 32], None), ([1; 32], None)]);
	}

	#[tokio::test]
	async fn a_cleared_record_closes_the_dht_and_forgets_the_peers() {
		let joined = Joined::default();
		let peers = shared_peers();
		let mut dht = None;
		let published = record(&[(1, "/ip4/8.8.8.8/tcp/1")]);
		on_record(&mut dht, &&joined, &peers, 0, false, Some(published.clone())).await;
		peers.lock().found(peer(10), [at(1)]);
		peers.lock().found(peer(11), [at(2)]);
		peers.report(peer(11), Outcome::Bad);

		on_record(&mut dht, &&joined, &peers, 0, false, None).await;
		assert!(dht.is_none());
		assert_eq!(peers.peers(), vec![]);
		// A banned peer stays banned.
		assert!(!peers.lock().found(peer(11), [at(2)]));

		// Published again on the same DHT, the record opens a new instance.
		on_record(&mut dht, &&joined, &peers, 0, false, Some(published.clone())).await;
		assert_eq!(joins(&joined), vec![([1; 32], None), ([1; 32], None)]);
		assert!(dht.is_some_and(|dht| dht.serves(&published)));
		assert_eq!(peers.peers(), vec![node(1, "/ip4/8.8.8.8/tcp/1")]);
	}

	#[tokio::test]
	async fn discovered_peers_survive_a_change_of_dht() {
		let joined = Joined::default();
		let peers = shared_peers();
		let mut dht = None;
		let first = record(&[(1, "/ip4/8.8.8.8/tcp/1")]);
		assert!(on_record(&mut dht, &&joined, &peers, 0, false, Some(first.clone())).await);
		peers.lock().found(peer(10), [at(1)]);
		// The same DHT again opens no instance.
		assert!(!on_record(&mut dht, &&joined, &peers, 0, false, Some(first)).await);

		let fork_id = b"fork".to_vec();
		let second = BootnodeRecord { fork_id, ..record(&[(2, "/ip4/8.8.8.8/tcp/2")]) };
		assert!(on_record(&mut dht, &&joined, &peers, 0, false, Some(second.clone())).await);

		assert_eq!(joins(&joined), vec![([1; 32], None), ([1; 32], Some("fork".into()))]);
		assert!(dht.is_some_and(|dht| dht.serves(&second)));
		assert_eq!(peers.peers(), vec![node(2, "/ip4/8.8.8.8/tcp/2"), (peer(10), vec![at(1)])],);

		// Reports through the shared handle reach the record.
		for _ in 0..FAILURES_TO_REMOVE {
			peers.report(peer(10), Outcome::Failed);
		}
		assert_eq!(peers.peers().len(), 1);
	}

	#[test]
	fn our_own_peer_is_never_a_bootnode_or_discovered() {
		let mut record = address_record(false);
		let own = (ours(), vec![at(1).with(Protocol::P2p(ours().into()))]);
		record.set_bootnodes(vec![own, node(1, "/ip4/8.8.8.8/tcp/1")], Instant::now());
		assert!(!record.found(ours(), [at(2)]));
		assert_eq!(ids(&record), vec![peer(1)]);
	}

	#[test]
	fn our_own_addresses_are_not_kept_for_a_discovered_peer() {
		let mut record = address_record(false);
		record.set_own_addresses(
			Local.listen_addresses().into_iter().chain(Local.external_addresses()),
		);
		let reported = [at(1000), at(1001), address(10, "/ip4/8.8.8.8/tcp/1001")];
		assert!(!record.found(peer(10), reported.clone()), "no address is left");
		assert!(record.found(peer(10), reported.into_iter().chain([at(2)])));
		assert_eq!(record.peers(), vec![(peer(10), vec![at(2)])]);
	}

	#[test]
	fn a_discovery_round_adds_a_bounded_number_of_new_peers() {
		let mut record = address_record(false);
		let now = Instant::now();
		record.start_round();
		for seed in 0..MAX_NEW_PEERS_PER_ROUND as u32 {
			assert!(record.discovered(peer(10 + seed), [at(1)], now));
		}
		assert!(!record.discovered(peer(NEW), [at(1)], now), "the round added its share");
		// A known peer still gets new addresses.
		assert!(!record.discovered(peer(10), [at(2)], now));
		assert_eq!(record.peers()[0].1, vec![at(1), at(2)]);

		record.start_round();
		assert!(record.discovered(peer(NEW), [at(1)], now), "the next round adds more");
		assert_eq!(ids(&record).len(), MAX_NEW_PEERS_PER_ROUND + 1);
	}

	#[test]
	fn the_banned_peers_are_bounded() {
		let mut record = address_record(false);
		for seed in 0..=MAX_BANNED as u32 {
			report(&mut record, peer(seed), Outcome::Bad, 1);
		}
		assert!(record.found(peer(0), [at(1)]), "the least recently banned is forgotten");
		assert!(!record.found(peer(1), [at(1)]));
	}
}
