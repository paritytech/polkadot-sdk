// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Polkadot.

// Polkadot is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Polkadot is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Polkadot.  If not, see <http://www.gnu.org/licenses/>.

//! RTT to validator peers: the latency of our link to the validators of the current session.
//!
//! The inputs are the snapshots of the latest ping round-trip time of every connected peer and
//! the peers the connected authorities are connected as. At every tick each validator peer gets
//! the median of its samples since the previous tick, and the check passes when the median of
//! those values is within the limit. The 95th percentile is logged and not judged: a few distant
//! validators raise it while our link is fine. It is not judged when we are not a validator of
//! the session, or when too few of the connected validator peers have samples.
//!
//! A failed ping is not observed: the network backend reports the successful ones only, so a
//! peer that stopped answering keeps its last round-trip time until it is disconnected. Such a
//! peer is told apart by the age of its latest ping, and is sampled as unresponsive instead: it
//! counts as slower than any round-trip time for as long as it stays silent.

use crate::LOG_TARGET;
use polkadot_primitives::AuthorityDiscoveryId;
use sc_network_types::PeerId;
use sp_arithmetic::Percent;
use std::{
	collections::{HashMap, HashSet, VecDeque},
	time::{Duration, Instant},
};

/// How often the ping round-trip times of the connected peers are polled from the network
/// backend.
///
/// The ping protocol (initialised in discovery.rs) uses the default interval, which is 5 seconds
/// (PING_INTERVAL from litep2p).
///
/// The value is picked for the number of samples a peer gets between two `TICK_INTERVAL`s, since
/// the check takes the median of them:
/// - Production `RTT_POLL_INTERVAL` - 10 samples  (a poll every 60 s, a tick every 10 minutes),
/// - With `short-health-tick` `RTT_POLL_INTERVAL` - 6 samples (a poll every 10 s, a tick every 60
///   s).
///
/// A poll returns the latest ping only, so a spike between two polls could be missed.
#[cfg(not(feature = "short-health-tick"))]
pub const RTT_POLL_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(feature = "short-health-tick")]
pub const RTT_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// The most samples kept per peer between two ticks: twice the number of polls that fit in a
/// tick. Normally not reached; it bounds the memory if the snapshots ever arrive faster than
/// expected. At the limit the oldest sample makes room for the new one.
const MAX_SAMPLES_PER_PEER: usize =
	2 * (crate::TICK_INTERVAL.as_secs() / RTT_POLL_INTERVAL.as_secs()) as usize;

/// The age above which the latest ping of a peer means the peer stopped answering. A live peer
/// is measured more often than that: the ping interval plus the ping timeout of litep2p is 25 s.
const MAX_PING_AGE: Duration = Duration::from_secs(60);

/// The share of the connected validator peers that must have samples for the check to be judged.
/// Below it, right after the start for example, a few peers would decide the outcome.
const MIN_SAMPLED_PEERS: Percent = Percent::from_percent(50);

/// The percentile the check is judged on.
const MEDIAN: Percent = Percent::from_percent(50);

/// The percentile logged next to the median.
const P95: Percent = Percent::from_percent(95);

/// The median round-trip time above which the check fails: half the shortest request timeout
/// (`CHUNK_REQUEST_TIMEOUT`, 1 s), which leaves the other half for the peer to answer.
const MAX_MEDIAN_RTT: Duration = Duration::from_millis(500);

/// What a poll says about a validator peer.
///
/// The samples are sorted and compared with the derived `Ord`, which orders the variants by
/// their position in the declaration and two values of the same variant by their fields:
///
/// `Rtt(20 ms) < Rtt(900 ms) < Unresponsive`
///
/// `Unresponsive` MUST stay the last variant. That is what makes an unresponsive peer slower than
/// any round-trip time. Declared first, it would sort as the fastest peer and nothing would fail
/// to compile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Sample {
	/// The round-trip time of the latest ping.
	Rtt(Duration),
	/// The latest ping is older than `MAX_PING_AGE`: the peer stopped answering.
	Unresponsive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
	/// The median round-trip time is within `MAX_MEDIAN_RTT`.
	NormalLatency,
	/// The median round-trip time is above `MAX_MEDIAN_RTT`, or the median peer is unresponsive.
	HighLatency,
}

/// Checks the latency of our link to the validators of the current session.
#[derive(Default)]
pub struct ValidatorRtt {
	/// The other validators of the current session. `None` when we are not one of them, or no
	/// session was seen yet.
	validators: Option<HashSet<AuthorityDiscoveryId>>,
	/// The most peers `samples` may hold: twice the validators of the session. A safeguard for a
	/// validator that changes its peer id within a session, the validator peers alone should
	/// never reach it.
	max_peers: usize,
	/// The peers the connected authorities are connected as, from the latest snapshot.
	connected: HashMap<AuthorityDiscoveryId, PeerId>,
	/// The samples polled since the last tick, of the validator peers only. At most
	/// `MAX_SAMPLES_PER_PEER` per peer, and at most `max_peers` peers. A new session drops the
	/// samples of the peers that are not its validators.
	samples: HashMap<PeerId, VecDeque<Sample>>,
	/// The result from the last check. `None` when it was not judged.
	outcome: Option<Outcome>,
}

impl ValidatorRtt {
	/// Note the other validators of the current session, reported with every snapshot of connected
	/// authorities. Call it after `on_connected_validators`, so that a change of the session
	/// prunes the samples by the peers of the same snapshot.
	pub fn on_session_validators(&mut self, validators: Option<HashSet<AuthorityDiscoveryId>>) {
		if self.validators == validators {
			return;
		}

		self.max_peers = 2 * validators.as_ref().map_or(0, |validators| validators.len());
		self.validators = validators;

		// The samples of the peers that are not validators of the new session are never judged:
		// drop them, so that they don't take the room of the new ones.
		let peers = self.validator_peers();
		self.samples.retain(|peer, _| peers.contains(peer));
	}

	/// Note the latest snapshot of connected authorities.
	pub fn on_connected_validators(&mut self, authorities: HashMap<AuthorityDiscoveryId, PeerId>) {
		self.connected = authorities;
	}

	/// Note a snapshot of the round-trip times of the connected peers and when they were
	/// measured. Only the samples of the validator peers are kept.
	pub fn on_peer_rtts(&mut self, rtts: HashMap<PeerId, (Duration, Instant)>) {
		for peer in self.validator_peers() {
			let Some((rtt, measured_at)) = rtts.get(&peer) else { continue };
			let sample = if measured_at.elapsed() > MAX_PING_AGE {
				Sample::Unresponsive
			} else {
				Sample::Rtt(*rtt)
			};
			if self.samples.len() >= self.max_peers && !self.samples.contains_key(&peer) {
				continue;
			}

			let samples = self.samples.entry(peer).or_default();
			if samples.len() >= MAX_SAMPLES_PER_PEER {
				samples.pop_front();
			}
			samples.push_back(sample);
		}
	}

	/// The peers the validators of the session are connected as. A peer holding several
	/// authority ids is there once. Empty when we are not a validator of the session.
	fn validator_peers(&self) -> HashSet<PeerId> {
		self.validators
			.iter()
			.flatten()
			.filter_map(|validator| self.connected.get(validator))
			.copied()
			.collect()
	}

	/// Determine the check outcome for the window.
	pub fn on_tick(&mut self) {
		let mut samples = std::mem::take(&mut self.samples);

		// One value per validator peer connected now: the samples may hold peers that are gone.
		let validator_peers = self.validator_peers();
		let connected = validator_peers.len();
		let mut rtts: Vec<Sample> = validator_peers
			.into_iter()
			.filter_map(|peer| {
				// Under normal circumstances `make_contiguous` is free. Moves will be involved only
				// when the size limit was hit and elements were dropped from the head. If that
				// happens, there already is a bigger problem.
				let samples = samples.get_mut(&peer)?.make_contiguous();
				samples.sort_unstable();
				percentile(samples, MEDIAN)
			})
			.collect();
		rtts.sort_unstable();

		if rtts.len() < MIN_SAMPLED_PEERS.mul_ceil(connected) {
			self.outcome = None;
			gum::debug!(
				target: LOG_TARGET,
				peers = rtts.len(),
				connected,
				"Too few validator peers with RTT samples: latency was not judged",
			);
			return;
		}

		let (Some(median), Some(p95)) = (percentile(&rtts, MEDIAN), percentile(&rtts, P95)) else {
			// Not a validator, or no validator peer was pinged: nothing to judge.
			self.outcome = None;
			gum::debug!(target: LOG_TARGET, "No RTT to validator peers: latency was not judged");
			return;
		};

		let outcome = if median > Sample::Rtt(MAX_MEDIAN_RTT) {
			Outcome::HighLatency
		} else {
			Outcome::NormalLatency
		};
		let peers = rtts.len();
		// The peers that were unresponsive for most of the window.
		let unresponsive = rtts.iter().filter(|rtt| **rtt == Sample::Unresponsive).count();
		gum::trace!(
			target: LOG_TARGET,
			?outcome,
			?median,
			?p95,
			peers,
			unresponsive,
			"Validator RTT judged",
		);

		if self.outcome.replace(outcome) == Some(outcome) {
			return;
		}

		// Log only on state change
		match outcome {
			Outcome::NormalLatency => gum::debug!(
				target: LOG_TARGET,
				?median,
				?p95,
				peers,
				unresponsive,
				"The RTT to the validators of the session is within the limit",
			),
			Outcome::HighLatency => gum::warn!(
				target: LOG_TARGET,
				?median,
				?p95,
				peers,
				unresponsive,
				"Median RTT to the validators of the session is above {} ms. Check the network \
				 link and the load of the host",
				MAX_MEDIAN_RTT.as_millis(),
			),
		}
	}
}

/// The `percent`-th percentile of the sorted values, by the nearest-rank method. `None` when
/// there are no values.
fn percentile<T: Copy>(sorted: &[T], percent: Percent) -> Option<T> {
	let rank = percent.mul_ceil(sorted.len());
	sorted.get(rank.checked_sub(1)?).copied()
}

#[cfg(test)]
mod tests {
	use super::*;
	use sp_application_crypto::ByteArray;

	fn authority(i: u8) -> AuthorityDiscoveryId {
		AuthorityDiscoveryId::from_slice(&[i; 32]).unwrap()
	}

	fn ms(millis: u64) -> Duration {
		Duration::from_millis(millis)
	}

	/// A check in a session of `peers.len()` validators, each connected as its own peer.
	fn check_with(peers: &[PeerId]) -> ValidatorRtt {
		let connected: HashMap<_, _> =
			peers.iter().enumerate().map(|(i, peer)| (authority(i as u8), *peer)).collect();
		let mut check = ValidatorRtt::default();
		check.on_session_validators(Some(connected.keys().cloned().collect()));
		check.on_connected_validators(connected);
		check
	}

	/// A snapshot of round-trip times measured just now.
	fn fresh<const N: usize>(
		rtts: [(PeerId, Duration); N],
	) -> HashMap<PeerId, (Duration, Instant)> {
		let now = Instant::now();
		rtts.into_iter().map(|(peer, rtt)| (peer, (rtt, now))).collect()
	}

	/// A snapshot of round-trip times measured `age` ago.
	fn aged<const N: usize>(
		rtts: [(PeerId, Duration); N],
		age: Duration,
	) -> HashMap<PeerId, (Duration, Instant)> {
		let measured_at = Instant::now().checked_sub(age).expect("the clock is past `age`");
		rtts.into_iter().map(|(peer, rtt)| (peer, (rtt, measured_at))).collect()
	}

	fn peers(count: usize) -> Vec<PeerId> {
		(0..count).map(|_| PeerId::random()).collect()
	}

	#[test]
	fn percentile_is_nearest_rank() {
		let values: Vec<_> = (1..=20).map(ms).collect();
		assert_eq!(percentile(&values, MEDIAN), Some(ms(10)));
		assert_eq!(percentile(&values, P95), Some(ms(19)));
		assert_eq!(percentile(&values, Percent::from_percent(100)), Some(ms(20)));
		assert_eq!(percentile(&values, Percent::from_percent(0)), None);
		assert_eq!(percentile(&[ms(7)], MEDIAN), Some(ms(7)));
		assert_eq!(percentile(&[ms(7)], P95), Some(ms(7)));
		assert_eq!(percentile::<Duration>(&[], MEDIAN), None);
	}

	#[test]
	fn judged_on_the_median_across_peers() {
		let peers = peers(3);
		let mut check = check_with(&peers);

		// One slow peer does not fail the check.
		check.on_peer_rtts(fresh([(peers[0], ms(20)), (peers[1], ms(30)), (peers[2], ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::NormalLatency));

		// Most peers slow does.
		check.on_peer_rtts(fresh([(peers[0], ms(20)), (peers[1], ms(600)), (peers[2], ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::HighLatency));
	}

	#[test]
	fn at_the_limit_passes() {
		let peers = peers(1);
		let mut check = check_with(&peers);
		check.on_peer_rtts(fresh([(peers[0], MAX_MEDIAN_RTT)]));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::NormalLatency));
	}

	#[test]
	fn not_judged_when_too_few_peers_have_samples() {
		let peers = peers(4);
		let mut check = check_with(&peers);

		// One of four connected validator peers: below `MIN_SAMPLED_PEERS`.
		check.on_peer_rtts(fresh([(peers[0], ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, None);

		// Two of four: judged.
		check.on_peer_rtts(fresh([(peers[0], ms(900)), (peers[1], ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::HighLatency));
	}

	#[test]
	fn unresponsive_is_slower_than_any_rtt() {
		// Guards the order of the `Sample` variants, which the derived `Ord` depends on.
		assert!(Sample::Rtt(Duration::MAX) < Sample::Unresponsive);
		assert!(Sample::Rtt(ms(20)) < Sample::Rtt(ms(900)));
	}

	#[test]
	fn a_peer_that_stopped_answering_counts_as_slow() {
		let peers = peers(3);
		let mut check = check_with(&peers);

		// A latest ping within `MAX_PING_AGE` is a sample as it is.
		check.on_peer_rtts(aged(
			[(peers[0], ms(20)), (peers[1], ms(30)), (peers[2], ms(40))],
			MAX_PING_AGE / 2,
		));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::NormalLatency));

		// One silent peer does not fail the check.
		check.on_peer_rtts(fresh([(peers[0], ms(20)), (peers[1], ms(30))]));
		check.on_peer_rtts(aged([(peers[2], ms(40))], 2 * MAX_PING_AGE));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::NormalLatency));

		// Most peers silent does, whatever their last round-trip time was.
		check.on_peer_rtts(fresh([(peers[0], ms(20))]));
		check.on_peer_rtts(aged([(peers[1], ms(30)), (peers[2], ms(40))], 2 * MAX_PING_AGE));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::HighLatency));
		assert!(check.samples.is_empty());
	}

	#[test]
	fn a_peer_counts_with_the_median_of_its_samples() {
		let peers = peers(1);
		let mut check = check_with(&peers);

		// A single spike among the samples of the window is ignored.
		for rtt in [ms(20), ms(2000), ms(30)] {
			check.on_peer_rtts(fresh([(peers[0], rtt)]));
		}
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::NormalLatency));
	}

	#[test]
	fn the_oldest_samples_are_dropped_at_the_cap() {
		let peers = peers(1);
		let mut check = check_with(&peers);

		// A full window of slow samples, then a full window of fast ones: the oldest are dropped.
		for rtt in [ms(900), ms(20)] {
			for _ in 0..MAX_SAMPLES_PER_PEER {
				check.on_peer_rtts(fresh([(peers[0], rtt)]));
			}
		}
		assert_eq!(check.samples[&peers[0]].len(), MAX_SAMPLES_PER_PEER);
		assert!(check.samples[&peers[0]].iter().all(|sample| *sample == Sample::Rtt(ms(20))));
	}

	#[test]
	fn only_the_samples_of_validator_peers_are_kept() {
		let peers = peers(1);
		let stranger = PeerId::random();
		let mut check = check_with(&peers);

		check.on_peer_rtts(fresh([(peers[0], ms(20)), (stranger, ms(30))]));
		assert!(check.samples.contains_key(&peers[0]));
		assert!(!check.samples.contains_key(&stranger));

		// Nothing is kept when we are not a validator of the session.
		check.on_tick();
		check.on_session_validators(None);
		check.on_peer_rtts(fresh([(peers[0], ms(20))]));
		assert!(check.samples.is_empty());
	}

	#[test]
	fn the_peers_are_capped_at_twice_the_validators() {
		let peers = peers(3);
		let mut check = ValidatorRtt::default();
		check.on_session_validators(Some(HashSet::from([authority(0)])));

		// The only validator of the session changes its peer id twice within one window: the
		// third peer is refused.
		for peer in &peers {
			check.on_connected_validators(HashMap::from([(authority(0), *peer)]));
			check.on_peer_rtts(fresh([(*peer, ms(20))]));
		}
		assert_eq!(check.samples.len(), 2);
		assert!(!check.samples.contains_key(&peers[2]));

		// A peer that is already there still gets its samples.
		check.on_connected_validators(HashMap::from([(authority(0), peers[0])]));
		check.on_peer_rtts(fresh([(peers[0], ms(20))]));
		assert_eq!(check.samples[&peers[0]].len(), 2);
	}

	#[test]
	fn a_new_session_drops_the_samples_of_the_other_peers() {
		let peers = peers(2);
		let mut check = check_with(&peers);
		check.on_peer_rtts(fresh([(peers[0], ms(20)), (peers[1], ms(30))]));

		// Only the first validator stays in the new session: its samples are kept.
		check.on_session_validators(Some(HashSet::from([authority(0)])));
		assert!(check.samples.contains_key(&peers[0]));
		assert!(!check.samples.contains_key(&peers[1]));

		// The room of the dropped peer goes to a validator of the new session.
		let newcomer = PeerId::random();
		check.on_connected_validators(HashMap::from([
			(authority(0), peers[0]),
			(authority(1), peers[1]),
			(authority(2), newcomer),
		]));
		check.on_session_validators(Some(HashSet::from([authority(0), authority(2)])));
		check.on_peer_rtts(fresh([(newcomer, ms(20))]));
		assert!(check.samples.contains_key(&newcomer));
	}

	#[test]
	fn samples_do_not_outlive_the_tick() {
		let peers = peers(1);
		let mut check = check_with(&peers);

		check.on_peer_rtts(fresh([(peers[0], ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::HighLatency));

		// Nothing polled in the next window: not judged.
		check.on_tick();
		assert_eq!(check.outcome, None);
	}

	#[test]
	fn peers_that_are_not_validators_do_not_count() {
		let peers = peers(1);
		let mut check = check_with(&peers);

		check.on_peer_rtts(fresh([(peers[0], ms(20)), (PeerId::random(), ms(900))]));
		check.on_peer_rtts(fresh([(PeerId::random(), ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::NormalLatency));

		// Only non-validators were pinged: not judged.
		check.on_peer_rtts(fresh([(PeerId::random(), ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, None);
	}

	#[test]
	fn a_peer_with_several_authority_ids_counts_once() {
		let slow = PeerId::random();
		let fast = peers(2);
		let mut check = ValidatorRtt::default();
		// Three authority ids on the slow peer, one on each fast peer.
		let connected = HashMap::from([
			(authority(0), slow),
			(authority(1), slow),
			(authority(2), slow),
			(authority(3), fast[0]),
			(authority(4), fast[1]),
		]);
		check.on_session_validators(Some(connected.keys().cloned().collect()));
		check.on_connected_validators(connected);

		check.on_peer_rtts(fresh([(slow, ms(900)), (fast[0], ms(20)), (fast[1], ms(30))]));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::NormalLatency));
	}

	#[test]
	fn not_judged_when_not_a_validator() {
		let peers = peers(1);
		let mut check = check_with(&peers);
		check.on_peer_rtts(fresh([(peers[0], ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::HighLatency));

		check.on_session_validators(None);
		check.on_peer_rtts(fresh([(peers[0], ms(900))]));
		check.on_tick();
		assert_eq!(check.outcome, None);
	}
}
