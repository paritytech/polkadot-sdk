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

//! `SubsystemUnderTest` adapter for the production
//! [`polkadot_node_core_backing::CandidateBackingSubsystem`].

use futures::{future::BoxFuture, FutureExt};
use polkadot_node_core_backing::CandidateBackingSubsystem;
use polkadot_node_subsystem::{
	messages::{AllMessages, CandidateBackingMessage},
	overseer::Subsystem,
	SpawnGlue,
};
use polkadot_node_subsystem_test_helpers::TestSubsystemContext;
use polkadot_primitives::PARACHAIN_KEY_TYPE_ID;
use polkadot_subsystem_test_sim::{
	harness::SubsystemUnderTest,
	runtime::{LocalPoolSpawner, MockClock},
};
use sp_keyring::Sr25519Keyring;
use sp_keystore::{Keystore, KeystorePtr};
use std::sync::Arc;

/// The validator the local node runs as: first of the default validator set.
pub const LOCAL_VALIDATOR: Sr25519Keyring = Sr25519Keyring::Alice;

/// Adapter for the production `CandidateBackingSubsystem`, running as [`LOCAL_VALIDATOR`].
pub struct CandidateBacking;

impl SubsystemUnderTest for CandidateBacking {
	type Message = CandidateBackingMessage;

	fn spawn(
		ctx: TestSubsystemContext<Self::Message, SpawnGlue<LocalPoolSpawner>>,
		_clock: Arc<MockClock>,
	) -> BoxFuture<'static, ()> {
		// Backing takes no clock: it reacts to messages and signals only.
		let keystore: KeystorePtr = Arc::new(sc_keystore::LocalKeystore::in_memory());
		Keystore::sr25519_generate_new(
			&*keystore,
			PARACHAIN_KEY_TYPE_ID,
			Some(&LOCAL_VALIDATOR.to_seed()),
		)
		.expect("in-memory keystore accepts a key");
		let subsystem = CandidateBackingSubsystem::new(keystore, Default::default());
		subsystem.start(ctx).future.map(|_| ()).boxed()
	}

	fn try_extract_inbound(msg: AllMessages) -> Result<Self::Message, AllMessages> {
		match msg {
			AllMessages::CandidateBacking(inner) => Ok(inner),
			other => Err(other),
		}
	}
}
