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

//! Backing-flavoured `World`: a [`WorldBase`] with backing as the subsystem under test, the
//! subsystems it talks to around it, and verbs for driving `Second`.

use super::CandidateBacking;
use polkadot_node_core_prospective_parachains::ProspectiveParachainsSubsystem;
use polkadot_node_subsystem::{
	messages::{AllMessages, CandidateBackingMessage},
	overseer::Subsystem,
};
use polkadot_primitives::{CoreIndex, Id as ParaId, ValidatorIndex};
use polkadot_subsystem_test_sim::{
	aux::{
		spawn_aux, AvailabilityStoreStub, CandidateOutputs, CandidateValidationStub,
		ProvisionerNoop, StatementDistributionNoop,
	},
	builders::{fixtures::default_validators, Candidate},
	chain::CoreSchedule,
	contract::Effect,
	world_base::{HasBase, WorldBase, WorldConfig},
};
use std::time::Duration;

// Re-export `HasBase` so scenarios' `use ...world::WorldExt` brings the trait methods
// (`new_block`, `candidate_at`, `validation_code_hash`, ...) into scope.
pub use polkadot_subsystem_test_sim::world_base::HasBase as WorldExt;

/// The para the default config schedules.
pub const PARA: ParaId = ParaId::new(2000);

/// Default [`WorldConfig`]: [`PARA`] on core 0 at every block, assigned to a group of the
/// local validator (index 0) and one other.
pub fn backing_world_config() -> WorldConfig {
	WorldConfig::default()
		.with_validators(default_validators())
		.with_validator_groups(vec![vec![ValidatorIndex(0), ValidatorIndex(1)]])
		.with_schedule(CoreIndex(0), CoreSchedule::always(PARA))
}

/// Backing's answer to `CandidateBackingMessage::Second`, as the collator protocol sees it.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
	/// `CollatorProtocolMessage::Seconded`.
	Seconded,
	/// `CollatorProtocolMessage::Invalid`.
	Invalid,
}

/// Backing-flavoured test world.
pub struct World {
	/// Shared base: `Sim`, chain model, leaf bookkeeping.
	pub base: WorldBase<CandidateBacking>,
	/// Validation-stub registry: what validating a candidate outputs.
	outputs: CandidateOutputs,
}

impl HasBase for World {
	type Sut = CandidateBacking;
	fn base(&self) -> &WorldBase<Self::Sut> {
		&self.base
	}
	fn base_mut(&mut self) -> &mut WorldBase<Self::Sut> {
		&mut self.base
	}
}

impl World {
	/// Start backing among real prospective-parachains, a candidate-validation stub that
	/// approves every candidate, an availability-store stub, and drop-on-floor
	/// statement-distribution and provisioner. No leaves are active until
	/// `world.new_block().activate()`.
	pub fn start(config: WorldConfig) -> Self {
		let mut base = WorldBase::<CandidateBacking>::start(config);
		let outputs = CandidateOutputs::default();

		let sim = &mut base.sim;
		let (prospective, prospective_rx) = spawn_aux(
			sim,
			"prospective-parachains",
			|msg| match msg {
				AllMessages::ProspectiveParachains(inner) => Ok(inner),
				other => Err(other),
			},
			|ctx| ProspectiveParachainsSubsystem::new(Default::default()).start(ctx),
		);
		sim.register_aux(prospective, prospective_rx);
		let validation = CandidateValidationStub::always_valid(sim, outputs.clone());
		sim.register_aux_slot_only(validation);
		let availability_store = AvailabilityStoreStub::spawn(sim);
		sim.register_aux_slot_only(availability_store);
		sim.register_aux_slot_only(StatementDistributionNoop::new());
		sim.register_aux_slot_only(ProvisionerNoop::new());

		Self { base, outputs }
	}

	/// Hand `candidate` to backing to second, as the collator protocol does once it has
	/// fetched a collation. Validating it outputs the candidate's own commitments.
	pub fn second(&mut self, candidate: &Candidate) {
		self.outputs
			.insert(candidate.hash(), candidate.commitments.clone(), candidate.pvd.clone());
		self.base.sim.send(CandidateBackingMessage::Second {
			scheduling_parent: candidate.relay_parent(),
			candidate: candidate.receipt.clone(),
			pvd: candidate.pvd.clone(),
			pov: Candidate::empty_pov(),
		});
	}

	/// Backing's answer to `Second` for `candidate`.
	///
	/// Read once the simulation is quiescent, with no simulated time passing: nothing on the
	/// way from `Second` to the answer waits on a timer. The runtime API, candidate-validation,
	/// the availability store and prospective-parachains all reply as soon as asked, so with
	/// every task parked, an answer not sent yet is never sent.
	///
	/// # Panics
	///
	/// With the timeline, if backing went idle without answering.
	#[track_caller]
	pub fn answer_to_second(&mut self, candidate: &Candidate) -> Answer {
		let hash = candidate.hash();
		self.base.sim.settle();
		let answer = self.base.sim.expect(
			|e| match e {
				Effect::ReportSeconded { candidate_hash, .. } |
				Effect::ReportInvalid { candidate_hash, .. } => *candidate_hash == hash,
				_ => false,
			},
			Duration::ZERO,
			"backing's answer to `Second` (`Seconded` or `Invalid`) by the time it went idle",
		);
		match answer {
			Effect::ReportSeconded { .. } => Answer::Seconded,
			Effect::ReportInvalid { .. } => Answer::Invalid,
			other => unreachable!("the predicate only matches answers; got {other:?}"),
		}
	}
}
