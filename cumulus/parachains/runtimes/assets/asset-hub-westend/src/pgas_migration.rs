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

//! Single-block migration that creates the PGAS asset or resets it to its genesis parameters.

use crate::{
	AccountId, Assets, Balance, PGASAssetId, PGASAssetIsSufficient, PGASAssetMinBalance,
	PGASAssetOwner, Runtime, RuntimeOrigin, TrustBackedAssetsInstance,
};
use frame_support::{storage::with_storage_layer, traits::OnRuntimeUpgrade, weights::Weight};
use pallet_assets::{AssetDetails, AssetStatus, DepositBalanceOf, WeightInfo as _};

#[cfg(feature = "try-runtime")]
use alloc::vec::Vec;

/// The weights of the assets pallet instance that holds the PGAS asset.
type AssetsWeights = <Runtime as pallet_assets::Config<TrustBackedAssetsInstance>>::WeightInfo;

/// The assets of the pallet instance that holds the PGAS asset.
type PGASAsset = pallet_assets::Asset<Runtime, TrustBackedAssetsInstance>;

/// The details of an asset of the pallet instance that holds the PGAS asset.
type PGASAssetDetails =
	AssetDetails<Balance, AccountId, DepositBalanceOf<Runtime, TrustBackedAssetsInstance>>;

/// Checks that `details` has the parameters the genesis preset gives the PGAS asset.
///
/// The owner, issuer, admin and freezer must be [`PGASAssetOwner`], the sufficiency
/// [`PGASAssetIsSufficient`], the minimum balance [`PGASAssetMinBalance`] and the status `Live`.
/// The error names the first parameter that differs.
fn check_genesis_parameters(details: &PGASAssetDetails) -> Result<(), &'static str> {
	let owner = PGASAssetOwner::get();
	[
		(details.owner == owner, "the PGAS asset has another owner"),
		(
			[&details.issuer, &details.admin, &details.freezer]
				.iter()
				.all(|role| **role == owner),
			"the PGAS asset has another issuer, admin or freezer",
		),
		(
			details.is_sufficient == PGASAssetIsSufficient::get(),
			"the PGAS asset has another sufficiency",
		),
		(
			details.min_balance == PGASAssetMinBalance::get(),
			"the PGAS asset has another minimum balance",
		),
		(details.status == AssetStatus::Live, "the PGAS asset is not live"),
	]
	.into_iter()
	.find_map(|(matches, mismatch)| (!matches).then_some(mismatch))
	.map_or(Ok(()), Err)
}

/// Creates the PGAS asset with the parameters of the genesis preset, or resets an existing PGAS
/// asset to them.
///
/// The v4 migration of `pallet_revive` converts native storage deposits into this asset and its
/// `pre_upgrade` requires the asset. The single-block migrations of an upgrade run before the
/// multi-block migrations start, so the asset exists when v4 runs.
///
/// - When the asset does not exist, it is created with `force_create` from the root origin, which
///   takes no deposit.
/// - When the asset exists with other parameters, they are reset to those of the genesis preset
///   with `force_asset_status` from the root origin: owner, issuer, admin and freezer
///   [`PGASAssetOwner`], [`PGASAssetIsSufficient`], [`PGASAssetMinBalance`] and status `Live`.
///   Balances, supply, accounts and approvals stay as they are. The deposit of an asset created
///   with the signed `create` call stays reserved on the account that created it.
/// - When the asset exists with the parameters of the genesis preset, nothing is written.
///
/// Creation and reset each run in their own storage layer, so a failed call leaves nothing
/// behind. An asset in `Destroying` cannot be reset, as `force_asset_status` refuses that status:
/// it is left as it is, an error is logged and `post_upgrade` fails.
pub struct CreatePGASAsset;

impl OnRuntimeUpgrade for CreatePGASAsset {
	fn on_runtime_upgrade() -> Weight {
		let lookup = <Runtime as frame_system::Config>::DbWeight::get().reads(1);
		let Some(details) = PGASAsset::get(PGASAssetId::get()) else {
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
			return lookup.saturating_add(AssetsWeights::force_create());
		};
		let Err(mismatch) = check_genesis_parameters(&details) else {
			return lookup;
		};
		if details.status == AssetStatus::Destroying {
			tracing::error!(
				target: "runtime::CreatePGASAsset",
				"the PGAS asset is being destroyed and cannot be reset",
			);
			return lookup;
		}
		let owner = PGASAssetOwner::get();
		let reset = with_storage_layer(|| {
			Assets::force_asset_status(
				RuntimeOrigin::root(),
				PGASAssetId::get().into(),
				owner.clone().into(),
				owner.clone().into(),
				owner.clone().into(),
				owner.into(),
				PGASAssetMinBalance::get(),
				PGASAssetIsSufficient::get(),
				false,
			)
		});
		match reset {
			Err(error) => tracing::error!(
				target: "runtime::CreatePGASAsset",
				?error, "failed to reset the PGAS asset",
			),
			Ok(()) if details.supply == 0 => tracing::warn!(
				target: "runtime::CreatePGASAsset",
				reason = mismatch, "the PGAS asset was reset to the genesis parameters",
			),
			Ok(()) => tracing::warn!(
				target: "runtime::CreatePGASAsset",
				reason = mismatch, supply = details.supply,
				"the PGAS asset was reset to the genesis parameters; its supply and balances are \
				unchanged",
			),
		}
		lookup.saturating_add(AssetsWeights::force_asset_status())
	}

	/// Fails unless the PGAS asset exists with the parameters of the genesis preset.
	///
	/// Supply, deposit, accounts, sufficients and approvals are not compared: they change with
	/// use or are kept by a reset.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(_: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		let details = PGASAsset::get(PGASAssetId::get()).ok_or("the PGAS asset does not exist")?;
		check_genesis_parameters(&details)?;
		Ok(())
	}
}
