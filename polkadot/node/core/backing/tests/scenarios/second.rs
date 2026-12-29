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

//! Backing's answer to `CandidateBackingMessage::Second`.
//!
//! The collator protocol tracks every collation it hands to backing until backing answers
//! `Seconded` or `Invalid`, so every `Second` backing acts on must end in one of the two.

use crate::common::world::{backing_world_config, Answer, World, WorldExt as _, PARA};
use polkadot_primitives::{Hash, HeadData, ValidationCodeHash};
use polkadot_subsystem_test_sim::builders::CandidateBuilder;

/// A candidate of [`PARA`] at the world's leaf, otherwise left to the caller.
fn candidate(w: &World) -> CandidateBuilder {
	w.candidate_at(w.leaf()).para(PARA).head_data(HeadData(vec![1]))
}

/// Control for the scenarios below: in this world, backing seconds a candidate that is fine,
/// so a different answer is down to the candidate, not to missing scaffolding.
#[test]
fn candidate_is_seconded() {
	let mut w = World::start(backing_world_config());
	w.new_block().activate();
	let candidate = candidate(&w).build();

	w.second(&candidate);

	assert_eq!(w.answer_to_second(&candidate), Answer::Seconded);
}

/// The relay chain backs only candidates committing to their para's current code, and stores
/// code from the moment an upgrade to it is scheduled. A candidate naming code the chain does
/// not know at the scheduling parent can never be backed: it is invalid.
#[test]
fn candidate_with_unknown_validation_code_is_reported_invalid() {
	let mut w = World::start(backing_world_config());
	w.new_block().activate();
	let unknown_code = ValidationCodeHash::from(Hash::repeat_byte(0xc0));
	assert_ne!(unknown_code, w.validation_code_hash());
	let candidate = candidate(&w).validation_code_hash(unknown_code).build();

	w.second(&candidate);

	assert_eq!(w.answer_to_second(&candidate), Answer::Invalid);
}
