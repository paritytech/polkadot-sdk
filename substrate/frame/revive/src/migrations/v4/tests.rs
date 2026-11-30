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

use super::*;
use crate::{
	FreezeReason,
	tests::{Assets, AssetsFreezer, AssetsHolder, ExtBuilder, PGasAssetId, RuntimeOrigin, Test},
};
use frame_support::{
	assert_ok,
	traits::fungible::{Inspect as _, InspectHold as _, Mutate as _, MutateHold as _},
	weights::Weight,
};
use layout::AccountInfo;
use sp_runtime::AccountId32;

type V4 = Unchecked<Test>;

/// Run v5 to completion, as a chain does after v4, so that the pallet's live code finds the
/// rows v4 left.
fn run_v5_to_completion() {
	use crate::migrations::v5;

	let mut cursor = None;
	while let Some(next) =
		v5::Unchecked::<Test>::step(cursor, &mut WeightMeter::new()).expect("v5 completes")
	{
		cursor = Some(next);
	}
}

fn seed_code_upload(hash: H256, owner: AccountId32, deposit: u128) {
	let pallet_account = Pallet::<Test>::account_id();
	let ed = <Test as Config>::Currency::minimum_balance();
	<Test as Config>::Currency::mint_into(&pallet_account, ed).unwrap();
	<Test as Config>::Currency::mint_into(&pallet_account, deposit).unwrap();
	<Test as Config>::Currency::hold(
		&HoldReason::CodeUploadDepositReserve.into(),
		&pallet_account,
		deposit,
	)
	.unwrap();
	V4::insert_code_info(hash, owner, deposit);
}

fn seed_contract(address: H160, code_hash: H256, storage_deposit: u128) {
	let contract_account = <Test as Config>::AddressMapper::to_account_id(&address);
	V4::insert_contract(address, code_hash);

	let ed = <Test as Config>::Currency::minimum_balance();
	<Test as Config>::Currency::mint_into(&contract_account, ed).unwrap();
	<Test as Config>::Currency::mint_into(&contract_account, storage_deposit).unwrap();
	<Test as Config>::Currency::hold(
		&HoldReason::StorageDepositReserve.into(),
		&contract_account,
		storage_deposit,
	)
	.unwrap();
}

/// Seeds the pallet account as a chain that enabled `PGasDeposit` before v4 leaves it: code
/// paid in native before the switch (no row), in native after it (row), and in PGAS after it
/// (no row, held in PGAS).
fn seed_code_uploads_paid_in_both(
	legacy_owner: &AccountId32,
	native_owner: &AccountId32,
	pgas_owner: &AccountId32,
) {
	use frame_support::traits::tokens::fungibles::{Inspect as _, Mutate as _, MutateHold as _};

	let pallet_account = Pallet::<Test>::account_id();
	seed_code_upload(H256::repeat_byte(0xAA), legacy_owner.clone(), 1_000);
	seed_code_upload(H256::repeat_byte(0xAB), native_owner.clone(), 500);
	NativeDepositOf::<Test>::insert(&pallet_account, native_owner, 500);

	let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
	Assets::mint_into(PGasAssetId::get(), &pallet_account, pgas_ed + 400).unwrap();
	AssetsHolder::hold(
		PGasAssetId::get(),
		&HoldReason::CodeUploadDepositReserve.into(),
		&pallet_account,
		400,
	)
	.unwrap();
	V4::insert_code_info(H256::repeat_byte(0xBB), pgas_owner.clone(), 400);
}

/// `CodeInfoOf` cannot tell code paid in PGAS from code paid in native before the switch, so
/// rebuilding the rows would credit PGAS-paid code as native. Instead v4 keeps the existing
/// rows and swaps the unrecorded native to PGAS, and every owner can remove their code.
#[test]
fn phase_one_swaps_unrecorded_code_deposits_when_some_were_paid_in_pgas() {
	use frame_support::traits::tokens::fungibles::InspectHold;

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let legacy_owner = AccountId32::new([1; 32]);
		let native_owner = AccountId32::new([2; 32]);
		let pgas_owner = AccountId32::new([3; 32]);
		for owner in [&legacy_owner, &native_owner, &pgas_owner] {
			<Test as Config>::Currency::set_balance(owner, 1_000_000);
		}
		seed_code_uploads_paid_in_both(&legacy_owner, &native_owner, &pgas_owner);

		V4::run_to_completion();

		let reason = HoldReason::CodeUploadDepositReserve;
		assert_eq!(NativeDepositOf::<Test>::iter_prefix(&pallet_account).count(), 1);
		assert_eq!(NativeDepositOf::<Test>::get(&pallet_account, &native_owner), 500);
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account),
			500,
		);
		assert_eq!(
			AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &pallet_account),
			1_400,
		);
		run_v5_to_completion();

		// Every owner can remove their code; the native owner is refunded in native.
		let free_before = <Test as Config>::Currency::balance(&native_owner);
		for (owner, hash) in [
			(&legacy_owner, H256::repeat_byte(0xAA)),
			(&pgas_owner, H256::repeat_byte(0xBB)),
			(&native_owner, H256::repeat_byte(0xAB)),
		] {
			assert_ok!(Pallet::<Test>::remove_code(RuntimeOrigin::signed(owner.clone()), hash));
		}
		assert_eq!(<Test as Config>::Currency::balance(&native_owner), free_before + 500);
		assert_eq!(<Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account), 0,);
		assert_eq!(
			AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &pallet_account),
			0,
		);
	});
}

/// Run with the minimum weight per block, phase 1 resumes from its cursor and still credits
/// each code deposit once.
#[test]
fn phase_one_resumes_across_blocks() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owner_a = AccountId32::new([1; 32]);
		let owner_b = AccountId32::new([2; 32]);
		seed_code_upload(H256::repeat_byte(0xAA), owner_a.clone(), 1_000);
		seed_code_upload(H256::repeat_byte(0xAB), owner_a.clone(), 500);
		seed_code_upload(H256::repeat_byte(0xBB), owner_b.clone(), 2_000);

		let required = match V4::step(None, &mut WeightMeter::with_limit(Weight::zero())) {
			Err(SteppedMigrationError::InsufficientWeight { required }) => required,
			other => panic!("expected InsufficientWeight, got {other:?}"),
		};
		let mut cursor = None;
		let mut blocks = 0;
		loop {
			blocks += 1;
			let mut meter = WeightMeter::with_limit(required);
			match V4::step(cursor, &mut meter).unwrap() {
				Some(next) => cursor = Some(next),
				None => break,
			}
		}

		assert!(blocks > 1, "the migration should span several blocks");
		assert_eq!(NativeDepositOf::<Test>::get(&pallet_account, &owner_a), 1_500);
		assert_eq!(NativeDepositOf::<Test>::get(&pallet_account, &owner_b), 2_000);
	});
}

/// If the PGAS mint fails (here: the PGAS asset is not registered), the native hold must stay
/// in place. Phase 2 only logs the error, so a partial swap would be committed.
#[test]
fn migrate_native_to_pgas_keeps_native_hold_when_pgas_mint_fails() {
	use crate::{PGasDeposit, tests::PGasRefundPercent};
	use frame_support::traits::ConstU32;

	type UnregisteredPGas =
		PGasDeposit<Test, Assets, AssetsHolder, AssetsFreezer, ConstU32<999>, PGasRefundPercent>;

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let address = H160::repeat_byte(0x10);
		seed_contract(address, H256::repeat_byte(0xCC), 700);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		let total_issuance = <Test as Config>::Currency::total_issuance();

		assert!(
			<UnregisteredPGas as Deposit<Test>>::migrate_native_to_pgas(
				HoldReason::StorageDepositReserve,
				&contract,
				700,
			)
			.is_err()
		);

		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(
				&HoldReason::StorageDepositReserve.into(),
				&contract,
			),
			700,
		);
		assert_eq!(<Test as Config>::Currency::total_issuance(), total_issuance);
	});
}

/// On a registered PGAS asset the ED is minted and frozen before the native burn. If the burn
/// then fails, the ED mint and freeze must roll back with it.
#[test]
fn migrate_native_to_pgas_rolls_back_ed_when_native_burn_fails() {
	use frame_support::traits::tokens::fungibles::{Inspect, InspectFreeze};

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let address = H160::repeat_byte(0x10);
		seed_contract(address, H256::repeat_byte(0xCC), 500);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		let total_issuance = <Test as Config>::Currency::total_issuance();
		let pgas_issuance = Assets::total_issuance(PGasAssetId::get());
		assert!(Assets::minimum_balance(PGasAssetId::get()) > 0);

		assert!(
			<<Test as Config>::Deposit as Deposit<Test>>::migrate_native_to_pgas(
				HoldReason::StorageDepositReserve,
				&contract,
				700,
			)
			.is_err()
		);

		assert_eq!(Assets::balance(PGasAssetId::get(), &contract), 0);
		assert_eq!(
			AssetsFreezer::balance_frozen(
				PGasAssetId::get(),
				&FreezeReason::PGasMinBalance.into(),
				&contract,
			),
			0,
		);
		assert_eq!(Assets::total_issuance(PGasAssetId::get()), pgas_issuance);
		assert_eq!(<Test as Config>::Currency::total_issuance(), total_issuance);
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(
				&HoldReason::StorageDepositReserve.into(),
				&contract,
			),
			500,
		);
	});
}

/// Without the PGAS asset every swap rolls back and is logged: v4 completes, and every contract
/// keeps its native storage deposit with no currency burned. `pre_upgrade` rejects this state.
#[test]
fn phase_two_without_pgas_asset_completes_and_keeps_native_deposits() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		pallet_assets::Asset::<Test>::remove(PGasAssetId::get());

		let owner = AccountId32::new([1; 32]);
		let hash = H256::repeat_byte(0xCC);
		seed_code_upload(hash, owner, 0);
		let c1 = H160::repeat_byte(0x10);
		let c2 = H160::repeat_byte(0x20);
		seed_contract(c1, hash, 700);
		seed_contract(c2, hash, 1_300);
		let total_issuance = <Test as Config>::Currency::total_issuance();

		let mut cursor = None;
		let result = loop {
			match V4::step(cursor.clone(), &mut WeightMeter::new()) {
				Ok(Some(next)) => cursor = Some(next),
				other => break other,
			}
		};
		assert_eq!(result, Ok(None));

		for (address, deposit) in [(c1, 700), (c2, 1_300)] {
			let contract = <Test as Config>::AddressMapper::to_account_id(&address);
			assert_eq!(
				<Test as Config>::Currency::balance_on_hold(
					&HoldReason::StorageDepositReserve.into(),
					&contract,
				),
				deposit,
			);
		}
		assert_eq!(<Test as Config>::Currency::total_issuance(), total_issuance);
	});
}

/// An account that holds a deposit: the pallet account for code, a contract or a delegated
/// account.
#[derive(Clone, Copy, Debug)]
enum Holder {
	Code,
	Contract,
	Delegated,
}

/// How a holder's deposit was paid before v4 runs. Every history has native paid before the
/// switch (`LEGACY`, no row); some add native paid after it (`NATIVE`, a row for `payer`) or
/// PGAS paid after it (`PGAS`).
#[derive(Clone, Copy, Debug)]
struct History {
	native_after: bool,
	pgas_after: bool,
}

const LEGACY: u128 = 1_000;
const NATIVE: u128 = 500;
const PGAS: u128 = 400;

/// Seeds `holder` with `history` and returns its account and hold reason.
fn seed_holder(
	holder: Holder,
	history: History,
	legacy: &AccountId32,
	payer: &AccountId32,
	pgas_payer: &AccountId32,
) -> (AccountId32, HoldReason) {
	use frame_support::traits::tokens::fungibles::{Inspect as _, Mutate as _, MutateHold as _};

	let native = LEGACY + if history.native_after { NATIVE } else { 0 };
	let (account, reason) = match holder {
		Holder::Code => {
			seed_code_upload(H256::repeat_byte(0xAA), legacy.clone(), LEGACY);
			if history.native_after {
				seed_code_upload(H256::repeat_byte(0xAB), payer.clone(), NATIVE);
			}
			(Pallet::<Test>::account_id(), HoldReason::CodeUploadDepositReserve)
		},
		Holder::Contract => {
			let address = H160::repeat_byte(0x10);
			seed_contract(address, H256::repeat_byte(0xCC), native);
			(
				<Test as Config>::AddressMapper::to_account_id(&address),
				HoldReason::StorageDepositReserve,
			)
		},
		Holder::Delegated => {
			let address = H160::repeat_byte(0x30);
			AccountInfoOf::<Test>::insert(
				address,
				AccountInfo::<Test> {
					account_type: AccountType::DelegatedEOA {
						delegate_target: Some(H160::repeat_byte(0x31)),
						contract_info: V4::empty_contract_info(H256::zero()),
						payer: Some(legacy.clone()),
					},
					dust: 0,
				},
			);
			let account = <Test as Config>::AddressMapper::to_account_id(&address);
			let ed = <Test as Config>::Currency::minimum_balance();
			<Test as Config>::Currency::mint_into(&account, ed + native).unwrap();
			<Test as Config>::Currency::hold(
				&HoldReason::StorageDepositReserve.into(),
				&account,
				native,
			)
			.unwrap();
			(account, HoldReason::StorageDepositReserve)
		},
	};
	if history.native_after {
		NativeDepositOf::<Test>::insert(&account, payer, NATIVE);
	}
	if history.pgas_after {
		let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
		Assets::mint_into(PGasAssetId::get(), &account, pgas_ed + PGAS).unwrap();
		AssetsHolder::hold(PGasAssetId::get(), &reason.into(), &account, PGAS).unwrap();
		if matches!(holder, Holder::Code) {
			V4::insert_code_info(H256::repeat_byte(0xBB), pgas_payer.clone(), PGAS);
		}
	}
	(account, reason)
}

/// v4 leaves every holder, whatever its history, holding exactly the native its rows owe and
/// the same total, and every payer can then be refunded: native for a row, `RefundPercent` in
/// PGAS for anything else. The one exception is code on a chain that never enabled
/// `PGasDeposit` (no rows, no PGAS), whose rows are rebuilt from `CodeInfoOf` so uploaders
/// keep a native refund.
///
/// Refunds go through `Deposit::refund_on_hold`, which `remove_code`, contract termination and
/// clearing a delegation all use.
#[test]
fn reconcile_by_holder_and_history() {
	use crate::deposit_payment::Funds;
	use frame_support::traits::tokens::fungibles::{Inspect, InspectFreeze, InspectHold};

	let histories = [
		History { native_after: false, pgas_after: false },
		History { native_after: true, pgas_after: false },
		History { native_after: false, pgas_after: true },
		History { native_after: true, pgas_after: true },
	];
	for holder in [Holder::Code, Holder::Contract, Holder::Delegated] {
		for history in histories {
			let case = format!("{holder:?} {history:?}");
			ExtBuilder::default().genesis_config(None).build().execute_with(|| {
				let legacy = AccountId32::new([1; 32]);
				let payer = AccountId32::new([2; 32]);
				let pgas_payer = AccountId32::new([3; 32]);
				for who in [&legacy, &payer, &pgas_payer] {
					<Test as Config>::Currency::set_balance(who, 1_000_000);
				}
				let (account, reason) = seed_holder(holder, history, &legacy, &payer, &pgas_payer);
				let native_hold =
					|| <Test as Config>::Currency::balance_on_hold(&reason.into(), &account);
				let pgas_hold =
					|| AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &account);
				let total = native_hold() + pgas_hold();
				let issuance = <Test as Config>::Currency::total_issuance();

				V4::run_to_completion();

				// Only code on a chain that never enabled `PGasDeposit` is rebuilt.
				let rebuilt =
					matches!(holder, Holder::Code) && !history.native_after && !history.pgas_after;
				let native = if history.native_after { NATIVE } else { 0 };
				let swapped = if rebuilt { 0 } else { LEGACY };
				assert_eq!(native_hold() + pgas_hold(), total, "{case}: total changed");
				assert_eq!(native_hold(), native + LEGACY - swapped, "{case}: native hold");
				assert_eq!(V4::recorded_native(&account), native_hold(), "{case}: rows");
				assert_eq!(
					issuance - <Test as Config>::Currency::total_issuance(),
					swapped,
					"{case}: native burned",
				);
				// A reconciled holder gets the frozen PGAS ED its PGAS hold needs.
				let frozen = AssetsFreezer::balance_frozen(
					PGasAssetId::get(),
					&FreezeReason::PGasMinBalance.into(),
					&account,
				);
				let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
				assert_eq!(frozen, if rebuilt { 0 } else { pgas_ed }, "{case}: frozen ED");
				run_v5_to_completion();

				// Refund every payer.
				let refund = |who: &AccountId32, amount: u128| {
					let native = <Test as Config>::Currency::balance(who);
					let pgas = Assets::balance(PGasAssetId::get(), who);
					assert_ok!(<Test as Config>::Deposit::refund_on_hold(
						reason,
						&account,
						Funds::Balance(who),
						amount,
					));
					(
						<Test as Config>::Currency::balance(who) - native,
						Assets::balance(PGasAssetId::get(), who) - pgas,
					)
				};
				if history.native_after {
					assert_eq!(refund(&payer, NATIVE), (NATIVE, 0), "{case}: row payer");
				}
				let legacy_refund = if rebuilt { (LEGACY, 0) } else { (0, LEGACY / 10) };
				assert_eq!(refund(&legacy, LEGACY), legacy_refund, "{case}: legacy payer");
				if history.pgas_after {
					assert_eq!(refund(&pgas_payer, PGAS), (0, PGAS / 10), "{case}: PGAS payer");
				}
				assert_eq!(native_hold() + pgas_hold(), 0, "{case}: hold left over");
			});
		}
	}
}

/// Runs v4 with `limit` per block until it completes and returns the number of blocks and
/// whether any block ended with a cursor for which `in_rows` holds. A block that does not
/// complete the migration must end only because the next iteration does not fit.
fn run_with_limit(limit: Weight, in_rows: impl Fn(&CursorOf<Test>) -> bool) -> (u32, bool) {
	let mut cursor = None;
	let (mut blocks, mut seen_rows) = (0, false);
	loop {
		blocks += 1;
		let mut meter = WeightMeter::with_limit(limit);
		let next = V4::step(cursor, &mut meter).unwrap();
		match next {
			Some(next) => {
				assert!(
					!meter.can_consume(V4::iteration_weight(&Some(next.clone()))),
					"block {blocks} ended with room for the next iteration",
				);
				seen_rows |= in_rows(&next);
				cursor = Some(next);
			},
			None => return (blocks, seen_rows),
		}
	}
}

/// A contract with many payers has a row per payer. They are summed across blocks, so no
/// block reads more rows than its weight pays for, and the swap still leaves exactly the
/// recorded native.
#[test]
fn phase_two_sums_many_payers_across_blocks() {
	use crate::deposit_payment::Funds;
	use frame_support::traits::tokens::fungibles::InspectHold;

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let owner = AccountId32::new([1; 32]);
		let hash = H256::repeat_byte(0xCC);
		seed_code_upload(hash, owner, 0);

		let address = H160::repeat_byte(0x10);
		seed_contract(address, hash, 1_000);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		let payers = 40u8;
		for i in 0..payers {
			NativeDepositOf::<Test>::insert(&contract, AccountId32::new([i + 10; 32]), 5);
		}

		let required = match V4::step(None, &mut WeightMeter::with_limit(Weight::zero())) {
			Err(SteppedMigrationError::InsufficientWeight { required }) => required,
			other => panic!("expected InsufficientWeight, got {other:?}"),
		};
		let (blocks, seen_rows) =
			run_with_limit(required, |c| matches!(c, Cursor::ContractRows(..)));

		assert!(seen_rows, "the contract's rows should span several steps");
		assert!(blocks > 1, "the migration should span several blocks");
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(
				&HoldReason::StorageDepositReserve.into(),
				&contract,
			),
			u128::from(payers) * 5,
		);
		assert_eq!(
			AssetsHolder::balance_on_hold(
				PGasAssetId::get(),
				&HoldReason::StorageDepositReserve.into(),
				&contract,
			),
			1_000 - u128::from(payers) * 5,
		);
		run_v5_to_completion();
		// Every recorded payer can still be refunded in native.
		let payer = AccountId32::new([10; 32]);
		let free_before = <Test as Config>::Currency::balance(&payer);
		assert_ok!(<Test as Config>::Deposit::refund_on_hold(
			HoldReason::StorageDepositReserve,
			&contract,
			Funds::Balance(&payer),
			5,
		));
		assert_eq!(<Test as Config>::Currency::balance(&payer), free_before + 5);
	});
}

/// The same for the pallet account, which has a row per code uploader.
#[test]
fn phase_one_sums_many_uploaders_across_blocks() {
	use frame_support::traits::tokens::fungibles::InspectHold;

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owners = [AccountId32::new([1; 32]), AccountId32::new([2; 32])];
		seed_code_uploads_paid_in_both(&owners[0], &owners[1], &AccountId32::new([3; 32]));
		let uploaders = 30u8;
		for i in 0..uploaders {
			NativeDepositOf::<Test>::insert(&pallet_account, AccountId32::new([i + 10; 32]), 2);
		}
		let owed = 500 + u128::from(uploaders) * 2;

		let required = match V4::step(None, &mut WeightMeter::with_limit(Weight::zero())) {
			Err(SteppedMigrationError::InsufficientWeight { required }) => required,
			other => panic!("expected InsufficientWeight, got {other:?}"),
		};
		let (blocks, seen_rows) = run_with_limit(required, |c| matches!(c, Cursor::CodeRows(_)));

		assert!(seen_rows, "the pallet account's rows should span several steps");
		assert!(blocks > 1, "the migration should span several blocks");
		let reason = HoldReason::CodeUploadDepositReserve;
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account),
			owed,
		);
		assert_eq!(
			AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &pallet_account),
			1_900 - owed,
		);
	});
}

/// With room for more than the minimum, a step reads several rows and the migration needs
/// fewer blocks, still within the limit.
#[test]
fn phase_two_reads_more_rows_per_block_when_the_meter_allows() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let hash = H256::repeat_byte(0xCC);
		seed_code_upload(hash, AccountId32::new([1; 32]), 0);
		let address = H160::repeat_byte(0x10);
		seed_contract(address, hash, 1_000);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		for i in 0..40u8 {
			NativeDepositOf::<Test>::insert(&contract, AccountId32::new([i + 10; 32]), 5);
		}

		let required = match V4::step(None, &mut WeightMeter::with_limit(Weight::zero())) {
			Err(SteppedMigrationError::InsufficientWeight { required }) => required,
			other => panic!("expected InsufficientWeight, got {other:?}"),
		};
		let roomy = required.saturating_add(
			<<Test as Config>::WeightInfo as WeightInfo>::v4_row_step().saturating_mul(20),
		);
		let (blocks, _) = run_with_limit(roomy, |_| false);
		assert!(blocks < 40, "{blocks} blocks for 40 rows with room for 20 extra per block");
	});
}

#[test]
fn phase_three_rewrites_legacy_deletion_queue_entries() {
	use crate::{DeletionQueueCounter, storage::DeletionQueueManager};

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let trie_a: TrieId = vec![0xAA; 16].try_into().unwrap();
		let trie_b: TrieId = vec![0xBB; 24].try_into().unwrap();
		old::DeletionQueue::<Test>::insert(0u32, trie_a.clone());
		old::DeletionQueue::<Test>::insert(1u32, trie_b.clone());
		let mut q = DeletionQueueManager::<Test>::from_test_values(2, 0);
		DeletionQueueCounter::<Test>::set(q.clone());
		let _ = &mut q;

		V4::run_to_completion();

		let zero = AccountId32::new([0u8; 32]);
		assert_eq!(
			DeletionQueue::<Test>::get(0u32),
			Some(DeletionQueueItem::<Test>::new(trie_a, zero.clone())),
		);
		assert_eq!(
			DeletionQueue::<Test>::get(1u32),
			Some(DeletionQueueItem::<Test>::new(trie_b, zero)),
		);
	});
}

/// A contract terminated after the runtime upgrade but before v4 queues a new-format item
/// naming its account. Phase 3 must keep that account, or the contract's `NativeDepositOf`
/// rows are never cleared and its address can never be instantiated again.
#[test]
fn phase_three_keeps_new_format_deletion_queue_entries() {
	use crate::{DeletionQueueCounter, storage::DeletionQueueManager};

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let legacy: TrieId = vec![0xAA; 16].try_into().unwrap();
		let fresh: TrieId = vec![0xBB; 24].try_into().unwrap();
		let contract = AccountId32::new([7; 32]);
		let fresh_item = || DeletionQueueItem::<Test>::new(fresh.clone(), contract.clone());
		old::DeletionQueue::<Test>::insert(0u32, legacy.clone());
		DeletionQueue::<Test>::insert(1u32, fresh_item());
		NativeDepositOf::<Test>::insert(&contract, AccountId32::new([8; 32]), 100);
		DeletionQueueCounter::<Test>::set(DeletionQueueManager::<Test>::from_test_values(2, 0));

		V4::run_to_completion();

		assert_eq!(
			DeletionQueue::<Test>::get(0u32),
			Some(DeletionQueueItem::<Test>::new(legacy, AccountId32::new([0u8; 32]))),
		);
		assert_eq!(DeletionQueue::<Test>::get(1u32), Some(fresh_item()));
		assert!(NativeDepositOf::<Test>::iter_prefix(&contract).next().is_some());
	});
}

#[test]
fn eoa_accounts_are_skipped() {
	use crate::test_utils::{ALICE, ALICE_ADDR, BOB, BOB_ADDR};
	use frame_support::traits::tokens::fungibles::InspectHold;

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let _ = <Test as Config>::Currency::mint_into(&ALICE, Pallet::<Test>::min_balance());
		let _ = <Test as Config>::Currency::mint_into(&BOB, Pallet::<Test>::min_balance());
		AccountInfoOf::<Test>::insert(
			ALICE_ADDR,
			AccountInfo::<Test> { account_type: AccountType::EOA, dust: 0 },
		);

		let owner = AccountId32::new([1; 32]);
		let hash = H256::repeat_byte(0xDD);
		seed_code_upload(hash, owner.clone(), 0);
		seed_contract(BOB_ADDR, hash, 400);

		V4::run_to_completion();

		assert_eq!(
			AssetsHolder::balance_on_hold(
				PGasAssetId::get(),
				&HoldReason::StorageDepositReserve.into(),
				&BOB,
			),
			400,
		);
	});
}

/// `pre_upgrade` and `post_upgrade` pass on a chain that enabled `PGasDeposit` before v4, and
/// `post_upgrade` rejects a pallet-account row that was not there before and rows on an
/// account v4 did not visit.
#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_checks_pass_on_late_switch_and_catch_extra_row() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owner = AccountId32::new([1; 32]);
		let payer = AccountId32::new([2; 32]);

		// Code uploaded before and after the switch; the latter already has its row.
		let hash = H256::repeat_byte(0xAA);
		seed_code_upload(hash, owner.clone(), 1_000);
		seed_code_upload(H256::repeat_byte(0xAB), owner.clone(), 500);
		NativeDepositOf::<Test>::insert(&pallet_account, &owner, 500);
		// A contract whose deposit was partly paid in native after the switch.
		let address = H160::repeat_byte(0x10);
		seed_contract(address, hash, 700);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		NativeDepositOf::<Test>::insert(&contract, &payer, 300);
		// A legacy queue slot and one queued in the new format after the switch.
		let legacy: TrieId = vec![0xAA; 16].try_into().unwrap();
		old::DeletionQueue::<Test>::insert(0u32, legacy);
		DeletionQueue::<Test>::insert(
			1u32,
			DeletionQueueItem::<Test>::new(
				vec![0xBB; 24].try_into().unwrap(),
				AccountId32::new([7; 32]),
			),
		);

		let state = V4::pre_upgrade().unwrap();
		V4::run_to_completion();
		assert_ok!(V4::post_upgrade(state.clone()));

		let extra = AccountId32::new([3; 32]);
		NativeDepositOf::<Test>::insert(&pallet_account, &extra, 100);
		assert_eq!(
			V4::post_upgrade(state.clone()),
			Err("v4: pallet-account NativeDepositOf row left without code".into()),
		);
		NativeDepositOf::<Test>::remove(&pallet_account, &extra);

		// Rows on an account that is neither visited nor queued for deletion.
		NativeDepositOf::<Test>::insert(AccountId32::new([9; 32]), &payer, 100);
		assert_eq!(
			V4::post_upgrade(state),
			Err("v4: NativeDepositOf rows on an account v4 did not visit".into()),
		);
	});
}

/// `pre_upgrade` and `post_upgrade` pass when the pallet account already holds PGAS code
/// deposits, and `post_upgrade` rejects native code deposits beyond what the rows owe.
#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_checks_pass_with_pgas_code_deposits_and_catch_extra_native() {
	use frame_support::traits::tokens::{Fortitude, Precision, fungibles::MutateHold as _};

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		seed_code_uploads_paid_in_both(
			&AccountId32::new([1; 32]),
			&AccountId32::new([2; 32]),
			&AccountId32::new([3; 32]),
		);

		let state = V4::pre_upgrade().unwrap();
		V4::run_to_completion();
		assert_ok!(V4::post_upgrade(state.clone()));

		// Turn 100 of the PGAS hold back into native, as a skipped swap would leave it: the
		// total is unchanged, but the native hold is more than the rows owe.
		let reason = HoldReason::CodeUploadDepositReserve;
		AssetsHolder::burn_held(
			PGasAssetId::get(),
			&reason.into(),
			&pallet_account,
			100,
			Precision::Exact,
			Fortitude::Polite,
		)
		.unwrap();
		<Test as Config>::Currency::mint_into(&pallet_account, 100).unwrap();
		<Test as Config>::Currency::hold(&reason.into(), &pallet_account, 100).unwrap();
		assert_eq!(
			V4::post_upgrade(state),
			Err("v4: pallet account native code deposits do not match its rows".into()),
		);
	});
}
