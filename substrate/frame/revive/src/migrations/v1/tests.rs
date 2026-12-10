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

//! v1 on its own and followed by v5, which moves the rows v1 writes to their `Blake2_128Concat`
//! keys.

use super::{Migration, new, old};
use crate::{
	AccountInfo, H160,
	migrations::{UncheckedSteppedMigration, v5},
	tests::{ExtBuilder, Test},
};
use alloc::vec::Vec;
use codec::Encode;
use frame_support::{migrations::SteppedMigration, weights::WeightMeter};

/// The addresses of the contracts the tests migrate.
fn addresses() -> impl Iterator<Item = H160> {
	(1..=10u8).map(|i| H160::from([i; 20]))
}

/// Run v1 until it completes.
fn run_v1() {
	let mut cursor = None;
	while let Some(next) = Migration::<Test>::step(cursor, &mut WeightMeter::new()).unwrap() {
		cursor = Some(next);
	}
}

/// Run v5 until it completes.
fn run_v5() {
	let mut cursor = None;
	while let Some(next) =
		v5::Unchecked::<Test>::step(cursor, &mut WeightMeter::new()).expect("v5 completes")
	{
		cursor = Some(next);
	}
}

/// v1 moves every contract from the old `ContractInfoOf` into `AccountInfoOf` under its `Identity`
/// key, with no dust.
#[test]
fn migrate_to_v1() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		addresses().for_each(Migration::<Test>::insert_contract_before);
		let before: Vec<_> = old::ContractInfoOf::<Test>::iter().collect();

		run_v1();

		assert_eq!(old::ContractInfoOf::<Test>::iter().count(), 0);
		assert_eq!(new::AccountInfoOf::<Test>::iter().count(), before.len());
		for (address, contract_info) in before {
			assert_eq!(
				new::AccountInfoOf::<Test>::get(address),
				Some(new::AccountInfo {
					account_type: new::AccountType::Contract(contract_info),
					dust: 0,
				}),
			);
			assert!(!v5::Unchecked::<Test>::account_info_is_moved(address));
		}
	});
}

/// The rows v1 writes are in the layout before v5. v5 moves them, and the pallet reads them as the
/// same contracts.
#[test]
fn v5_moves_the_rows_v1_writes() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		addresses().for_each(Migration::<Test>::insert_contract_before);
		let before: Vec<_> = old::ContractInfoOf::<Test>::iter().collect();

		run_v1();
		assert!(addresses().all(|address| !v5::Unchecked::<Test>::account_info_is_moved(address)));
		run_v5();

		for (address, contract_info) in before {
			assert!(v5::Unchecked::<Test>::account_info_is_moved(address));
			assert_eq!(
				AccountInfo::<Test>::load_contract(&address).map(|info| info.encode()),
				Some(contract_info.encode()),
			);
			assert!(AccountInfo::<Test>::is_contract(&address));
		}
	});
}

/// v1 replaces a row of `AccountInfoOf` that already exists for the address of a contract it
/// migrates. The address then has one row, which v5 moves.
#[test]
fn v1_replaces_an_existing_row_of_the_same_address() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let address = H160::from([1; 20]);
		new::AccountInfoOf::<Test>::insert(
			address,
			new::AccountInfo { account_type: new::AccountType::EOA, dust: 0 },
		);
		Migration::<Test>::insert_contract_before(address);
		let contract_info = old::ContractInfoOf::<Test>::get(address).unwrap();

		run_v1();

		assert!(Migration::<Test>::contract_is_migrated(address));
		assert_eq!(new::AccountInfoOf::<Test>::iter_keys().collect::<Vec<_>>(), [address]);

		run_v5();

		assert!(v5::Unchecked::<Test>::account_info_is_moved(address));
		assert_eq!(
			AccountInfo::<Test>::load_contract(&address).map(|info| info.encode()),
			Some(contract_info.encode()),
		);
	});
}
