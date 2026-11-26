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

//! v4 against fixed encoded bytes.
//!
//! Each test writes the entries v4 starts from as raw bytes under raw keys, runs v4, and compares
//! the raw bytes it leaves with fixed expected bytes. The bytes are in the layouts v4 starts from,
//! for the `Test` runtime, whose pallet is named `Contracts`. Every fixed value also has to decode
//! through v4's copy of its type with no byte left over and encode back to the same bytes, so a
//! copy that misses a field fails even where v4 only reads the value.

use super::{TrieId, Unchecked, layout};
use crate::{
	Config, HoldReason, Pallet,
	address::AddressMapper,
	tests::{AssetsHolder, ExtBuilder, PGasAssetId, Test},
};
use codec::{Decode, DecodeAll, Encode};
use frame_support::{
	storage::unhashed,
	traits::{
		fungible::{Inspect, InspectHold, Mutate, MutateHold},
		tokens::fungibles::InspectHold as _,
	},
};
use hex_literal::hex;
use sp_core::H160;
use sp_runtime::AccountId32;

/// `twox128("Contracts") ++ twox128("CodeInfoOf")`.
const CODE_INFO_OF: [u8; 32] =
	hex!("4342193e496fab7ec59d615ed0dc5530" "08362995834169885de7f4fd67196e67");

/// `twox128("Contracts") ++ twox128("AccountInfoOf")`.
const ACCOUNT_INFO_OF: [u8; 32] =
	hex!("4342193e496fab7ec59d615ed0dc5530" "ae37ff0591fdbbcd9c2406df7147a9dc");

/// `twox128("Contracts") ++ twox128("NativeDepositOf")`.
const NATIVE_DEPOSIT_OF: [u8; 32] =
	hex!("4342193e496fab7ec59d615ed0dc5530" "64bf4d5b8dba9df44baa4afe25d75fe7");

/// `twox128("Contracts") ++ twox128("DeletionQueue")`.
const DELETION_QUEUE: [u8; 32] =
	hex!("4342193e496fab7ec59d615ed0dc5530" "29162111ad19ef145155ee552aef2d11");

/// The raw key `prefix ++ parts`.
fn key(prefix: &[u8], parts: &[&[u8]]) -> Vec<u8> {
	let mut key = prefix.to_vec();
	for part in parts {
		key.extend_from_slice(part);
	}
	key
}

/// Asserts that `bytes` decode as `V` with no byte left over and that the result encodes back to
/// `bytes`.
fn assert_round_trip<V: Decode + Encode>(bytes: &[u8]) {
	let value = V::decode_all(&mut &bytes[..]).expect("the copy decodes the fixed bytes");
	assert_eq!(value.encode(), bytes);
}

/// Puts `amount` on hold under `StorageDepositReserve` on the account of `address`, and returns
/// that account.
fn hold_storage_deposit(address: &H160, amount: u128) -> AccountId32 {
	let account = <Test as Config>::AddressMapper::to_account_id(address);
	let ed = <Test as Config>::Currency::minimum_balance();
	<Test as Config>::Currency::mint_into(&account, ed + amount).unwrap();
	<Test as Config>::Currency::hold(&HoldReason::StorageDepositReserve.into(), &account, amount)
		.unwrap();
	account
}

/// `(native, PGAS)` on hold under `StorageDepositReserve` on `account`.
fn storage_deposit(account: &AccountId32) -> (u128, u128) {
	let reason = HoldReason::StorageDepositReserve.into();
	(
		<Test as Config>::Currency::balance_on_hold(&reason, account),
		AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason, account),
	)
}

/// Phase 1 decodes a `CodeInfoOf` row and records the deposit of the code's owner in a
/// `NativeDepositOf` row of the pallet account.
#[test]
fn phase_one_reads_code_info_bytes_and_writes_native_deposit_bytes() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let code_info_key = key(&CODE_INFO_OF, &[&[0xAA; 32]]);
		let code_info = hex!(
			"0101010101010101010101010101010101010101010101010101010101010101"
			"a10f" "00" "00000000" "00" "00000000"
		);
		assert_round_trip::<layout::CodeInfo<Test>>(&code_info);
		unhashed::put_raw(&code_info_key, &code_info);

		Unchecked::<Test>::run_to_completion();

		let row_key = key(&NATIVE_DEPOSIT_OF, &[&Pallet::<Test>::account_id().encode(), &[1; 32]]);
		assert_eq!(
			unhashed::get_raw(&row_key),
			Some(hex!("e8030000000000000000000000000000").to_vec()),
		);
		assert_eq!(unhashed::get_raw(&code_info_key), Some(code_info.to_vec()));
	});
}

/// Phase 2 decodes an `AccountInfoOf` row of every account type and the `NativeDepositOf` rows of
/// a contract. It swaps the unrecorded native deposit of the contract and of the delegated account
/// to PGAS, leaves the externally owned account alone, and rewrites none of the rows.
#[test]
fn phase_two_reads_account_info_bytes_of_every_account_type() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let contract = H160::repeat_byte(0x10);
		let eoa = H160::repeat_byte(0x20);
		let delegated = H160::repeat_byte(0x30);
		let account_rows = [
			(
				contract,
				hex!(
					"00" "1001020304"
					"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
					"01000000" "02000000"
					"03000000000000000000000000000000"
					"04000000000000000000000000000000"
					"05000000000000000000000000000000"
					"06000000" "07000000"
				)
				.to_vec(),
			),
			(eoa, hex!("01" "08000000").to_vec()),
			(
				delegated,
				hex!(
					"02" "01" "3131313131313131313131313131313131313131"
					"1001020304"
					"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
					"01000000" "02000000"
					"03000000000000000000000000000000"
					"04000000000000000000000000000000"
					"05000000000000000000000000000000"
					"06000000"
					"01" "0303030303030303030303030303030303030303030303030303030303030303"
					"09000000"
				)
				.to_vec(),
			),
		];
		for (address, value) in &account_rows {
			assert_round_trip::<layout::AccountInfo<Test>>(value);
			unhashed::put_raw(&key(&ACCOUNT_INFO_OF, &[address.as_bytes()]), value);
		}
		let contract_account = hold_storage_deposit(&contract, 1_000);
		let eoa_account = hold_storage_deposit(&eoa, 500);
		let delegated_account = hold_storage_deposit(&delegated, 400);
		let row_key = key(&NATIVE_DEPOSIT_OF, &[&contract_account.encode(), &[2; 32]]);
		let row = hex!("2c010000000000000000000000000000");
		unhashed::put_raw(&row_key, &row);

		Unchecked::<Test>::run_to_completion();

		assert_eq!(storage_deposit(&contract_account), (300, 700));
		assert_eq!(storage_deposit(&eoa_account), (500, 0));
		assert_eq!(storage_deposit(&delegated_account), (0, 400));
		for (address, value) in account_rows {
			let row = unhashed::get_raw(&key(&ACCOUNT_INFO_OF, &[address.as_bytes()]));
			assert_eq!(row, Some(value), "{address:?}");
		}
		assert_eq!(unhashed::get_raw(&row_key), Some(row.to_vec()));
	});
}

/// Phase 3 appends the zero account to a legacy `DeletionQueue` slot and leaves a slot that is
/// already in the current layout alone.
#[test]
fn phase_three_rewrites_legacy_deletion_queue_bytes() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let legacy_key = key(&DELETION_QUEUE, &[&hex!("b4def25cfda6ef3a00000000")]);
		let current_key = key(&DELETION_QUEUE, &[&hex!("9eb2dcce60f37a2702000000")]);
		let legacy = hex!("10aaaaaaaa");
		let rewritten = hex!(
			"10aaaaaaaa" "0000000000000000000000000000000000000000000000000000000000000000"
		);
		let current = hex!(
			"08bbbb" "0707070707070707070707070707070707070707070707070707070707070707"
		);
		assert_round_trip::<TrieId>(&legacy);
		assert_round_trip::<layout::DeletionQueueItem<Test>>(&rewritten);
		assert_round_trip::<layout::DeletionQueueItem<Test>>(&current);
		unhashed::put_raw(&legacy_key, &legacy);
		unhashed::put_raw(&current_key, &current);

		Unchecked::<Test>::run_to_completion();

		assert_eq!(unhashed::get_raw(&legacy_key), Some(rewritten.to_vec()));
		assert_eq!(unhashed::get_raw(&current_key), Some(current.to_vec()));
	});
}
