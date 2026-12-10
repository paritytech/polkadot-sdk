// This file is part of Substrate.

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

//! # Multi-Block Migration v1
//!
//! This migrate the old `ContractInfoOf` storage to the new `AccountInfoOf`.
//!
//! v1 runs at storage version 0, where `AccountInfoOf` uses the `Identity` hasher. It writes its
//! rows under their `Identity` keys, and v5 moves them to their `Blake2_128Concat` keys with every
//! other row of `AccountInfoOf`.
//!
//! A runtime that lists v1 lists it before v4 and v5. v1 does not check the storage version: run
//! after v5, it leaves its rows under `Identity` keys, which the pallet does not read.
//!
//! v1 declares the storage items it reads and writes and their value types itself, in the layout
//! of storage version 0. It calls no code that reads the storage of this pallet.

extern crate alloc;

use super::PALLET_MIGRATIONS_ID;
use crate::{Config, H160, weights::WeightInfo};
use frame_support::{
	migrations::{MigrationId, SteppedMigration, SteppedMigrationError},
	pallet_prelude::PhantomData,
	weights::WeightMeter,
};

#[cfg(feature = "try-runtime")]
use alloc::collections::btree_map::BTreeMap;

#[cfg(feature = "try-runtime")]
use alloc::vec::Vec;

/// Module containing the old storage items.
mod old {
	use super::Config;
	use crate::{BalanceOf, H160, pallet::Pallet};
	use codec::{Decode, Encode};
	use frame_support::{
		BoundedVec, DebugNoBound, Identity, PartialEqNoBound, pallet_prelude::ConstU32,
		storage_alias,
	};
	use sp_core::H256;

	/// The contract info of a contract.
	#[derive(Encode, Decode, PartialEqNoBound, DebugNoBound)]
	pub struct ContractInfo<T: Config> {
		pub trie_id: BoundedVec<u8, ConstU32<128>>,
		pub code_hash: H256,
		pub storage_bytes: u32,
		pub storage_items: u32,
		pub storage_byte_deposit: BalanceOf<T>,
		pub storage_item_deposit: BalanceOf<T>,
		pub storage_base_deposit: BalanceOf<T>,
		pub immutable_data_len: u32,
	}

	#[storage_alias]
	/// The storage item that is being migrated from.
	pub type ContractInfoOf<T: Config> = StorageMap<Pallet<T>, Identity, H160, ContractInfo<T>>;
}

/// Module containing the new storage items, in the layout of storage version 0.
mod new {
	use super::{Config, old::ContractInfo};
	use crate::{H160, pallet::Pallet};
	use codec::{Decode, Encode};
	use frame_support::{DebugNoBound, Identity, PartialEqNoBound, storage_alias};

	/// The value of [`AccountInfoOf`].
	#[derive(Encode, Decode, PartialEqNoBound, DebugNoBound)]
	pub struct AccountInfo<T: Config> {
		pub account_type: AccountType<T>,
		pub dust: u32,
	}

	/// The kind of account a row of [`AccountInfoOf`] describes.
	#[derive(Encode, Decode, PartialEqNoBound, DebugNoBound)]
	pub enum AccountType<T: Config> {
		/// A contract.
		Contract(ContractInfo<T>),
		/// An EOA without delegation.
		EOA,
		/// An EOA delegated with EIP-7702.
		DelegatedEOA {
			delegate_target: Option<H160>,
			contract_info: ContractInfo<T>,
			payer: Option<T::AccountId>,
		},
	}

	#[storage_alias]
	/// The storage item that is being migrated to.
	pub type AccountInfoOf<T: Config> = StorageMap<Pallet<T>, Identity, H160, AccountInfo<T>>;
}

/// Migrates the items of the [`old::ContractInfoOf`] map into [`new::AccountInfoOf`].
pub struct Migration<T: Config>(PhantomData<T>);

impl<T: Config> SteppedMigration for Migration<T> {
	type Cursor = H160;
	type Identifier = MigrationId<17>;

	fn id() -> Self::Identifier {
		MigrationId { pallet_id: *PALLET_MIGRATIONS_ID, version_from: 0, version_to: 1 }
	}

	fn step(
		mut cursor: Option<Self::Cursor>,
		meter: &mut WeightMeter,
	) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
		let required = <T as Config>::WeightInfo::v1_migration_step();
		if meter.remaining().any_lt(required) {
			return Err(SteppedMigrationError::InsufficientWeight { required });
		}

		loop {
			if meter.try_consume(required).is_err() {
				break;
			}

			let iter = if let Some(last_key) = cursor {
				old::ContractInfoOf::<T>::iter_from(old::ContractInfoOf::<T>::hashed_key_for(
					last_key,
				))
			} else {
				old::ContractInfoOf::<T>::iter()
			};

			if let Some((last_key, value)) = iter.drain().next() {
				new::AccountInfoOf::<T>::insert(
					last_key,
					new::AccountInfo { account_type: new::AccountType::Contract(value), dust: 0 },
				);
				cursor = Some(last_key)
			} else {
				cursor = None;
				break;
			}
		}
		Ok(cursor)
	}

	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, frame_support::sp_runtime::TryRuntimeError> {
		use codec::Encode;

		Ok(old::ContractInfoOf::<T>::iter().collect::<BTreeMap<_, _>>().encode())
	}

	#[cfg(feature = "try-runtime")]
	fn post_upgrade(prev: Vec<u8>) -> Result<(), frame_support::sp_runtime::TryRuntimeError> {
		use codec::Decode;

		let prev_map = BTreeMap::<H160, old::ContractInfo<T>>::decode(&mut &prev[..])
			.expect("Failed to decode the previous storage state");

		assert_eq!(
			new::AccountInfoOf::<T>::iter().count(),
			prev_map.len(),
			"Migration failed: the number of items in the storage after the migration is not the same as before"
		);

		for (key, value) in prev_map {
			let new_value = new::AccountInfoOf::<T>::get(key).map(|info| info.account_type);
			assert_eq!(
				Some(new::AccountType::Contract(value)),
				new_value,
				"Migration failed: the value after the migration is not the same as before"
			);
		}

		Ok(())
	}
}

#[cfg(any(feature = "runtime-benchmarks", test))]
impl<T: Config> Migration<T> {
	/// Store a contract for `address` in the old `ContractInfoOf`, with a trie id of the largest
	/// length. Test/benchmark helper.
	pub fn insert_contract_before(address: H160) {
		let byte = address.0[0];
		old::ContractInfoOf::<T>::insert(
			address,
			old::ContractInfo::<T> {
				trie_id: frame_support::BoundedVec::truncate_from(alloc::vec![byte; 128]),
				code_hash: sp_core::H256::repeat_byte(byte),
				storage_bytes: 1,
				storage_items: 2,
				storage_byte_deposit: 3u32.into(),
				storage_item_deposit: 4u32.into(),
				storage_base_deposit: 5u32.into(),
				immutable_data_len: 6,
			},
		);
	}

	/// Whether the contract of `address` is gone from the old `ContractInfoOf` and is a contract
	/// row of `AccountInfoOf` under its `Identity` key. Test/benchmark helper.
	pub fn contract_is_migrated(address: H160) -> bool {
		!old::ContractInfoOf::<T>::contains_key(address) &&
			matches!(
				new::AccountInfoOf::<T>::get(address),
				Some(new::AccountInfo { account_type: new::AccountType::Contract(_), .. })
			)
	}
}

#[cfg(test)]
mod tests;
