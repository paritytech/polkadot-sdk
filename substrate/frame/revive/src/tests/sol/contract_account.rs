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

//! The account of a contract.
//!
//! The pallet keeps the account of every contract alive with a provider reference, so the
//! account needs no balance to exist. What the account costs is part of the base deposit of the
//! contract and is paid in the currency that pays the deposit. The existential deposit (ED) of
//! the native currency is only needed for the account to hold a free native balance. The origin
//! of the transaction pays it when the contract is created, if it can, and otherwise when value
//! is first sent to the contract. Creating or deleting a contract neither mints nor burns native
//! currency.

use crate::{
	BalanceOf, Code, Config, ContractInfo, Error, ExecConfig, ExecReturnValue, FreezeReason, H160,
	HoldReason, NativeDepositOf, Pallet, StorageDeposit,
	address::{AddressMapper, create1},
	evm::{GenericTransaction, fees::InfoT},
	metering::TransactionLimits,
	precompiles::Precompile,
	test_utils::{
		ALICE, ALICE_ADDR, BOB, CHARLIE, DJANGO, DJANGO_ADDR, WEIGHT_LIMIT,
		builder::{BareCallBuilder, Contract},
	},
	tests::{
		Assets, AssetsFreezer, AssetsHolder, Balances, ExtBuilder, INoInfo, NoInfo, PGAS_ASSET_ID,
		RuntimeCall, RuntimeEvent, RuntimeOrigin, System, Test, builder, pallet_dummy,
		test_utils::{
			contract_base_deposit, dispatch_eth_transaction, expected_deposit, fund_pallet_account,
			get_balance, get_balance_on_hold, get_contract, get_contract_checked,
		},
	},
};
use alloy_core::{
	primitives::{Address, Bytes, U256},
	sol_types::{SolCall, SolConstructor},
};
use codec::Encode;
use frame_support::{
	assert_err, assert_noop, assert_ok,
	storage::{TransactionOutcome, with_transaction},
	traits::{
		fungible::{Balanced, Inspect, Mutate, MutateHold},
		tokens::{
			Fortitude, Precision, Preservation,
			fungibles::{
				Inspect as FungiblesInspect, InspectFreeze, InspectHold as FungiblesInspectHold,
				Mutate as FungiblesMutate,
			},
		},
	},
};
use pallet_revive_fixtures::{
	AccountHolder, AccountHolderFactory, ConstructorCalls, FixtureType, compile_module_with_type,
};
use pretty_assertions::assert_eq;
use sp_runtime::{AccountId32, DispatchError, TokenError};
use test_case::{test_case, test_matrix};

/// The existential deposit of the native currency in these tests.
const ED: u128 = 50;

/// `AccountHolder.MODE_STAY`: the constructor does nothing.
const MODE_STAY: u8 = 0;
/// `AccountHolder.MODE_DIE`: the constructor runs `SELFDESTRUCT`.
const MODE_DIE: u8 = 1;
/// Not a mode `AccountHolder` knows: its constructor reverts.
const MODE_INVALID: u8 = 2;

/// Total and inactive issuance of the native currency.
#[derive(Debug, PartialEq, Eq)]
struct Issuance {
	total: u128,
	inactive: u128,
}

fn issuance() -> Issuance {
	Issuance { total: Balances::total_issuance(), inactive: Balances::inactive_issuance() }
}

/// The reference counters of an account.
#[derive(Debug, PartialEq, Eq)]
struct Refs {
	providers: u32,
	consumers: u32,
	sufficients: u32,
}

fn refs(account: &AccountId32) -> Refs {
	Refs {
		providers: System::providers(account),
		consumers: System::consumers(account),
		sufficients: System::sufficients(account),
	}
}

/// The references of an account that does not exist.
const NO_REFS: Refs = Refs { providers: 0, consumers: 0, sufficients: 0 };

/// The code upload deposits the pallet account holds in the native currency.
fn upload_deposits() -> u128 {
	get_balance_on_hold(&HoldReason::CodeUploadDepositReserve.into(), &Pallet::<Test>::account_id())
}

/// The code upload deposits the pallet account holds in PGAS.
fn pgas_upload_deposits() -> u128 {
	AssetsHolder::balance_on_hold(
		PGAS_ASSET_ID,
		&HoldReason::CodeUploadDepositReserve.into(),
		&Pallet::<Test>::account_id(),
	)
}

/// The storage deposit `account` holds in the native currency.
fn storage_deposit_held(account: &AccountId32) -> u128 {
	get_balance_on_hold(&HoldReason::StorageDepositReserve.into(), account)
}

/// The storage deposit `account` holds in PGAS.
fn pgas_storage_deposit_held(account: &AccountId32) -> u128 {
	AssetsHolder::balance_on_hold(PGAS_ASSET_ID, &HoldReason::StorageDepositReserve.into(), account)
}

fn pgas(account: &AccountId32) -> u128 {
	Assets::balance(PGAS_ASSET_ID, account)
}

fn account_of(addr: &H160) -> AccountId32 {
	<Test as Config>::AddressMapper::to_account_id(addr)
}

/// The balance the contract at `addr` can spend, in the unit of the native currency.
fn evm_balance(addr: &H160) -> u128 {
	let balance = Pallet::<Test>::evm_balance(addr);
	let unit = Pallet::<Test>::convert_native_to_evm(1u128);
	assert!((balance % unit).is_zero(), "no dust in these tests");
	(balance / unit).as_u128()
}

/// Whether one ED was transferred from `from` to `to`.
fn ed_transferred(from: &AccountId32, to: &AccountId32) -> bool {
	System::events().iter().any(|record| {
		record.event ==
			RuntimeEvent::Balances(pallet_balances::Event::Transfer {
				from: from.clone(),
				to: to.clone(),
				amount: ED,
			})
	})
}

/// `value` of the native currency as a contract passes it.
fn evm(value: u128) -> U256 {
	U256::from_limbs(Pallet::<Test>::convert_native_to_evm(value).0)
}

fn constructor(mode: u8) -> Vec<u8> {
	AccountHolder::constructorCall { mode, beneficiary: DJANGO_ADDR.0.into() }.abi_encode()
}

fn store(count: u64) -> Vec<u8> {
	AccountHolder::storeCall { first: U256::ZERO, count: U256::from(count) }.abi_encode()
}

fn clear(count: u64) -> Vec<u8> {
	AccountHolder::clearCall { first: U256::ZERO, count: U256::from(count) }.abi_encode()
}

fn create(count: u64, value: u128, mode: u8) -> Vec<u8> {
	AccountHolderFactory::createCall {
		count: U256::from(count),
		value: evm(value),
		mode,
		beneficiary: DJANGO_ADDR.0.into(),
	}
	.abi_encode()
}

fn created(output: &ExecReturnValue) -> Vec<H160> {
	assert!(!output.did_revert());
	AccountHolderFactory::createCall::abi_decode_returns(&output.data)
		.unwrap()
		.iter()
		.map(|addr| H160::from_slice(addr.as_slice()))
		.collect()
}

fn send(to: &H160, value: u128) -> Vec<u8> {
	AccountHolderFactory::sendCall { to: to.0.into(), value: evm(value) }.abi_encode()
}

/// The exec config of an Ethereum transaction: deposits come out of the fee it prepaid.
fn eth_tx_config() -> ExecConfig<Test> {
	let mut exec_config = ExecConfig::new_substrate_tx();
	exec_config.collect_deposit_from_hold = Some((0u32.into(), Default::default()));
	exec_config
}

/// ALICE, CHARLIE and DJANGO hold native currency and no PGAS. BOB holds PGAS (see [`ext`]) and
/// no native currency.
fn fund_accounts() {
	let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
	let _ = <Test as Config>::Currency::set_balance(&CHARLIE, 100_000_000_000);
	let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
}

/// Test externalities with `ed` as the existential deposit of the native currency, and PGAS for
/// BOB.
fn ext(ed: u128) -> sp_io::TestExternalities {
	ExtBuilder::default()
		.existential_deposit(ed)
		.with_pgas_balances(vec![(BOB, 100_000_000_000)])
		.build()
}

/// Deploy an `AccountHolder` from ALICE, which also stores its code, and return the code to
/// deploy further instances with. ALICE pays the code deposit, so the other deployers only pay
/// for their contract. A test calls this once.
fn holder_code(fixture_type: FixtureType) -> Code {
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
		.constructor_data(constructor(MODE_STAY))
		.build_and_unwrap_contract();
	match fixture_type {
		FixtureType::Resolc => Code::Existing(get_contract(&addr).code_hash),
		_ => Code::Upload(code),
	}
}

/// Deploy an `AccountHolderFactory` from ALICE with `value`. The code of `AccountHolder` has to
/// be stored already, see [`holder_code`].
fn deploy_factory(fixture_type: FixtureType, value: u128) -> Contract<Test> {
	let (code, _) = compile_module_with_type("AccountHolderFactory", fixture_type).unwrap();
	builder::bare_instantiate(Code::Upload(code))
		.native_value(value)
		.build_and_unwrap_contract()
}

/// Deploy an `AccountHolder` from BOB, who holds no native currency. Its account has no native
/// balance.
fn deploy_without_native_balance(code: Code) -> Contract<Test> {
	let contract = builder::bare_instantiate(code)
		.origin(RuntimeOrigin::signed(BOB))
		.constructor_data(constructor(MODE_STAY))
		.build_and_unwrap_contract();
	assert_eq!(Balances::total_balance(&contract.account_id), 0);
	contract
}

/// Asserts that a call failed because a nested instantiation was refused with `error`. A PolkaVM
/// contract traps with the error, so the whole call fails with it. In the EVM, `CREATE` returns
/// the zero address instead, and Solidity's `new` reverts the caller.
fn assert_nested_creation_refused(
	fixture_type: FixtureType,
	result: Result<ExecReturnValue, DispatchError>,
	error: Error<Test>,
) {
	match fixture_type {
		FixtureType::Resolc => {
			assert_err!(result, error);
		},
		_ => assert!(result.unwrap().did_revert()),
	}
}

/// Runs `operation` in a storage layer that is rolled back afterwards, as a dry run through the
/// runtime API is.
fn without_commit<R>(operation: impl FnOnce() -> R) -> R {
	with_transaction(|| TransactionOutcome::Rollback(Ok::<_, DispatchError>(operation()))).unwrap()
}

/// A deployer that holds native currency pays two things for the account of its contract. The
/// account deposit is part of the base deposit and stays on hold. The ED becomes the free balance
/// of the account. The reported storage deposit covers both and is what the origin paid.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn deployer_pays_the_account_deposit_and_the_ed(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let uploads_before = upload_deposits();

		let result = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(constructor(MODE_STAY))
			.build();
		let output = result.result.unwrap();
		assert!(!output.result.did_revert());
		let account = account_of(&output.addr);

		// The pallet and the free balance each provide for the account. The deposit on hold
		// consumes it, and the PGAS ED of the account is a sufficient reference.
		assert_eq!(refs(&account), Refs { providers: 2, consumers: 1, sufficients: 1 });
		assert_eq!(Balances::free_balance(&account), ED, "the account holds the ED");
		assert!(ed_transferred(&ALICE, &account), "the ED comes from the origin");

		let held = storage_deposit_held(&account);
		assert_eq!(ContractInfo::<Test>::account_deposit(), ED);
		assert_eq!(held, contract_base_deposit(&output.addr), "it includes the account deposit");
		assert_eq!(held, get_contract(&output.addr).storage_base_deposit());

		let deposits = held + upload_deposits() - uploads_before;
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(deposits + ED));
		assert_eq!(alice_before - get_balance(&ALICE), deposits + ED);
		assert_eq!(issuance(), issuance_before, "nothing is minted");
	});
}

/// A deployer that holds PGAS and no native currency creates a contract, directly or through a
/// factory. It pays the whole base deposit, the account deposit included, in PGAS. The account
/// gets no native balance and is kept alive by the provider reference of the pallet.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn pgas_deployer_needs_no_native_currency(fixture_type: FixtureType, nested: bool) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, .. } = deploy_factory(fixture_type, 0);
		assert_eq!(Balances::total_balance(&BOB), 0);
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let pgas_before = pgas(&BOB);
		let uploads_before = (upload_deposits(), pgas_upload_deposits());

		let (addr, storage_deposit) = if nested {
			let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), factory)
				.data(create(1, 0, MODE_STAY))
				.build();
			(created(&result.result.unwrap())[0], result.storage_deposit)
		} else {
			let result = builder::bare_instantiate(code)
				.origin(RuntimeOrigin::signed(BOB))
				.constructor_data(constructor(MODE_STAY))
				.build();
			let output = result.result.unwrap();
			assert!(!output.result.did_revert());
			(output.addr, result.storage_deposit)
		};
		let account = account_of(&addr);

		assert_eq!(Balances::total_balance(&account), 0, "no native balance on the account");
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 0, sufficients: 1 });
		assert_eq!(Balances::total_balance(&BOB), 0, "BOB still holds no native currency");

		let held = pgas_storage_deposit_held(&account);
		assert_eq!(held, contract_base_deposit(&addr), "the base deposit is held in PGAS");
		assert_eq!((upload_deposits(), pgas_upload_deposits()), uploads_before);
		assert_eq!(storage_deposit, StorageDeposit::Charge(held), "no ED is charged");
		assert_eq!(pgas_before - pgas(&BOB), held);

		assert_eq!(issuance(), issuance_before, "no native currency is minted");
		// The PGAS backend mints and freezes the PGAS ED of the account.
		let pgas_ed = Assets::minimum_balance(PGAS_ASSET_ID);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before + pgas_ed);
		assert_eq!(
			AssetsFreezer::balance_frozen(
				PGAS_ASSET_ID,
				&FreezeReason::PGasMinBalance.into(),
				&account
			),
			pgas_ed,
		);
	});
}

/// A deployer that holds both currencies pays the deposits in PGAS and the ED in the native
/// currency.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn deployer_with_both_currencies_pays_the_ed_in_native_currency(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let _ = <Test as Config>::Currency::set_balance(&BOB, 1_000);
		let issuance_before = issuance();
		let pgas_before = pgas(&BOB);

		let result = builder::bare_instantiate(code)
			.origin(RuntimeOrigin::signed(BOB))
			.constructor_data(constructor(MODE_STAY))
			.build();
		let output = result.result.unwrap();
		let account = account_of(&output.addr);

		assert_eq!(Balances::free_balance(&account), ED);
		assert_eq!(storage_deposit_held(&account), 0, "no native storage deposit");
		assert_eq!(refs(&account), Refs { providers: 2, consumers: 0, sufficients: 1 });
		let held = pgas_storage_deposit_held(&account);
		assert_eq!(held, contract_base_deposit(&output.addr));
		assert_eq!(get_balance(&BOB), 1_000 - ED, "BOB paid the ED in native currency");
		assert_eq!(pgas_before - pgas(&BOB), held, "and the deposits in PGAS");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(held + ED));
		assert_eq!(issuance(), issuance_before);
	});
}

/// The first value a contract without native balance receives needs the ED on top. The origin of
/// the transaction pays it, also when another contract sends the value. It is reported as storage
/// deposit. From then on the account takes any amount.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn value_sent_to_a_contract_without_native_balance_charges_the_ed_to_the_origin(
	fixture_type: FixtureType,
	nested: bool,
) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let send_value = || {
			if nested {
				let result = builder::bare_call(factory).data(send(&addr, VALUE)).build();
				let output = result.result.unwrap();
				assert!(AccountHolderFactory::sendCall::abi_decode_returns(&output.data).unwrap());
				result.storage_deposit
			} else {
				let result = builder::bare_call(addr).native_value(VALUE).build();
				assert!(!result.result.unwrap().did_revert());
				result.storage_deposit
			}
		};
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let factory_before = get_balance(&factory_account);

		assert_eq!(send_value(), StorageDeposit::Charge(ED));

		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(evm_balance(&addr), VALUE, "the contract sees the value it was sent");
		assert!(ed_transferred(&ALICE, &account), "the ED comes from the origin");
		// The free balance now provides for the account as well.
		assert_eq!(refs(&account), Refs { providers: 2, consumers: 0, sufficients: 1 });
		let paid =
			(alice_before - get_balance(&ALICE), factory_before - get_balance(&factory_account));
		assert_eq!(paid, if nested { (ED, VALUE) } else { (ED + VALUE, 0) });

		// The account holds the ED now, so the next transfer needs none.
		assert_eq!(send_value(), StorageDeposit::Charge(0));
		assert_eq!(Balances::free_balance(&account), ED + 2 * VALUE);
		assert_eq!(issuance(), issuance_before);
	});
}

/// An origin that cannot pay the ED cannot make a contract send value to a contract without
/// native balance. The transfer fails and nothing is charged. In the EVM the sending contract
/// sees the failed call and carries on. A PolkaVM contract traps with the error, so the whole
/// call fails with it.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn value_is_refused_if_the_origin_cannot_pay_the_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let issuance_before = issuance();
		let factory_before = get_balance(&factory_account);
		let pgas_before = pgas(&BOB);

		let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), factory)
			.data(send(&addr, 7))
			.build();

		match fixture_type {
			FixtureType::Resolc => {
				assert_err!(result.result, Error::<Test>::StorageDepositNotEnoughFunds);
			},
			_ => {
				let output = result.result.unwrap();
				assert!(!AccountHolderFactory::sendCall::abi_decode_returns(&output.data).unwrap());
			},
		}
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(get_balance(&factory_account), factory_before);
		assert_eq!(pgas(&BOB), pgas_before);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 0, sufficients: 1 });
		assert_eq!(issuance(), issuance_before);
	});
}

/// A transfer through the balances pallet does not involve the origin of a contract call. It
/// funds a contract account without native balance if it brings at least the ED. Value sent to
/// the contract afterwards needs no ED from the origin.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn balances_transfer_of_the_ed_funds_the_account(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let issuance_before = issuance();
		let transfer = |value| {
			Balances::transfer_allow_death(RuntimeOrigin::signed(ALICE), account.clone(), value)
		};

		assert_noop!(transfer(ED - 1), TokenError::BelowMinimum);
		assert_ok!(transfer(ED));
		assert_eq!(Balances::free_balance(&account), ED);
		assert_eq!(refs(&account), Refs { providers: 2, consumers: 0, sufficients: 1 });
		assert_eq!(evm_balance(&addr), 0, "the ED is not a balance the contract can spend");

		let alice_before = get_balance(&ALICE);
		let result = builder::bare_call(addr).native_value(7).build();
		assert!(!result.result.unwrap().did_revert());
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0), "no ED is charged");
		assert_eq!(alice_before - get_balance(&ALICE), 7);
		assert_eq!(evm_balance(&addr), 7);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A storage deposit in the native currency goes on hold on a contract account without native
/// balance, whether it is smaller or larger than the ED. The free balance of the account stays
/// zero, and the refund returns the whole deposit. `eth_tx` pays the deposit out of the prepaid
/// fee of an Ethereum transaction and refunds it there.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [10, 100_000], [false, true])]
fn native_deposit_is_held_on_a_contract_without_native_balance(
	fixture_type: FixtureType,
	ed: u128,
	eth_tx: bool,
) {
	ext(ed).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let pallet_account = Pallet::<Test>::account_id();
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000_000));
		// What CHARLIE can pay with: the free balance, or the prepaid fee of an Ethereum
		// transaction.
		let funds = || (get_balance(&CHARLIE), <Test as Config>::FeeInfo::remaining_txfee());
		let call = |data: Vec<u8>| {
			let call = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(CHARLIE), addr);
			let call = if eth_tx { call.exec_config(eth_tx_config()) } else { call };
			let result = call.data(data).build();
			assert!(!result.result.unwrap().did_revert());
			result.storage_deposit
		};
		let issuance_before = issuance();
		let funds_before = funds();
		let pallet_before = Balances::total_balance(&pallet_account);

		let charge = call(store(1)).charge_or_zero();

		assert!(charge > 0);
		assert_eq!(charge < ed, ed == 100_000, "the deposit is {charge} and the ED is {ed}");
		assert_eq!(Balances::free_balance(&account), 0, "the free balance stays zero");
		assert_eq!(storage_deposit_held(&account), charge);
		assert_eq!(NativeDepositOf::<Test>::get(&account, &CHARLIE), charge);
		// The hold consumes the account, and only the pallet provides for it.
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		let paid = (funds_before.0 - funds().0, funds_before.1 - funds().1);
		assert_eq!(paid, if eth_tx { (0, charge) } else { (charge, 0) });

		assert_eq!(call(clear(1)), StorageDeposit::Refund(charge));

		assert_eq!(funds(), funds_before, "the whole deposit is refunded");
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 0, sufficients: 1 });
		assert_eq!(Balances::total_balance(&pallet_account), pallet_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// Creating a contract with value needs the ED: the value becomes free balance of the new
/// account. If the origin cannot pay the ED, the creation fails and changes nothing. The same
/// creation without value succeeds, and so does the one with value once the origin can pay.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn creation_with_value_fails_if_the_origin_cannot_pay_the_ed(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		// BOB can send the value and keep his account, but cannot pay an ED on top. He holds
		// PGAS for the deposits.
		let _ = <Test as Config>::Currency::set_balance(&BOB, ED + VALUE);
		let instantiate = |value: u128, salt: u8| {
			builder::bare_instantiate(code.clone())
				.origin(RuntimeOrigin::signed(BOB))
				.native_value(value)
				.constructor_data(constructor(MODE_STAY))
				.salt(Some([salt; 32]))
				.build()
		};
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let pgas_before = pgas(&BOB);

		let result = instantiate(VALUE, 1);
		assert_err!(result.result, Error::<Test>::StorageDepositNotEnoughFunds);
		assert_eq!(get_balance(&BOB), ED + VALUE);
		assert_eq!(pgas(&BOB), pgas_before);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before);

		let result = instantiate(0, 1);
		let account = account_of(&result.result.unwrap().addr);
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(get_balance(&BOB), ED + VALUE, "no ED is paid");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(pgas_before - pgas(&BOB)));

		let _ = <Test as Config>::Currency::set_balance(&BOB, 2 * ED + VALUE);
		let issuance_before = issuance();
		let result = instantiate(VALUE, 2);
		let output = result.result.unwrap();
		let account = account_of(&output.addr);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(evm_balance(&output.addr), VALUE);
		assert_eq!(get_balance(&BOB), ED, "BOB paid the value and the ED");
		assert_eq!(issuance(), issuance_before);
	});
}

/// The same for a nested instantiation: the contract that creates the new contract provides the
/// value, and the origin has to provide the ED.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn nested_creation_with_value_fails_if_the_origin_cannot_pay_the_ed(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let create_as_bob = |value: u128| {
			BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), factory)
				.data(create(1, value, MODE_STAY))
				.build()
		};
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let factory_before = get_balance(&factory_account);
		let pgas_before = pgas(&BOB);
		let nonce = System::account_nonce(&factory_account);

		let result = create_as_bob(VALUE);
		assert_nested_creation_refused(
			fixture_type,
			result.result,
			Error::<Test>::StorageDepositNotEnoughFunds,
		);
		assert!(!System::account_exists(&account_of(&create1(&factory, nonce.into()))));
		assert_eq!(get_balance(&factory_account), factory_before);
		assert_eq!(pgas(&BOB), pgas_before);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before);

		let child = created(&create_as_bob(0).result.unwrap())[0];
		assert_eq!(Balances::total_balance(&account_of(&child)), 0);

		// ALICE can pay the ED.
		let alice_before = get_balance(&ALICE);
		let result = builder::bare_call(factory).data(create(1, VALUE, MODE_STAY)).build();
		let child = created(&result.result.unwrap())[0];
		let account = account_of(&child);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		assert_eq!(alice_before - get_balance(&ALICE), ED + storage_deposit_held(&account));
		assert_eq!(issuance(), issuance_before);
	});
}

/// The ED the origin pays counts against the storage deposit limit of the transaction, like the
/// base deposit. A limit that covers the other deposits but not the whole ED fails the
/// instantiation, and nothing is charged.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ed_counts_against_the_deposit_limit(fixture_type: FixtureType) {
	let instantiate = |code: Code, deposit_limit: u128| {
		builder::bare_instantiate(code)
			.constructor_data(constructor(MODE_STAY))
			.salt(Some([1; 32]))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit,
			})
			.build()
	};

	let required = ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let result = instantiate(code, <BalanceOf<Test>>::MAX);
		let account = account_of(&result.result.unwrap().addr);
		let required = storage_deposit_held(&account) + ED;
		assert_eq!(result.max_storage_deposit, StorageDeposit::Charge(required));
		required
	});

	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);

		let result = instantiate(code.clone(), required - 1);
		assert_err!(result.result, Error::<Test>::StorageDepositLimitExhausted);
		assert_eq!(get_balance(&ALICE), alice_before, "the origin pays nothing");
		assert_eq!(issuance(), issuance_before);

		let result = instantiate(code, required);
		let account = account_of(&result.result.unwrap().addr);
		assert_eq!(Balances::free_balance(&account), ED);
	});
}

/// A contract that creates contracts does not pay for their accounts: the origin of the
/// transaction pays the base deposit and the ED of each of them.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn nested_instantiations_charge_the_origin(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let factory_before = Balances::total_balance(&factory_account);

		let result = builder::bare_call(factory).data(create(3, 0, MODE_STAY)).build();
		let children = created(&result.result.unwrap());
		assert_eq!(children.len(), 3);

		let mut deposits = 0;
		for child in &children {
			let account = account_of(child);
			assert!(ed_transferred(&ALICE, &account), "the ED comes from the origin");
			assert_eq!(Balances::free_balance(&account), ED);
			assert_eq!(storage_deposit_held(&account), contract_base_deposit(child));
			assert_eq!(refs(&account), Refs { providers: 2, consumers: 1, sufficients: 1 });
			deposits += storage_deposit_held(&account);
		}
		assert_eq!(
			Balances::total_balance(&factory_account),
			factory_before,
			"factory pays nothing"
		);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(deposits + 3 * ED));
		assert_eq!(alice_before - get_balance(&ALICE), deposits + 3 * ED);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A constructor that fails rolls back what its frame did to the account, the ED the origin paid
/// included, also when the contract that created it carries on.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn failing_constructor_leaves_no_account(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let alice_before = get_balance(&ALICE);
		let child = account_of(&create1(&factory, System::account_nonce(&factory_account).into()));

		let result = builder::bare_call(factory)
			.data(
				AccountHolderFactory::tryCreateCall { value: U256::ZERO, mode: MODE_INVALID }
					.abi_encode(),
			)
			.build();
		let output = result.result.unwrap();

		assert!(!output.did_revert());
		let created =
			AccountHolderFactory::tryCreateCall::abi_decode_returns(&output.data).unwrap();
		assert_eq!(created, Address::ZERO);
		assert_eq!(refs(&child), NO_REFS);
		assert!(!System::account_exists(&child));
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(get_balance(&ALICE), alice_before, "the origin pays nothing");
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A contract that is deleted in the transaction that created it gives up its account: the pallet
/// takes back its provider reference and the origin gets back the deposits and the ED it paid.
/// `nested` creates the contract through a factory. `in_constructor` deletes it in its
/// constructor, otherwise a later call of the same transaction does.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true], [false, true])]
fn deleting_a_contract_releases_its_account(
	fixture_type: FixtureType,
	nested: bool,
	in_constructor: bool,
) {
	const VALUE: u128 = 7;
	if !nested && !in_constructor {
		// A contract created by the transaction itself can only be deleted in its constructor.
		return;
	}
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		// ALICE's free balance plus the code deposits she paid and gets back when the code is
		// removed.
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let django_before = get_balance(&DJANGO);
		let factory_before = get_balance(&factory_account);

		let (addr, storage_deposit) = if !nested {
			let result = builder::bare_instantiate(code)
				.native_value(VALUE)
				.constructor_data(constructor(MODE_DIE))
				.salt(Some([1; 32]))
				.build();
			(result.result.unwrap().addr, result.storage_deposit)
		} else if in_constructor {
			let result = builder::bare_call(factory).data(create(1, VALUE, MODE_DIE)).build();
			(created(&result.result.unwrap())[0], result.storage_deposit)
		} else {
			let call = AccountHolderFactory::createAndDeleteCall {
				value: evm(VALUE),
				beneficiary: DJANGO_ADDR.0.into(),
			};
			let result = builder::bare_call(factory).data(call.abi_encode()).build();
			let output = result.result.unwrap();
			assert!(!output.did_revert());
			let created =
				AccountHolderFactory::createAndDeleteCall::abi_decode_returns(&output.data)
					.unwrap();
			(H160::from_slice(created.as_slice()), result.storage_deposit)
		};
		let account = account_of(&addr);

		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(refs(&account), NO_REFS);
		assert!(!System::account_exists(&account), "the account is reaped");
		assert!(ed_transferred(&ALICE, &account), "the origin paid the ED");
		assert!(ed_transferred(&account, &ALICE), "and got it back");
		assert_eq!(get_balance(&DJANGO) - django_before, VALUE, "the beneficiary gets the value");
		let paid = (alice_before - alice(), factory_before - get_balance(&factory_account));
		assert_eq!(paid, if nested { (0, VALUE) } else { (VALUE, 0) });
		// An EVM constructor that deletes its contract returns no runtime code. That empty code
		// is stored and removed again with the contract. Its deposit is reported as charged,
		// although it went back to ALICE when the code was removed.
		let empty_code = fixture_type == FixtureType::Solc && in_constructor;
		assert_eq!(
			storage_deposit,
			StorageDeposit::Charge(if empty_code { expected_deposit(0) } else { 0 }),
			"no deposit and no ED stays charged",
		);
		assert_eq!(pgas(&account), 0);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before, "nothing is minted or burned");
	});
}

/// The same for a deployer that holds PGAS and no native currency. The account never had a
/// native balance, so there is no ED to return. The PGAS ED of the account is burned again.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn deleting_a_contract_without_native_balance_releases_its_account(
	fixture_type: FixtureType,
	nested: bool,
) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, .. } = deploy_factory(fixture_type, 0);
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let pgas_before = pgas(&BOB);

		let addr = if nested {
			let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), factory)
				.data(create(1, 0, MODE_DIE))
				.build();
			created(&result.result.unwrap())[0]
		} else {
			builder::bare_instantiate(code)
				.origin(RuntimeOrigin::signed(BOB))
				.constructor_data(constructor(MODE_DIE))
				.salt(Some([1; 32]))
				.build_and_unwrap_result()
				.addr
		};
		let account = account_of(&addr);

		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(refs(&account), NO_REFS);
		assert!(!System::account_exists(&account), "the account is reaped");
		assert_eq!(Balances::total_balance(&BOB), 0);
		assert_eq!(pgas(&account), 0);
		// Whatever PGAS BOB did not get back was burned, and so was the PGAS ED of the account.
		assert_eq!(
			pgas_issuance_before - Assets::total_issuance(PGAS_ASSET_ID),
			pgas_before - pgas(&BOB) - pgas_upload_deposits(),
		);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The ED of an account that existed before the constructor ran was not paid by this
/// transaction. Deleting the contract in the same transaction leaves it on the account, which
/// stays in place with the references it had before: the origin neither pays nor receives an ED,
/// and no ED is burned.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn account_that_existed_before_keeps_its_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		let _ = <Test as Config>::Currency::set_balance(&account, ED);
		let refs_before = refs(&account);
		assert_eq!(refs_before, Refs { providers: 1, consumers: 0, sufficients: 0 });
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();

		let call = AccountHolderFactory::createAndDeleteCall {
			value: U256::ZERO,
			beneficiary: DJANGO_ADDR.0.into(),
		};
		let output = builder::bare_call(factory).data(call.abi_encode()).build_and_unwrap_result();

		assert!(!output.did_revert());
		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(Balances::free_balance(&account), ED, "the ED stays on the account");
		assert_eq!(refs(&account), refs_before);
		assert!(!ed_transferred(&ALICE, &account) && !ed_transferred(&account, &ALICE));
		assert_eq!(alice(), alice_before, "no ED is charged or refunded");
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before, "no ED is burned");
	});
}

/// An account that only exists because it holds another asset can host a contract. The pallet
/// provides for it like for any other contract account. Deleting the contract leaves the account
/// and the asset it held in place.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn account_that_only_holds_another_asset_can_host_a_contract(fixture_type: FixtureType, die: bool) {
	const PGAS: u128 = 1_000;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		assert_ok!(<Assets as FungiblesMutate<_>>::transfer(
			PGAS_ASSET_ID,
			&BOB,
			&account,
			PGAS,
			Preservation::Preserve,
		));
		let refs_before = refs(&account);
		assert_eq!(refs_before, Refs { providers: 0, consumers: 0, sufficients: 1 });
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();

		let call = if die {
			AccountHolderFactory::createAndDeleteCall {
				value: U256::ZERO,
				beneficiary: DJANGO_ADDR.0.into(),
			}
			.abi_encode()
		} else {
			create(1, 0, MODE_STAY)
		};
		let output = builder::bare_call(factory).data(call).build_and_unwrap_result();

		assert!(!output.did_revert());
		assert_eq!(get_contract_checked(&addr).is_none(), die);
		assert_eq!(pgas(&account), PGAS, "the asset balance is not touched");
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		if die {
			assert_eq!(refs(&account), refs_before);
			assert_eq!(Balances::total_balance(&account), 0);
			assert_eq!(alice(), alice_before, "the origin gets everything back");
		} else {
			assert_eq!(refs(&account), Refs { providers: 2, consumers: 1, sufficients: 1 });
			assert_eq!(Balances::free_balance(&account), ED);
			assert_eq!(alice_before - alice(), ED + storage_deposit_held(&account));
		}
		assert_eq!(issuance(), issuance_before);
	});
}

/// Call data that makes the `NoInfo` precompile dispatch `call` as its caller.
fn dispatch(call: RuntimeCall) -> Bytes {
	INoInfo::callRuntimeCall { call: call.encode().into() }.abi_encode().into()
}

/// Deploy `ConstructorCalls` from ALICE with `value`. Its constructor dispatches `calls` as the
/// new contract and then runs `SELFDESTRUCT`.
fn deploy_calling_and_dying(
	fixture_type: FixtureType,
	value: u128,
	calls: Vec<RuntimeCall>,
) -> Contract<Test> {
	let (code, _) = compile_module_with_type("ConstructorCalls", fixture_type).unwrap();
	let target = Address::from(<NoInfo<Test> as Precompile>::MATCHER.base_address());
	let output = builder::bare_instantiate(Code::Upload(code))
		.native_value(value)
		.constructor_data(
			ConstructorCalls::constructorCall {
				target,
				calls: calls.into_iter().map(dispatch).collect(),
				die: true,
				beneficiary: DJANGO_ADDR.0.into(),
			}
			.abi_encode(),
		)
		.build_and_unwrap_result();
	assert!(!output.result.did_revert());
	Contract { addr: output.addr, account_id: account_of(&output.addr) }
}

/// Another pallet can depend on a contract account: here it holds part of the balance, which
/// gives the account a consumer reference. If the free balance left on the account still
/// provides for it, the contract is deleted and the account stays in place as a plain account
/// with its ED. If only the provider reference of the pallet is left to back the other pallet's
/// consumer reference, the pallet cannot take it back, and the contract is not deleted: it stays
/// as a whole, with its code, its deposit and its reference.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn contract_is_only_deleted_if_its_account_can_be_released(
	fixture_type: FixtureType,
	hold_everything: bool,
) {
	const VALUE: u128 = 10;
	ext(ED).execute_with(|| {
		fund_accounts();
		let foreign_hold = pallet_dummy::HoldReason::Foreign.into();
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let django_before = get_balance(&DJANGO);

		let amount = if hold_everything { ED + VALUE } else { VALUE };
		let hold = RuntimeCall::Dummy(pallet_dummy::Call::hold_foreign { amount });
		let Contract { addr, account_id: account } =
			deploy_calling_and_dying(fixture_type, VALUE, vec![hold]);

		assert_eq!(get_balance_on_hold(&foreign_hold, &account), amount);
		assert_eq!(get_balance(&DJANGO), django_before, "nothing was left to send");
		if hold_everything {
			let info = get_contract_checked(&addr).expect("the contract is kept");
			assert!(crate::PristineCode::<Test>::contains_key(info.code_hash));
			assert_eq!(Balances::free_balance(&account), 0);
			assert_eq!(storage_deposit_held(&account), info.storage_base_deposit());
			// The pallet provides for the account, and both holds consume it.
			assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
			assert_eq!(alice_before - alice(), ED + VALUE + info.storage_base_deposit());
		} else {
			assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
			assert_eq!(Balances::free_balance(&account), ED, "the ED stays with the hold");
			assert_eq!(storage_deposit_held(&account), 0);
			// The free balance provides for the account, and the other pallet's hold consumes
			// it. The pallet took its reference back.
			assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
			assert_eq!(alice_before - alice(), ED + VALUE);
		}
		assert_eq!(issuance(), issuance_before);

		// Once the other pallet lets go, the balance is free balance of the account again.
		assert_ok!(Balances::release_all(&foreign_hold, &account, Precision::Exact));
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(get_contract_checked(&addr).is_some(), hold_everything);
	});
}

/// A contract whose account is kept alive by its ED and a consumer reference of the pallet keeps
/// working. This is the state of the contracts that were created while the pallet did not hold
/// provider references. The account keeps depending on its ED, receives value without a charge
/// to the origin, and takes and refunds deposits. Such a contract was not created in the current
/// transaction, so it is never deleted and its references never change.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn contract_with_a_consumer_reference_keeps_working(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let Contract { addr, account_id: account } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(constructor(MODE_STAY))
			.build_and_unwrap_contract();
		// Swap the provider reference of the pallet for a consumer reference.
		assert_ok!(System::inc_consumers(&account));
		assert_ok!(System::dec_providers(&account));
		let refs_before = refs(&account);
		assert_eq!(refs_before, Refs { providers: 1, consumers: 2, sufficients: 1 });
		let issuance_before = issuance();

		let result = builder::bare_call(addr).native_value(7).build();
		assert!(!result.result.unwrap().did_revert());
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0), "no ED is charged");
		assert_eq!(Balances::free_balance(&account), ED + 7);
		assert_eq!(
			Balances::reducible_balance(&account, Preservation::Expendable, Fortitude::Polite),
			7,
			"the account depends on its ED",
		);

		let held = storage_deposit_held(&account);
		let charge = builder::bare_call(addr).data(store(1)).build().storage_deposit;
		assert_eq!(storage_deposit_held(&account), held + charge.charge_or_zero());
		let refund = builder::bare_call(addr).data(clear(1)).build().storage_deposit;
		assert_eq!(refund, StorageDeposit::Refund(charge.charge_or_zero()));
		assert_eq!(storage_deposit_held(&account), held);

		let django_before = get_balance(&DJANGO);
		let output = builder::bare_call(addr)
			.data(AccountHolder::dieCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode())
			.build_and_unwrap_result();
		assert!(!output.did_revert());
		assert!(get_contract_checked(&addr).is_some(), "the contract stays");
		assert_eq!(get_balance(&DJANGO) - django_before, 7, "only the balance is sent");
		assert_eq!(Balances::free_balance(&account), ED);
		assert_eq!(storage_deposit_held(&account), held);
		assert_eq!(refs(&account), refs_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// `Origin::Root` has no account and pays no deposits. The pallet account stands in for it where
/// an ED is needed. If it cannot pay, a contract is still created, without native balance, but
/// cannot be given value. If it can pay, the new account gets its ED from the pallet account.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn root_pays_the_ed_from_the_pallet_account_if_it_can(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let pallet_account = Pallet::<Test>::account_id();
		let create_as_root = |value: u128| {
			builder::bare_call(factory)
				.origin(RuntimeOrigin::root())
				.data(create(1, value, MODE_STAY))
				.build()
		};
		let issuance_before = issuance();
		let factory_before = get_balance(&factory_account);

		// The pallet account holds only its own ED.
		assert_eq!(Balances::free_balance(&pallet_account), ED);
		let child = created(&create_as_root(0).result.unwrap())[0];
		let account = account_of(&child);
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(pgas_storage_deposit_held(&account), 0, "Root pays no deposit");
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 0, sufficients: 1 });
		assert_nested_creation_refused(
			fixture_type,
			create_as_root(VALUE).result,
			Error::<Test>::StorageDepositNotEnoughFunds,
		);
		assert_eq!(Balances::free_balance(&pallet_account), ED);
		assert_eq!(get_balance(&factory_account), factory_before);
		assert_eq!(issuance(), issuance_before);

		fund_pallet_account();
		let issuance_before = issuance();
		let pallet_before = Balances::free_balance(&pallet_account);
		let child = created(&create_as_root(VALUE).result.unwrap())[0];
		let account = account_of(&child);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert!(ed_transferred(&pallet_account, &account));
		assert_eq!(Balances::free_balance(&pallet_account), pallet_before - ED);
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		assert_eq!(issuance(), issuance_before, "nothing is minted");
	});
}

/// An Ethereum transaction pays the ED of a new contract account out of the fee it prepaid, like
/// its storage deposits, and gets it back there if the contract deletes itself in the same
/// transaction.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn eth_transaction_pays_the_ed_from_its_fee(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000_000));
		let instantiate = |mode: u8, salt: u8| {
			builder::bare_instantiate(code.clone())
				.constructor_data(constructor(mode))
				.salt(Some([salt; 32]))
				.exec_config(eth_tx_config())
				.build()
		};
		let issuance_before = issuance();
		// Code deposits that are refunded go to the free balance of the account that paid them.
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let txfee_before = <Test as Config>::FeeInfo::remaining_txfee();

		let result = instantiate(MODE_STAY, 1);
		let account = account_of(&result.result.unwrap().addr);
		assert_eq!(Balances::free_balance(&account), ED);
		let held = storage_deposit_held(&account);
		let txfee = <Test as Config>::FeeInfo::remaining_txfee();
		assert_eq!(txfee_before - txfee, held + ED, "the ED comes out of the fee");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(held + ED));
		assert_eq!(alice(), alice_before, "the free balance is not touched");

		let result = instantiate(MODE_DIE, 2);
		let account = account_of(&result.result.unwrap().addr);
		assert_eq!(refs(&account), NO_REFS);
		// An EVM constructor that deletes its contract returns no runtime code. That empty code
		// is stored and removed again with the contract. Its deposit was paid out of the fee
		// and, like every code deposit, goes back to the free balance of the account that
		// uploaded it.
		let code_refund = alice() - alice_before;
		assert_eq!(code_refund > 0, fixture_type == FixtureType::Solc);
		assert_eq!(
			txfee - <Test as Config>::FeeInfo::remaining_txfee(),
			code_refund,
			"the ED goes back to the fee",
		);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The fee of an Ethereum transaction is only prepaid in the native currency. Without it there
/// is nothing to pay an ED from: a contract without native balance cannot be given value, and
/// nothing is charged for the attempt.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn eth_transaction_without_prepaid_fee_cannot_pay_the_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		assert_eq!(<Test as Config>::FeeInfo::remaining_txfee(), 0);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);

		let result = builder::bare_call(addr).native_value(7).exec_config(eth_tx_config()).build();

		assert_err!(result.result, Error::<Test>::StorageDepositNotEnoughFunds);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(get_balance(&ALICE), alice_before);
		assert_eq!(<Test as Config>::FeeInfo::remaining_txfee(), 0);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A dry run reports the ED an Ethereum transaction pays as part of its storage deposit, and
/// includes it in the gas it estimates. The transaction with the estimated gas succeeds and pays
/// what the dry run reported. `transfer` sends value to a contract without native balance,
/// otherwise the transaction creates a contract through a factory.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn dry_run_reports_the_deposits_the_transaction_pays(fixture_type: FixtureType, transfer: bool) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let Contract { addr: holder, account_id: holder_account } =
			deploy_without_native_balance(code);
		let child = create1(&factory, System::account_nonce(&factory_account).into());
		let child_account = account_of(&child);
		let tx = if transfer {
			GenericTransaction {
				from: Some(ALICE_ADDR),
				to: Some(holder),
				value: Some(Pallet::<Test>::convert_native_to_evm(VALUE)),
				..Default::default()
			}
		} else {
			GenericTransaction {
				from: Some(ALICE_ADDR),
				to: Some(factory),
				input: create(1, 0, MODE_STAY).into(),
				..Default::default()
			}
		};
		let issuance_before = issuance();

		let dry_run =
			without_commit(|| Pallet::<Test>::dry_run_eth_transact(tx.clone(), None, true, None))
				.unwrap();
		assert_eq!(Balances::total_balance(&holder_account), 0, "the dry run changes nothing");
		assert!(!System::account_exists(&child_account));
		assert_eq!(issuance(), issuance_before);

		assert_ok!(dispatch_eth_transaction(GenericTransaction {
			gas: Some(dry_run.eth_gas),
			..tx
		}));

		let charged = if transfer {
			assert_eq!(Balances::free_balance(&holder_account), ED + VALUE);
			ED
		} else {
			assert_eq!(Balances::free_balance(&child_account), ED);
			storage_deposit_held(&child_account) + ED
		};
		assert_eq!(dry_run.storage_deposit, charged);
		assert!(dry_run.max_storage_deposit >= charged);
	});
}

/// Without the ED, the transaction of the dry run above does not get enough gas: the ED is part
/// of what the gas has to pay for.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn gas_estimate_covers_the_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: holder, account_id: holder_account } =
			deploy_without_native_balance(code);
		let tx = GenericTransaction {
			from: Some(ALICE_ADDR),
			to: Some(holder),
			value: Some(Pallet::<Test>::convert_native_to_evm(7)),
			..Default::default()
		};
		let estimate = |tx: &GenericTransaction| {
			without_commit(|| Pallet::<Test>::eth_estimate_gas(tx.clone(), None, None)).unwrap()
		};
		let with_ed = estimate(&tx);

		// The same transfer to an account that already holds the ED.
		assert_ok!(Balances::transfer_allow_death(
			RuntimeOrigin::signed(CHARLIE),
			holder_account.clone(),
			ED
		));
		let without_ed = estimate(&tx);

		let ed_in_gas = Pallet::<Test>::convert_native_to_evm(ED) / Pallet::<Test>::evm_base_fee();
		assert!(
			with_ed >= without_ed + ed_in_gas,
			"estimates: {with_ed} with the ED, {without_ed} without, the ED is {ed_in_gas} gas",
		);
	});
}

/// A hold on behalf of the contract account itself, placed by another pallet through the
/// currency's `hold`, takes the amount out of the free balance. With the provider reference of
/// the pallet, the ED of the account can be put on hold as well.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn free_balance_of_a_contract_account_can_be_held_entirely(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let Contract { addr, account_id: account } = builder::bare_instantiate(Code::Upload(code))
			.native_value(10)
			.constructor_data(constructor(MODE_STAY))
			.build_and_unwrap_contract();
		let foreign_hold = pallet_dummy::HoldReason::Foreign.into();

		assert_ok!(Balances::hold(&foreign_hold, &account, ED + 10));

		assert_eq!(Balances::free_balance(&account), 0);
		assert_eq!(evm_balance(&addr), 0);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert!(get_contract_checked(&addr).is_some());
	});
}
