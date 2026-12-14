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

//! The checks: one module per check, and the routing of the observations and the events to
//! them. A check holds its state, its reference value and its verdict, and knows nothing about
//! where its inputs come from.

mod reachability;
mod validator_connectivity;
mod validator_rtt;

pub use validator_rtt::RTT_POLL_INTERVAL;

use crate::{Observation, LOG_TARGET};
use reachability::Reachability;
use validator_connectivity::ValidatorConnectivity;
use validator_rtt::ValidatorRtt;

/// What the subsystem tells the checks.
pub enum Event {
	/// The tick interval elapsed.
	Tick,
}

/// The state of every check.
#[derive(Default)]
pub struct Checks {
	reachability: Reachability,
	validator_connectivity: ValidatorConnectivity,
	validator_rtt: ValidatorRtt,
}

impl Checks {
	/// A producer reported an observation.
	/// Observations are routed by hand here to the relevant checks.
	pub fn on_observation(&mut self, observation: Observation) {
		gum::trace!(target: LOG_TARGET, ?observation, "Applying report");

		match observation {
			Observation::ConnectedValidators { validators, connected, resolved } => {
				self.validator_connectivity.on_session_validators(validators.clone());
				self.validator_connectivity
					.on_connected_validators(connected.keys().cloned().collect(), resolved);
				// The connected authorities first: a change of the session validators prunes the
				// samples by them.
				self.validator_rtt.on_connected_validators(connected);
				self.validator_rtt.on_session_validators(validators);
			},
			Observation::PeerRtts { rtts } => self.validator_rtt.on_peer_rtts(rtts),
			Observation::InboundConnection { peer } => {
				self.reachability.on_inbound_connection(peer)
			},
			Observation::InboundConnectionClosed { peer } => {
				self.reachability.on_inbound_connection_closed(peer)
			},
		}
	}

	/// The subsystem's clock moved on.
	pub fn on_event(&mut self, event: Event) {
		match event {
			Event::Tick => {
				self.reachability.on_tick();
				self.validator_connectivity.on_tick();
				self.validator_rtt.on_tick();
			},
		}
	}
}
