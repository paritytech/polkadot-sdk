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

//! The peers of other paras, found through the relay chain DHT (RFC-0008).
//!
//! No para publishes a bootnode record. This builds one per discovery round from the para's
//! providers on the relay chain DHT ([`SourceDiscovery`]), and hands each change of it to
//! [`para_peers::discover`], which joins the para's DHT.
//!
//! Nothing tells this node which genesis hash and fork id the para has, and every `/paranode`
//! answer is untrusted. A record names the genesis hash and fork id most answering nodes agree on,
//! and lists only those nodes. Lying providers can at worst lead this node to another DHT, or name
//! nodes that do not serve, which costs liveness: every message fetched from a peer is checked
//! against the para's root on the relay chain. The record's nodes get the rules of the peers
//! found on the para's DHT. A record that has not changed is handed over again once no peer is
//! left, so that the removed nodes are tried again.
//!
//! [`RelayPeers`] follows the paras this node exchanges messages with. A para it stops following
//! has its record cleared, which closes the instance and forgets the para's peers; the peers it
//! banned stay banned.

use crate::common::{
	discovery_metrics::Metrics,
	para_peers::{self, BootnodeRecord, ForkId, Peers, MAX_ADDRESSES_PER_PEER, MAX_BOOTNODES},
};
use cumulus_client_bootnodes::{DiscoveryRound, ParanodeAnswer, SourceDiscovery};
use cumulus_primitives_core::{relay_chain::Hash as RelayHash, ParaId};
use cumulus_relay_chain_interface::RelayChainInterface;
use futures::{channel::oneshot, FutureExt, Stream};
use sc_network::{
	config::ClientKademlia, multiaddr::Protocol, service::traits::NetworkService, Multiaddr, PeerId,
};
use sc_service::SpawnTaskHandle;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
	time::{Duration, Instant},
};

const LOG_TARGET: &str = "relay-peers";

/// How long one discovery round on the relay chain DHT waits for answers.
const ROUND_TIMEOUT: Duration = Duration::from_secs(30);

/// The time between two rounds while the para has peers: the relay DHT changes its key once an
/// epoch, and the para's DHT finds new peers on its own.
const ROUND_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// The time between two rounds while the para has no usable record yet, or no peer left.
const RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// The longest fork id accepted.
const MAX_FORK_ID_LEN: usize = 32;

/// Whether `fork_id` is at most [`MAX_FORK_ID_LEN`] long and holds only letters, digits, `-` and
/// `_`, as a DHT's protocol name needs.
fn is_valid_fork_id(fork_id: &[u8]) -> bool {
	fork_id.len() <= MAX_FORK_ID_LEN &&
		fork_id.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_')
}

/// The DHT a `/paranode` answer names, if the names are of a shape this node could join.
fn dht_of(answer: &ParanodeAnswer) -> Option<([u8; 32], ForkId)> {
	let genesis = answer.genesis_hash.as_slice().try_into().ok()?;
	let fork_id = answer.fork_id.clone().unwrap_or_default().into_bytes();
	if !is_valid_fork_id(&fork_id) {
		return None;
	}
	Some((genesis, fork_id))
}

/// `addr` of `peer_id` with `/p2p/<peer id>` at its end, if it names no other peer and
/// [`para_peers::is_usable`] accepts it.
fn node_address(addr: &Multiaddr, peer_id: &PeerId, allow_private_ip: bool) -> Option<Multiaddr> {
	if !para_peers::is_usable(addr, peer_id, allow_private_ip) {
		return None;
	}
	let mut addr = addr.clone();
	if !matches!(addr.iter().last(), Some(Protocol::P2p(_))) {
		addr.push(Protocol::P2p((*peer_id).into()));
	}
	Some(addr)
}

/// The record a discovery round's `answers` make: the DHT most answering nodes name, and up to
/// [`MAX_BOOTNODES`] of those nodes with up to [`MAX_ADDRESSES_PER_PEER`] addresses each. Of DHTs
/// named equally often, `previous`'s is kept, or else the lowest. `None` without a usable answer.
pub(crate) fn record_from(
	answers: &[ParanodeAnswer],
	previous: Option<&BootnodeRecord>,
	allow_private_ip: bool,
) -> Option<BootnodeRecord> {
	let mut by_dht = BTreeMap::<([u8; 32], ForkId), Vec<(PeerId, Vec<Multiaddr>)>>::new();
	for answer in answers {
		let Some(dht) = dht_of(answer) else {
			tracing::debug!(target: LOG_TARGET, peer_id = %answer.peer_id, "Skipping a node: unusable genesis hash or fork id.");
			continue;
		};
		let addresses = answer
			.addresses
			.iter()
			.filter_map(|addr| node_address(addr, &answer.peer_id, allow_private_ip))
			.collect::<Vec<_>>();
		if addresses.is_empty() {
			continue;
		}
		let nodes = by_dht.entry(dht).or_default();
		match nodes.iter_mut().find(|(peer_id, _)| *peer_id == answer.peer_id) {
			// A node named again keeps its addresses and gets the new ones.
			Some((_, known)) => {
				for addr in addresses {
					if !known.contains(&addr) {
						known.push(addr);
					}
				}
			},
			None => nodes.push((answer.peer_id, addresses)),
		}
	}
	let most = by_dht.values().map(Vec::len).max()?;
	let previous = previous.map(|record| (record.genesis, record.fork_id.clone()));
	let tied = by_dht.iter().filter(|(_, nodes)| nodes.len() == most).map(|(dht, _)| dht);
	let chosen = tied
		.clone()
		.find(|dht| Some(*dht) == previous.as_ref())
		.or_else(|| tied.min())?
		.clone();
	if by_dht.len() > 1 {
		tracing::debug!(target: LOG_TARGET, most, "Nodes disagree on the para's DHT; following the one most of them name.");
	}
	let mut nodes = by_dht.remove(&chosen)?;
	nodes.truncate(MAX_BOOTNODES);
	for (_, addresses) in &mut nodes {
		addresses.truncate(MAX_ADDRESSES_PER_PEER);
	}
	Some(BootnodeRecord { genesis: chosen.0, fork_id: chosen.1, nodes })
}

/// What [`records`] waits on between rounds.
struct Rounds {
	discovery: SourceDiscovery,
	metrics: Metrics,
	peers: Peers,
	local_para_peer: PeerId,
	allow_private_ip: bool,
	previous: Option<BootnodeRecord>,
	stop: futures::future::Fuse<oneshot::Receiver<()>>,
	first: bool,
	stopped: bool,
}

/// The records [`para_peers::discover`] follows for one para: each change of the record its rounds
/// build, and once `stop` fires or is dropped `None`, a cleared record, after which the stream
/// ends.
fn records(rounds: Rounds) -> impl Stream<Item = Option<BootnodeRecord>> + Unpin {
	Box::pin(futures::stream::unfold(rounds, |mut rounds| async move {
		if rounds.stopped {
			return None;
		}
		loop {
			if !rounds.first {
				let wait = if rounds.previous.is_none() || rounds.peers.peers().is_empty() {
					RETRY_INTERVAL
				} else {
					ROUND_INTERVAL
				};
				futures::select! {
					_ = futures_timer::Delay::new(wait).fuse() => {},
					_ = &mut rounds.stop => {
						rounds.stopped = true;
						return Some((None, rounds));
					},
				}
			}
			rounds.first = false;
			let para_id = u32::from(rounds.discovery.para_id());
			let started = Instant::now();
			let round =
				rounds.discovery.round_with_stats(ROUND_TIMEOUT, rounds.local_para_peer).fuse();
			let result = futures::select! {
				answers = Box::pin(round) => answers,
				_ = &mut rounds.stop => {
					rounds.stopped = true;
					return Some((None, rounds));
				},
			};
			let round = match result {
				Ok(round) => round,
				Err(error) => {
					rounds.metrics.relay_round("error", started.elapsed());
					tracing::warn!(target: LOG_TARGET, para_id, %error, "A discovery round failed.");
					continue;
				},
			};
			let Some(record) = measured_record(
				para_id,
				round,
				rounds.previous.as_ref(),
				rounds.allow_private_ip,
				&rounds.metrics,
				started,
			) else {
				continue;
			};
			// The same record again only once every peer is gone, e.g. removed after failures.
			if rounds.previous.as_ref() == Some(&record) && !rounds.peers.peers().is_empty() {
				continue;
			}
			tracing::info!(target: LOG_TARGET, para_id, nodes = record.nodes.len(), "Found nodes of the para on the relay chain DHT.");
			rounds.previous = Some(record.clone());
			return Some((Some(record), rounds));
		}
	}))
}

/// Account for a completed round, including any usable answers received before its deadline.
fn measured_record(
	para: u32,
	round: DiscoveryRound,
	previous: Option<&BootnodeRecord>,
	allow_private_ip: bool,
	metrics: &Metrics,
	started: Instant,
) -> Option<BootnodeRecord> {
	metrics.relay_providers(round.providers_asked);
	if round.timed_out {
		metrics.relay_timeout();
	}
	let answers = round.answers;
	let Some(record) = record_from(&answers, previous, allow_private_ip) else {
		metrics.relay_nodes(answers.len(), 0);
		metrics.relay_round("no_record", started.elapsed());
		tracing::debug!(target: LOG_TARGET, "No usable node of {para:?} on the relay chain DHT yet");
		return None;
	};
	let chosen = (record.genesis, record.fork_id.clone());
	let mut conflicting = 0;
	let mut invalid = 0;
	for answer in &answers {
		match dht_of(answer) {
			Some(dht) if dht != chosen => conflicting += 1,
			None => invalid += 1,
			_ => {},
		}
	}
	metrics.relay_nodes(answers.len(), conflicting);
	let dissenting = conflicting + invalid;
	if dissenting > 0 {
		tracing::debug!(target: LOG_TARGET, para_id = para, dissenting, answers = answers.len(), "Left out the nodes that name another DHT or none.");
	}
	let result = if previous == Some(&record) { "unchanged" } else { "changed" };
	metrics.relay_round(result, started.elapsed());
	Some(record)
}

/// A para followed by [`RelayPeers`].
struct Followed {
	/// Its peers, kept after it is no longer followed so that the peers it banned stay banned.
	peers: Peers,
	/// Dropped to stop following it.
	stop: Option<oneshot::Sender<()>>,
}

/// The paras this node follows on the relay chain DHT, and their peers.
#[derive(Clone)]
pub(crate) struct RelayPeers {
	own: ParaId,
	relay_chain_interface: Arc<dyn RelayChainInterface>,
	relay_chain_network: Arc<dyn NetworkService>,
	relay_chain_genesis: RelayHash,
	relay_chain_fork_id: Option<String>,
	parachain_network: Arc<dyn NetworkService>,
	kademlia: ClientKademlia,
	allow_private_ip: bool,
	spawner: SpawnTaskHandle,
	metrics: Metrics,
	followed: Arc<parking_lot::Mutex<BTreeMap<ParaId, Followed>>>,
}

/// What [`RelayPeers::new`] needs.
pub(crate) struct RelayPeersParams {
	pub own: ParaId,
	pub relay_chain_interface: Arc<dyn RelayChainInterface>,
	pub relay_chain_network: Arc<dyn NetworkService>,
	pub relay_chain_genesis: RelayHash,
	pub relay_chain_fork_id: Option<String>,
	pub parachain_network: Arc<dyn NetworkService>,
	pub kademlia: ClientKademlia,
	pub allow_private_ip: bool,
	pub spawner: SpawnTaskHandle,
	pub metrics: Metrics,
}

impl RelayPeers {
	pub(crate) fn new(params: RelayPeersParams) -> Self {
		Self {
			own: params.own,
			relay_chain_interface: params.relay_chain_interface,
			relay_chain_network: params.relay_chain_network,
			relay_chain_genesis: params.relay_chain_genesis,
			relay_chain_fork_id: params.relay_chain_fork_id,
			parachain_network: params.parachain_network,
			kademlia: params.kademlia,
			allow_private_ip: params.allow_private_ip,
			spawner: params.spawner,
			metrics: params.metrics,
			followed: Default::default(),
		}
	}

	/// The peers of `para`, if it was ever followed.
	pub(crate) fn peers(&self, para: ParaId) -> Option<Peers> {
		self.followed.lock().get(&para).map(|followed| followed.peers.clone())
	}

	/// Follow exactly `paras`, as far as [`para_peers::paras_to_follow`] allows: start the ones not
	/// followed yet, and stop the others.
	pub(crate) fn follow(&self, paras: &BTreeSet<ParaId>) {
		let wanted = para_peers::paras_to_follow(
			&paras.iter().copied().map(u32::from).collect::<Vec<_>>(),
			self.own.into(),
		)
		.into_iter()
		.map(ParaId::from)
		.collect::<BTreeSet<_>>();
		let mut followed = self.followed.lock();
		let skipped = paras.len() - usize::from(paras.contains(&self.own)) - wanted.len();
		self.metrics.paras(wanted.len(), skipped);
		for (para, entry) in followed.iter_mut() {
			if !wanted.contains(para) && entry.stop.take().is_some() {
				entry.peers.set_gauge(None);
				self.metrics.unfollow(*para);
				tracing::info!(target: LOG_TARGET, para_id = u32::from(*para), "No longer following the para.");
			}
		}
		for para in wanted {
			let local = self.parachain_network.local_peer_id();
			let entry = followed.entry(para).or_insert_with(|| Followed {
				peers: Peers::with_metrics(
					para.into(),
					self.allow_private_ip,
					local,
					self.metrics.clone(),
				),
				stop: None,
			});
			if entry.stop.is_some() {
				continue;
			}
			// The gauge belongs to the shared peer record. Only the follow set creates or
			// removes its series, even if the previous worker is still shutting down.
			entry.peers.set_gauge(self.metrics.follow(para));
			let (stop, stopped) = oneshot::channel();
			entry.stop = Some(stop);
			tracing::info!(target: LOG_TARGET, para_id = u32::from(para), "Following the para on the relay chain DHT.");
			self.spawner.spawn(
				"spec-msg-relay-peers",
				Some("spec-msg"),
				self.clone().run(para, entry.peers.clone(), stopped),
			);
		}
	}

	async fn run(self, para: ParaId, peers: Peers, stop: oneshot::Receiver<()>) {
		let discovery = SourceDiscovery::new(
			para,
			self.relay_chain_interface.clone(),
			self.relay_chain_network.clone(),
			self.relay_chain_genesis,
			self.relay_chain_fork_id.as_deref(),
		);
		let records = records(Rounds {
			discovery,
			metrics: self.metrics.clone(),
			peers: peers.clone(),
			local_para_peer: self.parachain_network.local_peer_id(),
			allow_private_ip: self.allow_private_ip,
			previous: None,
			stop: stop.fuse(),
			first: true,
			stopped: false,
		});
		para_peers::discover(peers, records, self.kademlia.clone(), self.parachain_network.clone())
			.await;
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::common::discovery_metrics::scrape;
	use prometheus_endpoint::Registry;

	fn answer(
		peer_id: PeerId,
		addrs: &[&str],
		genesis: u8,
		fork_id: Option<&str>,
	) -> ParanodeAnswer {
		ParanodeAnswer {
			provider: PeerId::random(),
			peer_id,
			addresses: addrs
				.iter()
				.map(|addr| addr.parse().expect("a test address; qed"))
				.collect(),
			genesis_hash: vec![genesis; 32],
			fork_id: fork_id.map(Into::into),
		}
	}

	fn ed25519_peer() -> PeerId {
		use sp_core::Pair as _;
		let key = sp_core::ed25519::Pair::generate().0;
		PeerId::from_ed25519(&key.public().0).expect("an ed25519 key; qed")
	}

	fn peers_of(record: &BootnodeRecord) -> Vec<PeerId> {
		record.nodes.iter().map(|(peer_id, _)| *peer_id).collect()
	}

	#[test]
	fn a_fork_id_is_short_and_only_letters_digits_dashes_and_underscores() {
		assert!(is_valid_fork_id(b""));
		assert!(is_valid_fork_id(b"fork-1_a"));
		assert!(is_valid_fork_id(&[b'a'; MAX_FORK_ID_LEN]));
		assert!(!is_valid_fork_id(&[b'a'; MAX_FORK_ID_LEN + 1]));
		for invalid in [&b"a/b"[..], &[0xff], b"a.b"] {
			assert!(!is_valid_fork_id(invalid), "{invalid:?}");
		}
	}

	#[test]
	fn the_dht_most_nodes_name_wins_and_dissenters_are_left_out() {
		let (a, b, liar) = (ed25519_peer(), ed25519_peer(), ed25519_peer());
		let answers = [
			answer(a, &["/ip4/8.8.8.8/tcp/1"], 1, None),
			answer(liar, &["/ip4/8.8.4.4/tcp/1"], 2, None),
			answer(b, &["/ip4/1.1.1.1/tcp/1"], 1, None),
		];
		let record = record_from(&answers, None, false).expect("two nodes agree; qed");
		assert_eq!(record.genesis, [1; 32]);
		assert!(record.fork_id.is_empty());
		let peers = peers_of(&record);
		assert!(peers.contains(&a) && peers.contains(&b) && !peers.contains(&liar));
	}

	#[test]
	fn a_tie_keeps_the_previous_dht_or_else_the_lowest() {
		let (a, b) = (ed25519_peer(), ed25519_peer());
		let answers = [
			answer(a, &["/ip4/8.8.8.8/tcp/1"], 2, None),
			answer(b, &["/ip4/1.1.1.1/tcp/1"], 1, None),
		];
		assert_eq!(record_from(&answers, None, false).unwrap().genesis, [1; 32]);
		let previous = record_from(&answers[..1], None, false).unwrap();
		assert_eq!(record_from(&answers, Some(&previous), false).unwrap().genesis, [2; 32]);
	}

	#[test]
	fn an_answer_with_an_unusable_dht_is_left_out() {
		let peer = ed25519_peer();
		let bad_fork = answer(peer, &["/ip4/8.8.8.8/tcp/1"], 1, Some("a/b"));
		let short_genesis = ParanodeAnswer { genesis_hash: vec![1; 31], ..bad_fork.clone() };
		assert_eq!(record_from(&[bad_fork, short_genesis], None, false), None);
		let fork = answer(peer, &["/ip4/8.8.8.8/tcp/1"], 1, Some("fork-1"));
		assert_eq!(record_from(&[fork], None, false).unwrap().fork_id.to_vec(), b"fork-1".to_vec());
	}

	#[test]
	fn addresses_get_the_nodes_peer_id_and_other_peers_or_private_ips_are_dropped() {
		let (node, other) = (ed25519_peer(), ed25519_peer());
		let foreign = format!("/ip4/8.8.4.4/tcp/2/p2p/{other}");
		let answers = [answer(
			node,
			&["/ip4/8.8.8.8/tcp/1", "/ip4/127.0.0.1/tcp/1", foreign.as_str()],
			1,
			None,
		)];
		let record = record_from(&answers, None, false).unwrap();
		let expected = format!("/ip4/8.8.8.8/tcp/1/p2p/{node}").parse::<Multiaddr>().unwrap();
		assert_eq!(record.nodes, vec![(node, vec![expected])]);

		let with_private = record_from(&answers, None, true).unwrap();
		assert_eq!(with_private.nodes[0].1.len(), 2);
	}

	#[test]
	fn a_node_without_a_usable_address_does_not_count() {
		let (a, b, c) = (ed25519_peer(), ed25519_peer(), ed25519_peer());
		let answers = [
			answer(a, &["/ip4/127.0.0.1/tcp/1"], 2, None),
			answer(b, &["/ip4/127.0.0.1/tcp/1"], 2, None),
			answer(c, &["/ip4/8.8.8.8/tcp/1"], 1, None),
		];
		assert_eq!(record_from(&answers, None, false).unwrap().genesis, [1; 32]);
	}

	#[test]
	fn the_nodes_and_each_ones_addresses_are_capped_apart() {
		let addresses = (1..=MAX_ADDRESSES_PER_PEER + 2)
			.map(|port| format!("/ip4/8.8.8.8/tcp/{port}"))
			.collect::<Vec<_>>();
		let addresses = addresses.iter().map(String::as_str).collect::<Vec<_>>();
		let nodes = (0..MAX_BOOTNODES + 2).map(|_| ed25519_peer()).collect::<Vec<_>>();
		let answers =
			nodes.iter().map(|node| answer(*node, &addresses, 1, None)).collect::<Vec<_>>();
		let record = record_from(&answers, None, false).unwrap();
		assert_eq!(peers_of(&record), nodes[..MAX_BOOTNODES].to_vec());
		assert!(record.nodes.iter().all(|(_, addrs)| addrs.len() == MAX_ADDRESSES_PER_PEER));
	}

	#[test]
	fn a_node_named_again_on_the_same_dht_has_one_vote_and_both_addresses() {
		let (a, b) = (ed25519_peer(), ed25519_peer());
		let answers = [
			answer(a, &["/ip4/6.6.6.6/tcp/1"], 1, None),
			answer(a, &["/ip4/8.8.8.8/tcp/1"], 1, Some("")),
			answer(b, &["/ip4/1.1.1.1/tcp/1"], 2, None),
			answer(ed25519_peer(), &["/ip4/1.1.1.1/tcp/2"], 2, None),
		];
		let record = record_from(&answers, None, false).unwrap();
		assert_eq!(record.genesis, [2; 32], "a counts once");
		let record = record_from(&answers[..3], None, false).unwrap();
		assert_eq!(record.genesis, [1; 32], "the tie keeps the lowest");
		let expected = ["/ip4/6.6.6.6/tcp/1", "/ip4/8.8.8.8/tcp/1"]
			.map(|addr| format!("{addr}/p2p/{a}").parse::<Multiaddr>().unwrap());
		assert_eq!(record.nodes, vec![(a, expected.to_vec())]);
	}

	#[test]
	fn no_usable_answer_makes_no_record() {
		assert_eq!(record_from(&[], None, false), None);
	}

	#[test]
	fn deadlines_keep_partial_results_and_count_separately_from_record_changes() {
		let registry = Registry::new();
		let metrics = Metrics::register(Some(&registry)).expect("fresh registry; qed");
		let para = 101;
		let invalid = answer(ed25519_peer(), &["/ip4/8.8.8.8/tcp/1"], 1, Some("*"));
		let answers = vec![
			answer(ed25519_peer(), &["/ip4/8.8.8.8/tcp/1"], 1, None),
			answer(ed25519_peer(), &["/ip4/1.1.1.1/tcp/1"], 1, None),
			answer(ed25519_peer(), &["/ip4/8.8.4.4/tcp/1"], 2, None),
			invalid.clone(),
		];
		let partial =
			DiscoveryRound { answers: answers.clone(), providers_asked: 6, timed_out: true };
		let record = measured_record(para, partial, None, false, &metrics, Instant::now())
			.expect("the partial round has a usable majority; qed");

		let same = DiscoveryRound { answers, providers_asked: 4, timed_out: false };
		assert!(
			measured_record(para, same, Some(&record), false, &metrics, Instant::now()).is_some()
		);
		let unusable =
			DiscoveryRound { answers: vec![invalid], providers_asked: 1, timed_out: false };
		assert!(measured_record(para, unusable, Some(&record), false, &metrics, Instant::now())
			.is_none());

		let exported = scrape(&registry);
		for result in ["changed", "unchanged", "no_record"] {
			assert!(exported.contains(&format!("relay_rounds_total{{result=\"{result}\"}} 1\n")));
		}
		assert!(exported.contains("relay_round_timeouts_total 1\n"));
		assert!(exported.contains("relay_providers_queried_total 11\n"));
		assert!(exported.contains("relay_nodes_answered_total 9\n"));
		assert!(exported.contains("relay_nodes_conflicting_total 2\n"));
		assert!(exported.contains("relay_round_duration_seconds_count 3\n"));
	}
}
