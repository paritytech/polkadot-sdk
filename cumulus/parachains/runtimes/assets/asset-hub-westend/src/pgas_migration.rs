// Copyright (C) Parity Technologies (UK) Ltd.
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

//! Single-block migration that creates the PGAS asset.

use crate::{
	Assets, PGASAssetId, PGASAssetIsSufficient, PGASAssetMinBalance, PGASAssetOwner, Runtime,
	RuntimeOrigin, TrustBackedAssetsInstance,
};
use frame_support::{
	traits::{fungibles, OnRuntimeUpgrade},
	weights::Weight,
};
use pallet_assets::WeightInfo as _;
use parachains_common::AccountId;

#[cfg(feature = "try-runtime")]
use alloc::vec::Vec;

/// The weights of the assets pallet instance that holds the PGAS asset.
type AssetsWeights = <Runtime as pallet_assets::Config<TrustBackedAssetsInstance>>::WeightInfo;

/// Creates the PGAS asset with the parameters of the genesis preset when it does not exist.
///
/// The v4 migration of `pallet_revive` converts native storage deposits into this asset and its
/// `pre_upgrade` requires the asset. The single-block migrations of an upgrade run before the
/// multi-block migrations start, so the asset exists when v4 runs. When the asset already exists,
/// nothing changes.
///
/// The asset is created with `force_create` from the root origin, which takes no deposit.
pub struct CreatePGASAsset;

impl OnRuntimeUpgrade for CreatePGASAsset {
	fn on_runtime_upgrade() -> Weight {
		let lookup = <Runtime as frame_system::Config>::DbWeight::get().reads(1);
		if <Assets as fungibles::Inspect<AccountId>>::asset_exists(PGASAssetId::get()) {
			return lookup;
		}
		if let Err(error) = Assets::force_create(
			RuntimeOrigin::root(),
			PGASAssetId::get().into(),
			PGASAssetOwner::get().into(),
			PGASAssetIsSufficient::get(),
			PGASAssetMinBalance::get(),
		) {
			tracing::error!(
				target: "runtime::CreatePGASAsset",
				?error, "failed to create the PGAS asset",
			);
		}
		lookup.saturating_add(AssetsWeights::force_create())
	}

	/// Fails when the PGAS asset does not exist or its owner is not [`PGASAssetOwner`].
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(_: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		let owner = <Assets as fungibles::roles::Inspect<AccountId>>::owner(PGASAssetId::get())
			.ok_or("the PGAS asset does not exist")?;
		frame_support::ensure!(owner == PGASAssetOwner::get(), "the PGAS asset has another owner");
		Ok(())
	}
}
