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

//! Validator connectivity ratio: are we connected to enough validators of the current session.
//!
//! The input for the check is the authorities we hold a validation peer set connection with. At
//! every tick, the check passes when the share of the session's other validators among them is
//! above the threshold. It is not judged when we are not a validator of the session.
//!
//! The first snapshot is not judged: the first leaf after a long sync can arrive right before a
//! tick, when gossip support has only just requested the connections.

use crate::LOG_TARGET;
use polkadot_primitives::AuthorityDiscoveryId;
use std::collections::HashSet;

/// The share of the session's validators we must be connected to, in percent, to pass.
/// Equals gossip-support's `LOW_CONNECTIVITY_WARN_THRESHOLD` but still kept as a separate constant
/// in case we want to change the check behaviour.
const MIN_CONNECTED_PERCENT: usize = 85;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
	/// `MIN_CONNECTED_PERCENT` requirement is satisfied.
	WellConnected,
	/// `MIN_CONNECTED_PERCENT` requirement is NOT satisfied.
	LowConnectivity,
}

/// What gossip support reported at a leaf.
struct AuthoritySnapshot {
	/// The authorities we are connected to.
	connected: HashSet<AuthorityDiscoveryId>,
	/// The authorities with a known address.
	resolved: HashSet<AuthorityDiscoveryId>,
}

/// Checks if we are connected to enough validators of the current session.
#[derive(Default)]
pub struct ValidatorConnectivity {
	/// The other validators of the current session. `None` when we are not one of them, or no
	/// session was seen yet.
	validators: Option<HashSet<AuthorityDiscoveryId>>,
	/// The latest snapshot. `None` when none arrived since the last tick.
	snapshot: Option<AuthoritySnapshot>,
	/// The result from the last check. `None` when it was not judged.
	outcome: Option<Outcome>,
	/// The percent of the last judged check.
	percent: Option<usize>,
	/// Whether the first snapshot was already skipped.
	warmed_up: bool,
}

impl ValidatorConnectivity {
	/// Note the other validators of the current session.
	pub fn on_session_validators(&mut self, validators: Option<HashSet<AuthorityDiscoveryId>>) {
		if validators.is_none() {
			// Forget the outcome, so that the first check after we are a validator again logs.
			self.outcome = None;
		}
		self.validators = validators;
	}

	/// Note the latest snapshot of connected authorities and of the authorities with a known
	/// address.
	pub fn on_connected_validators(
		&mut self,
		connected: HashSet<AuthorityDiscoveryId>,
		resolved: HashSet<AuthorityDiscoveryId>,
	) {
		self.snapshot = Some(AuthoritySnapshot { connected, resolved });
	}

	/// Determine the check outcome.
	pub fn on_tick(&mut self) {
		// Make sure there are some validators so that we can safely use it as a denominator.
		let Some(validators) = self.validators.as_ref().filter(|v| !v.is_empty()) else { return };
		// Each snapshot is judged once.
		let Some(snapshot) = self.snapshot.take() else {
			// No data => clear the outcome
			self.outcome = None;
			gum::warn!(
				target: LOG_TARGET,
				"No connected validators reported since the last check: validator connectivity was not judged",
			);
			return;
		};
		// The first snapshot may be taken before the connections had time to establish, so the
		// first verdict comes at least one full tick after the first leaf.
		if !self.warmed_up {
			self.warmed_up = true;
			return;
		}

		let total = validators.len();
		let connected = validators.intersection(&snapshot.connected).count();
		// The validators we are not connected to and have no address to dial: either they do not
		// publish one or our lookups fail.
		let unresolved = validators
			.iter()
			.filter(|v| !snapshot.connected.contains(v) && !snapshot.resolved.contains(v))
			.count();
		let Some(percent) = connected.saturating_mul(100).checked_div(total) else { return };
		let outcome = if percent <= MIN_CONNECTED_PERCENT {
			Outcome::LowConnectivity
		} else {
			Outcome::WellConnected
		};
		gum::trace!(
			target: LOG_TARGET,
			?outcome,
			percent,
			connected,
			total,
			unresolved,
			"Validator connectivity judged",
		);

		let same_outcome = self.outcome.replace(outcome) == Some(outcome);
		let same_percent = self.percent.replace(percent) == Some(percent);
		// Log when the outcome changes. While the connectivity is low, log also every time the
		// percent changes: otherwise the operator keeps seeing the value from the first warning,
		// even if the connectivity got much worse (or better) since then. This is at most one line
		// per tick. While well connected the exact percent is not interesting, so we stay quiet.
		if same_outcome && (same_percent || outcome == Outcome::WellConnected) {
			return;
		}

		let not_connected = total - connected;
		match outcome {
			Outcome::WellConnected => gum::debug!(
				target: LOG_TARGET,
				connected,
				total,
				"Connected to enough validators of the session",
			),
			Outcome::LowConnectivity => gum::warn!(
				target: LOG_TARGET,
				min_percent = MIN_CONNECTED_PERCENT,
				"Low connectivity: connected to {connected} out of {total} other validators of the \
				 session ({percent}%). Of the {not_connected} validators we are not connected to, \
				 {unresolved} have no known address.",
			),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use sp_application_crypto::ByteArray;

	fn authorities(range: std::ops::Range<u8>) -> HashSet<AuthorityDiscoveryId> {
		range.map(|i| AuthorityDiscoveryId::from_slice(&[i; 32]).unwrap()).collect()
	}

	/// A check which has already skipped its first snapshot.
	fn warmed_up() -> ValidatorConnectivity {
		ValidatorConnectivity { warmed_up: true, ..Default::default() }
	}

	/// The outcome at a tick in a session of `total` validators with `connected` of them connected.
	fn outcome_with(connected: u8, total: u8) -> Option<Outcome> {
		let mut check = warmed_up();
		check.on_session_validators(Some(authorities(0..total)));
		check.on_connected_validators(authorities(0..connected), HashSet::new());
		check.on_tick();
		check.outcome
	}

	#[test]
	fn connected_above_the_threshold() {
		assert_eq!(outcome_with(18, 20), Some(Outcome::WellConnected));
		assert_eq!(outcome_with(20, 20), Some(Outcome::WellConnected));
	}

	#[test]
	fn low_connectivity_at_the_threshold() {
		assert_eq!(outcome_with(17, 20), Some(Outcome::LowConnectivity));
	}

	#[test]
	fn low_connectivity_below_the_threshold() {
		assert_eq!(outcome_with(16, 20), Some(Outcome::LowConnectivity));
		assert_eq!(outcome_with(0, 20), Some(Outcome::LowConnectivity));
	}

	#[test]
	fn the_first_snapshot_is_not_judged() {
		let mut check = ValidatorConnectivity::default();
		check.on_session_validators(Some(authorities(0..20)));

		// A tick without a snapshot does not count as the warm up.
		check.on_tick();
		assert_eq!(check.outcome, None);

		check.on_connected_validators(authorities(0..0), HashSet::new());
		check.on_tick();
		assert_eq!(check.outcome, None);

		check.on_connected_validators(authorities(0..20), HashSet::new());
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::WellConnected));
	}

	#[test]
	fn not_judged_without_validators() {
		let mut check = warmed_up();
		check.on_connected_validators(authorities(0..20), HashSet::new());
		check.on_tick();
		assert_eq!(check.outcome, None);

		check.on_session_validators(Some(HashSet::new()));
		check.on_tick();
		assert_eq!(check.outcome, None);
	}

	#[test]
	fn not_judged_without_a_new_snapshot() {
		let mut check = warmed_up();

		// New session, but no report
		check.on_session_validators(Some(authorities(0..20)));
		check.on_tick();
		assert_eq!(check.outcome, None);

		// Once the report arrives there is an outcome
		check.on_connected_validators(authorities(0..20), HashSet::new());
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::WellConnected));

		// The snapshot is not judged twice
		check.on_tick();
		assert_eq!(check.outcome, None);

		// ... even after a new session
		check.on_connected_validators(authorities(0..20), HashSet::new());
		check.on_tick();
		check.on_session_validators(Some(authorities(20..40)));
		check.on_tick();
		assert_eq!(check.outcome, None);
	}

	#[test]
	fn the_outcome_follows_the_session_validators() {
		let mut check = warmed_up();
		check.on_session_validators(Some(authorities(0..20)));
		check.on_connected_validators(authorities(0..20), HashSet::new());
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::WellConnected));

		check.on_session_validators(Some(authorities(20..40)));
		check.on_connected_validators(authorities(0..20), HashSet::new());
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::LowConnectivity));

		// The outcome is forgotten when we are not a validator.
		check.on_session_validators(None);
		check.on_tick();
		assert_eq!(check.outcome, None);
	}

	#[test]
	fn authorities_outside_the_session_do_not_count() {
		let mut check = warmed_up();
		check.on_session_validators(Some(authorities(0..20)));
		check.on_connected_validators(authorities(10..40), HashSet::new());
		check.on_tick();
		assert_eq!(check.outcome, Some(Outcome::LowConnectivity));
	}
}
