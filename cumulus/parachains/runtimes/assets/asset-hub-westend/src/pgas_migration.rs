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
	PGASAssetOwner, Revive, Runtime, RuntimeOrigin, TrustBackedAssetsInstance,
};
use frame_support::{
	storage::with_storage_layer,
	traits::{GetStorageVersion, OnRuntimeUpgrade},
	weights::Weight,
};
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

/// Whether the on-chain storage version of `pallet_revive` is below 4, the versions at which v4
/// runs.
fn revive_before_v4() -> bool {
	Revive::on_chain_storage_version() < 4
}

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

/// What `pre_upgrade` records for `post_upgrade`.
#[cfg(feature = "try-runtime")]
#[derive(codec::Encode, codec::Decode)]
struct PreUpgradeState {
	/// Whether `pallet_revive` is below storage version 4, so the migration runs.
	runs: bool,
	/// The details of the PGAS asset before the upgrade, `None` when it does not exist.
	before: Option<PGASAssetDetails>,
}

/// Creates the PGAS asset with the parameters of the genesis preset, or resets an existing PGAS
/// asset to them, while `pallet_revive` is below storage version 4.
///
/// The v4 migration of `pallet_revive` converts native storage deposits into this asset and its
/// `pre_upgrade` requires the asset. The single-block migrations of an upgrade run before the
/// multi-block migrations start, so the asset exists when v4 runs. From storage version 4 on, the
/// migration does nothing: the asset is prepared for v4, and after v4 it is left to its owner and
/// to root.
///
/// - When the asset does not exist, it is created with `force_create` from the root origin, which
///   takes no deposit.
/// - When the asset exists with other parameters, they are reset to those of the genesis preset
///   with `force_asset_status` from the root origin: owner, issuer, admin and freezer
///   [`PGASAssetOwner`], [`PGASAssetIsSufficient`], [`PGASAssetMinBalance`] and status `Live`.
/// - When the asset exists with the parameters of the genesis preset, nothing is written.
///
/// The reset changes the details of the asset only. Supply, approvals and metadata stay, and
/// the accounts of the asset keep their balances and their frozen or blocked status.
/// `force_asset_status` does not move deposits: the asset and metadata deposits stay reserved on
/// the previous owner, and a later `finish_destroy` or `clear_metadata` unreserves them from the
/// new owner. v4 cannot convert the deposit of an account it cannot mint to or hold on, so a
/// reset of an asset with accounts or supply is logged as an error and makes `post_upgrade` fail.
///
/// Creation and reset each run in their own storage layer, so a failed call leaves nothing
/// behind. An asset in `Destroying` cannot be reset, as `force_asset_status` refuses that status:
/// it is left as it is, an error is logged and `post_upgrade` fails.
pub struct CreatePGASAsset;

impl OnRuntimeUpgrade for CreatePGASAsset {
	fn on_runtime_upgrade() -> Weight {
		let db_weight = <Runtime as frame_system::Config>::DbWeight::get();
		if !revive_before_v4() {
			return db_weight.reads(1);
		}
		let reads = db_weight.reads(2);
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
			return reads.saturating_add(AssetsWeights::force_create());
		};
		let Err(mismatch) = check_genesis_parameters(&details) else {
			return reads;
		};
		if details.status == AssetStatus::Destroying {
			tracing::error!(
				target: "runtime::CreatePGASAsset",
				"the PGAS asset is being destroyed and cannot be reset",
			);
			return reads;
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
			Ok(()) if details.accounts == 0 && details.supply == 0 => tracing::warn!(
				target: "runtime::CreatePGASAsset",
				reason = mismatch, "the PGAS asset was reset to the genesis parameters",
			),
			Ok(()) => tracing::error!(
				target: "runtime::CreatePGASAsset",
				reason = mismatch, accounts = details.accounts, supply = details.supply,
				"the PGAS asset was reset to the genesis parameters; its accounts and supply are \
				unchanged",
			),
		}
		reads.saturating_add(AssetsWeights::force_asset_status())
	}

	/// Records whether the migration runs and the PGAS asset as it is before the upgrade.
	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
		use codec::Encode;

		let state = PreUpgradeState {
			runs: revive_before_v4(),
			before: PGASAsset::get(PGASAssetId::get()),
		};
		Ok(state.encode())
	}

	/// Fails unless the PGAS asset exists with the parameters of the genesis preset, or when it
	/// was reset with existing accounts or supply. Checks nothing when the migration did not run.
	///
	/// Supply, deposit, accounts, sufficients and approvals are not compared with the genesis
	/// preset: they change with use or are kept by a reset.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(state: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		use codec::Decode;
		use frame_support::ensure;

		let PreUpgradeState { runs, before } = PreUpgradeState::decode(&mut &state[..])
			.map_err(|_| "cannot decode the state of pre_upgrade")?;
		if !runs {
			return Ok(());
		}
		let details = PGASAsset::get(PGASAssetId::get()).ok_or("the PGAS asset does not exist")?;
		check_genesis_parameters(&details)?;
		let reset_with_holdings = before.is_some_and(|before| {
			check_genesis_parameters(&before).is_err() && (before.accounts > 0 || before.supply > 0)
		});
		ensure!(!reset_with_holdings, "the PGAS asset was reset with existing accounts or supply");
		Ok(())
	}
}
