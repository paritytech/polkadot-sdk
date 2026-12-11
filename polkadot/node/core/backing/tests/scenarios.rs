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

//! Deterministic simulation scenarios for `polkadot-node-core-backing`.
//!
//! Backing runs as the subsystem under test against the test-sim chain model, real
//! prospective-parachains and stubs for candidate-validation and the availability store, all on
//! one single-threaded executor with a mock clock. Whether backing has reacted to a stimulus is
//! read off once every task is parked, so a reaction that never comes fails the scenario at
//! once, instead of after a wall-clock timeout.
//!
//! Single integration target: subdirectories below `tests/` are referenced via `mod` from this
//! file and compile into the same binary.
//!
//! # Topics
//!
//! - `second.rs`  backing's answer to `CandidateBackingMessage::Second`.

mod common;

#[path = "scenarios/second.rs"]
mod second;
