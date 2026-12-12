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

use crate::xcm_config::bridging::to_rococo::{AssetHubRococo, RococoEcosystem};
use alloc::{vec, vec::Vec};
use assets_common::{
	local_and_foreign_assets::ForeignAssetReserveData,
	migrations::foreign_assets_reserves::ForeignAssetsReservesProvider,
};
use core::marker::PhantomData;
use frame_support::{
	migrations::{MigrationId, SteppedMigration, SteppedMigrationError},
	traits::{Contains, Get, StorageInfoTrait},
	weights::{Weight, WeightMeter},
};
use testnet_parachains_constants::westend::snowbridge::EthereumLocation;
use westend_runtime_constants::system_parachain::ASSET_HUB_ID;
use xcm::v5::{Junction, Location};
use xcm_builder::StartsWith;

/// This type provides reserves information for `asset_id`. Meant to be used in a migration running
/// on the Asset Hub Westend upgrade which changes the Foreign Assets reserve-transfers and
/// teleports from hardcoded rules to per-asset configured reserves.
///
/// The hardcoded rules (see `xcm_config.rs`) migrated here:
/// 1. Foreign Assets native to sibling parachains are teleportable between the asset's native chain
///    and Asset Hub.
///  ----> `ForeignAssetReserveData { reserve: "Asset's native chain", teleport: true }`
/// 2. Foreign assets native to Ethereum Ecosystem have Ethereum as trusted reserve.
///  ----> `ForeignAssetReserveData { reserve: "Ethereum", teleport: false }`
/// 3. Foreign assets native to Rococo Ecosystem have Asset Hub Rococo as trusted reserve.
///  ----> `ForeignAssetReserveData { reserve: "Asset Hub Rococo", teleport: false }`
pub struct AssetHubWestendForeignAssetsReservesProvider;
impl ForeignAssetsReservesProvider for AssetHubWestendForeignAssetsReservesProvider {
	type ReserveData = ForeignAssetReserveData;
	fn reserves_for(asset_id: &Location) -> Vec<Self::ReserveData> {
		let reserves = if StartsWith::<RococoEcosystem>::contains(asset_id) {
			// rule 3: rococo asset, Asset Hub Rococo reserve, non teleportable
			vec![(AssetHubRococo::get(), false).into()]
		} else if StartsWith::<EthereumLocation>::contains(asset_id) {
			// rule 2: ethereum asset, ethereum reserve, non teleportable
			vec![(EthereumLocation::get(), false).into()]
		} else {
			match asset_id.unpack() {
				(1, interior) => {
					match interior.first() {
						Some(Junction::Parachain(sibling_para_id))
							if sibling_para_id.ne(&ASSET_HUB_ID) =>
						{
							// rule 1: sibling parachain asset, sibling parachain reserve,
							// teleportable
							vec![ForeignAssetReserveData {
								reserve: Location::new(1, Junction::Parachain(*sibling_para_id)),
								teleportable: true,
							}]
						},
						_ => vec![],
					}
				},
				_ => vec![],
			}
		};
		if reserves.is_empty() {
			tracing::error!(
				target: "runtime::AssetHubWestendForeignAssetsReservesProvider::reserves_for",
				id = ?asset_id, "unexpected asset",
			);
		}
		reserves
	}

	#[cfg(feature = "try-runtime")]
	fn check_reserves_for(asset_id: &Location, reserves: Vec<Self::ReserveData>) -> bool {
		if StartsWith::<RococoEcosystem>::contains(asset_id) {
			let expected =
				ForeignAssetReserveData { reserve: AssetHubRococo::get(), teleportable: false };
			// rule 3: rococo asset
			reserves.len() == 1 && expected.eq(reserves.get(0).unwrap())
		} else if StartsWith::<EthereumLocation>::contains(asset_id) {
			let expected =
				ForeignAssetReserveData { reserve: EthereumLocation::get(), teleportable: false };
			// rule 2: ethereum asset
			reserves.len() == 1 && expected.eq(reserves.get(0).unwrap())
		} else {
			match asset_id.unpack() {
				(1, interior) => {
					match interior.first() {
						Some(Junction::Parachain(sibling_para_id))
							if sibling_para_id.ne(&ASSET_HUB_ID) =>
						{
							let expected = ForeignAssetReserveData {
								reserve: Location::new(1, Junction::Parachain(*sibling_para_id)),
								teleportable: true,
							};
							// rule 1: sibling parachain asset
							reserves.len() == 1 && expected.eq(reserves.get(0).unwrap())
						},
						// unexpected asset
						_ => false,
					}
				},
				// we have some junk assets registered on AHW with `GlobalConsensus(Polkadot)`
				(2, _) => reserves.is_empty(),
				// unexpected asset
				_ => false,
			}
		}
	}
}

/// Multi-block migration that removes empty `Balances::Holds` entries.
///
/// Older `pallet-balances` left an empty entry behind when an account's last hold was released.
pub struct RemoveEmptyHolds<T>(PhantomData<T>);

const LOG_TARGET: &str = "runtime::migrations::remove-empty-holds";

impl<T: pallet_balances::Config> SteppedMigration for RemoveEmptyHolds<T> {
	type Cursor = T::AccountId;
	type Identifier = MigrationId<18>;

	fn id() -> Self::Identifier {
		MigrationId { pallet_id: *b"remove-empty-holds", version_from: 0, version_to: 1 }
	}

	fn step(
		mut cursor: Option<Self::Cursor>,
		meter: &mut WeightMeter,
	) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
		type Holds<T> = pallet_balances::Holds<T>;
		// One key iteration, one value read and maybe one removal per entry.
		let max_entry = Holds::<T>::storage_info().first().and_then(|i| i.max_size).unwrap_or(0);
		let required = T::DbWeight::get()
			.reads_writes(2, 1)
			.saturating_add(Weight::from_parts(0, max_entry.into()));
		if !meter.can_consume(required) {
			return Err(SteppedMigrationError::InsufficientWeight { required });
		}

		let mut iter = match &cursor {
			Some(last) => Holds::<T>::iter_keys_from(Holds::<T>::hashed_key_for(last)),
			None => Holds::<T>::iter_keys(),
		};
		let (mut visited, mut removed) = (0u32, 0u32);
		while meter.try_consume(required).is_ok() {
			let Some(who) = iter.next() else {
				tracing::info!(target: LOG_TARGET, visited, removed, "last step, migration finished");
				return Ok(None);
			};
			visited += 1;
			if Holds::<T>::decode_len(&who) == Some(0) {
				Holds::<T>::remove(&who);
				removed += 1;
			}
			cursor = Some(who);
		}
		tracing::info!(target: LOG_TARGET, visited, removed, "step done");
		Ok(cursor)
	}

	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
		use alloc::collections::BTreeMap;
		use codec::Encode;
		let (mut total, mut empty) = (0u32, 0u32);
		let non_empty: BTreeMap<_, _> = pallet_balances::Holds::<T>::iter()
			.inspect(|(_, h)| {
				total += 1;
				empty += h.is_empty() as u32;
			})
			.filter(|(_, h)| !h.is_empty())
			.collect();
		tracing::info!(
			target: LOG_TARGET,
			total,
			empty,
			non_empty = non_empty.len(),
			"`Balances::Holds` entries before the migration"
		);
		Ok(non_empty.encode())
	}

	#[cfg(feature = "try-runtime")]
	fn post_upgrade(state: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		use alloc::collections::BTreeMap;
		use codec::Decode;
		let all: BTreeMap<_, _> = pallet_balances::Holds::<T>::iter().collect();
		let before = BTreeMap::decode(&mut &state[..]).map_err(|_| "cannot decode state")?;
		let empty = all.values().filter(|h| h.is_empty()).count();
		tracing::info!(
			target: LOG_TARGET,
			total = all.len(),
			empty,
			unchanged = all == before,
			"`Balances::Holds` entries after the migration"
		);
		frame_support::ensure!(empty == 0, "empty `Holds` entries left");
		frame_support::ensure!(all == before, "non-empty `Holds` entries changed");
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Runtime, RuntimeHoldReason};
	use frame_support::traits::tokens::IdAmount;
	use pallet_balances::Holds;
	use sp_runtime::AccountId32;

	#[test]
	fn remove_empty_holds_works() {
		sp_io::TestExternalities::default().execute_with(|| {
			type Migration = RemoveEmptyHolds<Runtime>;
			let acc = |i: u8| AccountId32::from([i; 32]);
			// 0..10 have an empty entry, 10 has a hold.
			(0..10)
				.map(acc)
				.for_each(|a| Holds::<Runtime>::insert(&a, Holds::<Runtime>::get(&a)));
			let reason = RuntimeHoldReason::Preimage(pallet_preimage::HoldReason::Preimage);
			let held = vec![IdAmount { id: reason, amount: 1 }].try_into().unwrap();
			Holds::<Runtime>::insert(acc(10), &held);

			let Err(SteppedMigrationError::InsufficientWeight { required }) =
				Migration::step(None, &mut WeightMeter::with_limit(Weight::zero()))
			else {
				panic!("expected `InsufficientWeight`");
			};

			// 11 entries at 3 per step.
			let mut cursor = None;
			let mut steps = 0;
			loop {
				let mut meter = WeightMeter::with_limit(required.saturating_mul(3));
				cursor = Migration::step(cursor, &mut meter).unwrap();
				steps += 1;
				if cursor.is_none() {
					break;
				}
			}
			assert_eq!(steps, 4);
			assert_eq!(Holds::<Runtime>::iter().collect::<Vec<_>>(), vec![(acc(10), held)]);
		});
	}
}
