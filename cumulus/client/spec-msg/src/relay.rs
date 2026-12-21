// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// Cumulus is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Cumulus is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Cumulus. If not, see <https://www.gnu.org/licenses/>.

//! The relay chain's view of each source's newest included `StreamsRoot`.

use crate::LOG_TARGET;
use codec::DecodeAll;
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::StreamsRoot;
use cumulus_relay_chain_interface::{
	call_runtime_api, OccupiedCoreAssumption, PHash, RelayChainInterface,
};
use polkadot_primitives::runtime_api::ParachainHost;
use sp_api::RuntimeApiInfo;
use sp_runtime::{
	traits::{Block as BlockT, Header},
	SaturatedConversion,
};

/// Both values must come from the same finalized relay block.
pub struct FinalizedRing {
	/// Height of the included parachain head.
	pub covered: u64,
	/// Roots still eligible for inclusion, oldest first.
	pub roots: Vec<StreamsRoot>,
}

/// The relay runtime API giving a source's newest included `StreamsRoot`.
pub const NEWEST_INCLUDED_PROVIDES: &str = "ParachainHost_newest_included_provides";

/// The `ParachainHost` version that added [`NEWEST_INCLUDED_PROVIDES`].
pub const NEWEST_INCLUDED_PROVIDES_VERSION: u32 = 17;

/// The newest included root at `at`. A failed relay call leaves the source's root unknown.
pub(crate) async fn answered_newest_included_provides(
	relay: &(impl RelayChainInterface + ?Sized),
	at: PHash,
	source: ParaId,
) -> Result<Option<StreamsRoot>, ()> {
	call_runtime_api::<Option<StreamsRoot>>(relay, NEWEST_INCLUDED_PROVIDES, at, source)
		.await
		.map_err(|e| log::debug!(target: LOG_TARGET, "{NEWEST_INCLUDED_PROVIDES} failed: {e}"))
}

/// Whether relay block `at` has [`NEWEST_INCLUDED_PROVIDES`].
pub async fn relay_has_api(relay: &(impl RelayChainInterface + ?Sized), at: PHash) -> bool {
	host_version(relay, at)
		.await
		.is_some_and(|v| v >= NEWEST_INCLUDED_PROVIDES_VERSION)
}

async fn host_version(relay: &(impl RelayChainInterface + ?Sized), at: PHash) -> Option<u32> {
	let id = <dyn ParachainHost<polkadot_primitives::Block>>::ID;
	relay
		.version(at)
		.await
		.map_err(|e| {
			log::debug!(target: LOG_TARGET, "Relay runtime version at {at:?} unavailable: {e}");
		})
		.ok()?
		.api_version(&id)
}

pub(crate) async fn recent_provides(
	relay: &dyn RelayChainInterface,
	at: PHash,
	source: ParaId,
) -> Result<Vec<StreamsRoot>, String> {
	call_runtime_api(relay, "ParachainHost_recent_provides", at, source)
		.await
		.map_err(|e| format!("recent provides for {source:?} at {at:?}: {e}"))
}

pub(crate) async fn finalized_ring<Block: BlockT>(
	relay: &dyn RelayChainInterface,
	us: ParaId,
) -> Option<FinalizedRing> {
	let at = relay.finalized_block_hash().await.ok()?;
	let data = relay
		.persisted_validation_data(at, us, OccupiedCoreAssumption::TimedOut)
		.await
		.ok()??;
	ring_at::<Block>(
		&data.parent_head.0,
		host_version(relay, at).await,
		recent_provides(relay, at, us),
	)
	.await
}

async fn ring_at<Block: BlockT>(
	mut head: &[u8],
	version: Option<u32>,
	roots: impl std::future::Future<Output = Result<Vec<StreamsRoot>, String>>,
) -> Option<FinalizedRing> {
	let header = Block::Header::decode_all(&mut head).ok()?;
	let covered = (*header.number()).saturated_into();
	let roots =
		if version? >= NEWEST_INCLUDED_PROVIDES_VERSION { roots.await.ok()? } else { Vec::new() };
	Some(FinalizedRing { covered, roots })
}

#[cfg(test)]
mod tests {
	use super::*;
	use codec::Encode;
	use futures::{executor::block_on, future::ready};
	use sp_runtime::{generic::Block, testing::Header, OpaqueExtrinsic};

	#[test]
	fn only_an_answered_ring_or_a_confirmed_old_api_can_authorize_pruning() {
		type TestBlock = Block<Header, OpaqueExtrinsic>;
		let head = Header::new_from_number(9).encode();
		let read = |bytes: &[u8], version, roots| {
			block_on(ring_at::<TestBlock>(bytes, version, ready(roots)))
		};
		assert!(read(&[], Some(17), Ok(vec![])).is_none());
		assert!(read(&head, None, Ok(vec![])).is_none());
		assert!(read(&head, Some(17), Err("unavailable".into())).is_none());
		let old = read(&head, Some(16), Err("not supported".into())).unwrap();
		assert_eq!(old.covered, 9);
		assert!(old.roots.is_empty());
		assert!(read(&head, Some(17), Ok(vec![])).unwrap().roots.is_empty());
		let roots = vec![StreamsRoot(PHash::repeat_byte(1))];
		assert_eq!(read(&head, Some(17), Ok(roots.clone())).unwrap().roots, roots);
	}
}
