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
use frame_support::{storage::with_storage_layer, traits::OnRuntimeUpgrade, weights::Weight};
use pallet_assets::WeightInfo as _;

#[cfg(feature = "try-runtime")]
use alloc::vec::Vec;

/// The weights of the assets pallet instance that holds the PGAS asset.
type AssetsWeights = <Runtime as pallet_assets::Config<TrustBackedAssetsInstance>>::WeightInfo;

/// The assets of the pallet instance that holds the PGAS asset.
type PGASAsset = pallet_assets::Asset<Runtime, TrustBackedAssetsInstance>;

/// Creates the PGAS asset with the parameters of the genesis preset when it does not exist.
///
/// The v4 migration of `pallet_revive` converts native storage deposits into this asset and its
/// `pre_upgrade` requires the asset. The single-block migrations of an upgrade run before the
/// multi-block migrations start, so the asset exists when v4 runs.
///
/// The asset is created with `force_create` from the root origin, which takes no deposit, in its
/// own storage layer, so a failed creation leaves nothing behind. When the asset already exists,
/// nothing changes; an owner other than [`PGASAssetOwner`] is logged as an error.
pub struct CreatePGASAsset;

impl OnRuntimeUpgrade for CreatePGASAsset {
	fn on_runtime_upgrade() -> Weight {
		let lookup = <Runtime as frame_system::Config>::DbWeight::get().reads(1);
		if let Some(details) = PGASAsset::get(PGASAssetId::get()) {
			if details.owner != PGASAssetOwner::get() {
				tracing::error!(
					target: "runtime::CreatePGASAsset",
					owner = ?details.owner, expected = ?PGASAssetOwner::get(),
					"the PGAS asset exists with another owner",
				);
			}
			return lookup;
		}
		let created = with_storage_layer(|| {
			Assets::force_create(
				RuntimeOrigin::root(),
				PGASAssetId::get().into(),
				PGASAssetOwner::get().into(),
				PGASAssetIsSufficient::get(),
				PGASAssetMinBalance::get(),
			)
		});
		if let Err(error) = created {
			tracing::error!(
				target: "runtime::CreatePGASAsset",
				?error, "failed to create the PGAS asset",
			);
		}
		lookup.saturating_add(AssetsWeights::force_create())
	}

	/// Fails unless the PGAS asset exists, is live and has the roles, sufficiency and minimum
	/// balance this migration creates it with.
	///
	/// Supply, accounts, sufficients and approvals are not compared: they change with use.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(_: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		use frame_support::ensure;
		use pallet_assets::AssetStatus;

		let details = PGASAsset::get(PGASAssetId::get()).ok_or("the PGAS asset does not exist")?;
		let owner = PGASAssetOwner::get();
		ensure!(details.owner == owner, "the PGAS asset has another owner");
		ensure!(
			[&details.issuer, &details.admin, &details.freezer]
				.iter()
				.all(|role| **role == owner),
			"the PGAS asset has another issuer, admin or freezer",
		);
		ensure!(
			details.is_sufficient == PGASAssetIsSufficient::get(),
			"the PGAS asset has another sufficiency",
		);
		ensure!(
			details.min_balance == PGASAssetMinBalance::get(),
			"the PGAS asset has another minimum balance",
		);
		ensure!(details.status == AssetStatus::Live, "the PGAS asset is not live");
		Ok(())
	}
}
