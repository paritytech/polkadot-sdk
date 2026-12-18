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

use crate::{
	AccountInfo, AccountInfoOf, BalanceOf, BalanceWithDust, Code, CodeInfoOf, Config,
	DeletionQueue, DeletionQueueCounter, Deposit, ExecReturnValue, H160, H256, HoldReason,
	NativeDepositOf, Pallet, StorageDeposit, TerminationAllowed, U256,
	address::{AddressMapper, create1},
	evm::{
		CallTracer, CallType, PrestateTrace, PrestateTraceInfo, PrestateTracer,
		PrestateTracerConfig,
	},
	metering::TransactionLimits,
	precompiles::Precompile,
	storage::AccountType,
	test_utils::{
		ALICE, BOB, BOB_ADDR, DJANGO, DJANGO_ADDR, WEIGHT_LIMIT,
		builder::{BareCallBuilder, BareInstantiateBuilder, Contract},
		deposit_limit,
	},
	tests::{
		Assets, Balances, BurnDestination, Contracts, ExtBuilder, PGAS_ASSET_ID, RuntimeCall,
		RuntimeFreezeReason, RuntimeHoldReason, RuntimeOrigin, System, Test, Utility, builder,
		pallet_dummy,
		precompiles::{IWithInfo, WithInfo},
		test_utils::{
			contract_base_deposit, decode_error, evm_value, get_balance, get_balance_on_hold,
			get_code_deposit, get_contract, get_contract_checked, set_balance_with_dust,
		},
	},
	tracing::trace,
};
use alloy_core::sol_types::{SolCall, SolConstructor};
use codec::Encode;
use frame_support::{
	assert_ok,
	traits::{
		LockableCurrency, OnIdle, WithdrawReasons,
		fungible::{Inspect, InspectFreeze, Mutate, MutateFreeze, MutateHold},
	},
	weights::Weight,
};
use pallet_revive_fixtures::{
	Caller, FixtureType, RedeployChild, RedeployDeployer, RedeployFactory, Terminate,
	TerminateCaller, TerminateDelegator, TerminationOptIn, TerminationOptInFactory,
	compile_module_with_type,
};
use pretty_assertions::assert_eq;
use sp_runtime::{
	AccountId32,
	traits::{Hash, Zero},
};
use test_case::{test_case, test_matrix};

const METHOD_PRECOMPILE: u8 = 0;
const METHOD_DELEGATE_CALL: u8 = 1;
const METHOD_SYSCALL: u8 = 2;

#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[METHOD_PRECOMPILE, METHOD_SYSCALL]
)]
fn base_case(fixture_type: FixtureType, method: u8) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Terminate::constructorCall {
					skip: true,
					method,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(
				Terminate::terminateCall { method, beneficiary: DJANGO_ADDR.0.into() }.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(result.data.is_empty());
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn precompile_fails_in_constructor(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let result = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Terminate::constructorCall {
					skip: false,
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(result.result.did_revert());
		assert_eq!(
			decode_error(result.result.data.as_ref()),
			"terminate pre-compile cannot be called from the constructor"
		);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_passes_in_constructor(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let result = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Terminate::constructorCall {
					skip: false,
					method: METHOD_SYSCALL,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(!result.result.did_revert());
		assert!(result.result.data.is_empty());
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn precompile_fails_for_direct_delegate(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Terminate::constructorCall {
					skip: true,
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(
				Terminate::terminateCall {
					method: METHOD_DELEGATE_CALL,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(result.did_revert());
		assert_eq!(
			decode_error(result.data.as_ref()),
			"illegal to call this pre-compile via delegate call",
		);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn precompile_fails_for_indirect_delegate(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Terminate::constructorCall {
					skip: true,
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(
				Terminate::indirectDelegateTerminateCall { beneficiary: DJANGO_ADDR.0.into() }
					.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(result.did_revert());
		assert_eq!(
			decode_error(result.data.as_ref()),
			"illegal to call this pre-compile via delegate call",
		);
	});
}

/// In this test TerminateDelegator terminates itself by making a delegatecall to Terminate.
/// The SYSCALL terminate method shall work in this case because TerminateDelegator is created and
/// terminated in the same tx.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_passes_for_direct_delegate_same_tx(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	let (delegator_code, _) = compile_module_with_type("TerminateDelegator", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		if fixture_type == FixtureType::Resolc {
			// Need to pre-upload code for PVM
			let _ = <Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(ALICE.clone()),
				code.clone(),
				<BalanceOf<Test>>::MAX,
			);
			let _ = <Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(ALICE.clone()),
				delegator_code.clone(),
				<BalanceOf<Test>>::MAX,
			);
		}

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(125)
				.build_and_unwrap_contract();

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::delegateCallTerminateCall {
					value: alloy_core::primitives::U256::from(123_000_000u64),
					method: METHOD_SYSCALL,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!result.did_revert());

		let decoded =
			TerminateCaller::delegateCallTerminateCall::abi_decode_returns(&result.data).unwrap();
		let addr = H160::from_slice(decoded._1.as_slice());
		let delegator_addr = H160::from_slice(decoded._0.as_slice());

		assert_eq!(
			get_balance(&DJANGO),
			123 + min_balance,
			"unexpected django balance after terminate"
		);
		assert!(
			get_contract_checked(&addr).is_some(),
			"Terminate contract should still exist after terminate"
		);
		assert!(
			get_contract_checked(&delegator_addr).is_none(),
			"TerminateDelegator contract should not exist after terminate"
		);
	});
}

/// In this test TerminateDelegator terminates itself by making a delegatecall to Terminate.
/// The SYSCALL shall send funds from TerminateDelegator to the beneficiary but TerminateDelegator
/// shall not be truly terminated.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_passes_for_direct_delegate(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (delegator_code, _) = compile_module_with_type("TerminateDelegator", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.constructor_data(
				Terminate::constructorCall {
					skip: true,
					method: METHOD_SYSCALL,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_contract();
		let Contract { addr: delegator_addr, .. } =
			builder::bare_instantiate(Code::Upload(delegator_code.clone()))
				.native_value(123)
				.build_and_unwrap_contract();
		let account_delegator = <Test as Config>::AddressMapper::to_account_id(&delegator_addr);

		let result = builder::bare_call(delegator_addr)
			.data(
				TerminateDelegator::delegateCallTerminateCall {
					terminate_addr: addr.0.into(),
					method: METHOD_SYSCALL,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!result.did_revert());

		assert_eq!(
			get_balance(&DJANGO),
			123 + min_balance,
			"unexpected django balance after terminate"
		);
		assert_eq!(
			get_balance(&account_delegator),
			min_balance,
			"unexpected delegator balance after terminate"
		);
		assert!(
			get_contract_checked(&addr).is_some(),
			"Terminate contract should still exist after terminate"
		);
		assert!(
			get_contract_checked(&delegator_addr).is_some(),
			"TerminateDelegator contract should still exist after terminate"
		);
	});
}

#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[FixtureType::Solc, FixtureType::Resolc]
)]
fn terminate_shall_rollback_if_subsequent_frame_fails(
	caller_type: FixtureType,
	callee_type: FixtureType,
) {
	let (code, _) = compile_module_with_type("Terminate", callee_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", caller_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Terminate::constructorCall {
					skip: true,
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_contract();
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);

		assert!(get_contract_checked(&addr).is_some(), "contract does not exist after create");
		assert_eq!(get_balance(&account), 0, "unexpected contract balance after create");

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(125)
				.build_and_unwrap_contract();
		let caller_account = <Test as Config>::AddressMapper::to_account_id(&caller_addr);

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::revertAfterTerminateCall {
					terminate_addr: addr.0.into(),
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(result.did_revert(), "revertAfterTerminateCall did not revert");
		assert!(
			get_contract_checked(&addr).is_some(),
			"contract does not exist after reverted terminate"
		);
		assert_eq!(
			get_balance(&account),
			0,
			"unexpected contract balance after reverted terminate"
		);

		assert_eq!(get_balance(&DJANGO), 0, "unexpected DJANGO balance after reverted terminate");

		assert_eq!(
			get_balance(&caller_account),
			125 + min_balance,
			"unexpected caller balance after reverted terminate"
		);
	});
}

/// This test does the following in the same transaction:
/// 1. deploy Terminate contract
/// 2. terminate the Terminate contract
/// 3. send funds to the Terminate contract
/// The funds that were sent after termination shall be credited to the beneficiary.
/// Deploying an EVM contract from a PVM contract (or vice versa) is not supported.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[METHOD_PRECOMPILE, METHOD_SYSCALL]
)]
fn sent_funds_after_terminate_shall_be_credited_to_beneficiary_base_case(
	fixture_type: FixtureType,
	method: u8,
) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		if fixture_type == FixtureType::Resolc {
			// Need to pre-upload code for PVM
			let _ = <Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(ALICE.clone()),
				code.clone(),
				<BalanceOf<Test>>::MAX,
			);
		}
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(125)
				.build_and_unwrap_contract();
		let caller_account = <Test as Config>::AddressMapper::to_account_id(&caller_addr);

		assert_eq!(
			get_balance(&caller_account),
			125 + min_balance,
			"unexpected caller balance before terminate"
		);

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::sendFundsAfterTerminateAndCreateCall {
					value: alloy_core::primitives::U256::from(123_000_000u64),
					method,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(
			!result.did_revert(),
			"sendFundsAfterTerminateAndCreateCall reverted: {}",
			decode_error(&result.data)
		);
		let decoded =
			TerminateCaller::sendFundsAfterTerminateAndCreateCall::abi_decode_returns(&result.data)
				.unwrap();
		let addr = H160::from_slice(decoded.0.as_slice());
		assert!(get_contract_checked(&addr).is_none(), "contract still exists after terminate");
		assert_eq!(
			get_balance(&DJANGO),
			123 + min_balance,
			"unexpected DJANGO balance after terminate"
		);
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);
		assert_eq!(get_balance(&account), 0, "ucontract has balance after terminate");
	});
}

/// This test does *not* create and terminate the Terminate contract in the same transaction.
/// Therefore, the SYSCALL terminate method does not be transferred to beneficiary.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[FixtureType::Solc, FixtureType::Resolc]
)]
fn sent_funds_after_terminate_shall_be_credited_to_beneficiary_precompile(
	caller_type: FixtureType,
	callee_type: FixtureType,
) {
	let (code, _) = compile_module_with_type("Terminate", callee_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", caller_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Terminate::constructorCall {
					skip: true,
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_contract();
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);

		assert!(get_contract_checked(&addr).is_some(), "contract does not exist after create");
		assert_eq!(get_balance(&account), 0, "unexpected contract balance after create");

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(125)
				.build_and_unwrap_contract();
		let caller_account = <Test as Config>::AddressMapper::to_account_id(&caller_addr);

		assert_eq!(
			get_balance(&caller_account),
			125 + min_balance,
			"unexpected caller balance before terminate"
		);

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::sendFundsAfterTerminateCall {
					terminate_addr: addr.0.into(),
					value: alloy_core::primitives::U256::from(123_000_000u64),
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(
			!result.did_revert(),
			"sendFundsAfterTerminateCall reverted: {}",
			decode_error(&result.data)
		);
		assert!(
			result.data.is_empty(),
			"sendFundsAfterTerminateCall returned unexpected data: {:?}",
			result.data
		);
		assert!(get_contract_checked(&addr).is_none(), "contract still exists after terminate");
		assert_eq!(
			get_balance(&DJANGO),
			123 + min_balance,
			"unexpected DJANGO balance after terminate"
		);
		assert_eq!(get_balance(&account), 0, "contract has balance after terminate");
	});
}

/// This test does *not* create and terminate the Terminate contract in the same transaction.
/// Therefore, the SYSCALL terminate method does not be transferred to beneficiary.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[FixtureType::Solc, FixtureType::Resolc]
)]
fn sent_funds_after_terminate_shall_not_be_credited_to_beneficiary_syscall(
	caller_type: FixtureType,
	callee_type: FixtureType,
) {
	let (code, _) = compile_module_with_type("Terminate", callee_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", caller_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Terminate::constructorCall {
					skip: true,
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_contract();
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);

		assert!(get_contract_checked(&addr).is_some(), "contract does not exist after create");
		assert_eq!(get_balance(&account), 0, "unexpected contract balance after create");

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(125)
				.build_and_unwrap_contract();
		let caller_account = <Test as Config>::AddressMapper::to_account_id(&caller_addr);

		assert_eq!(
			get_balance(&caller_account),
			125 + min_balance,
			"unexpected caller balance before terminate"
		);

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::sendFundsAfterTerminateCall {
					terminate_addr: addr.0.into(),
					value: alloy_core::primitives::U256::from(123_000_000u64),
					method: METHOD_SYSCALL,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(
			!result.did_revert(),
			"sendFundsAfterTerminateCall reverted: {}",
			decode_error(&result.data)
		);
		assert!(
			result.data.is_empty(),
			"sendFundsAfterTerminateCall returned unexpected data: {:?}",
			result.data
		);
		assert!(get_contract_checked(&addr).is_some(), "contract does not exist after terminate");
		assert_eq!(get_balance(&DJANGO), 0, "unexpected DJANGO balance after terminate");
		assert_eq!(
			get_balance(&account),
			123 + min_balance,
			"unexpected contract balance after terminate"
		);
	});
}

#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[METHOD_SYSCALL, METHOD_PRECOMPILE],
	[METHOD_SYSCALL, METHOD_PRECOMPILE]
)]
fn terminate_twice(fixture_type: FixtureType, method1: u8, method2: u8) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		if fixture_type == FixtureType::Resolc {
			// Need to pre-upload code for PVM
			let _ = <Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(ALICE.clone()),
				code.clone(),
				<BalanceOf<Test>>::MAX,
			);
		}
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(125)
				.build_and_unwrap_contract();
		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::createAndTerminateTwiceCall {
					value: alloy_core::primitives::U256::from(123_000_000u64),
					method1,
					method2,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(
			!result.did_revert(),
			"createAndTerminateTwiceCall reverted: {}",
			decode_error(&result.data)
		);

		let decoded =
			TerminateCaller::createAndTerminateTwiceCall::abi_decode_returns(&result.data).unwrap();
		let addr = H160::from_slice(decoded.0.as_slice());
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);
		assert!(get_contract_checked(&addr).is_none(), "contract still exists after terminate");
		assert_eq!(get_balance(&account), 0, "unexpected contract balance after terminate");
		assert_eq!(
			get_balance(&DJANGO),
			123 + min_balance,
			"unexpected DJANGO balance after terminate"
		);
	});
}

#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[METHOD_SYSCALL, METHOD_PRECOMPILE]
)]
fn call_after_terminate_works(fixture_type: FixtureType, method: u8) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let expected_value = alloy_core::primitives::U256::from(0xDEADBEEFu64);

		if fixture_type == FixtureType::Resolc {
			// Need to pre-upload code for PVM
			let _ = <Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(ALICE.clone()),
				code.clone(),
				<BalanceOf<Test>>::MAX,
			);
		}
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code)).build_and_unwrap_contract();
		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::callAfterTerminateCall { value: expected_value, method }
					.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(
			!result.did_revert(),
			"callAfterTerminateCall reverted: {}",
			decode_error(&result.data)
		);

		let decoded =
			TerminateCaller::callAfterTerminateCall::abi_decode_returns(&result.data).unwrap();
		let addr = H160::from_slice(decoded._0.as_slice());
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);
		let value = decoded._1;
		assert_eq!(value, expected_value, "unexpected return value from callAfterTerminateCall");
		assert_eq!(get_balance(&account), 0, "unexpected contract balance after terminate");
		assert_eq!(get_balance(&DJANGO), 0, "unexpected DJANGO balance after terminate");
	});
}

/// Something on the contract account that the contract did not put there itself.
#[derive(Clone, Copy, Debug)]
enum Encumbrance {
	/// Nothing: the control case.
	None,
	/// A lock of the given amount placed by another pallet, as a vested transfer does.
	Lock(u128),
	/// A hold of the given amount under a reason other than the storage deposit.
	Hold(u128),
	/// A freeze of the given amount under a reason pallet-revive does not own.
	Freeze(u128),
	/// A consumer placed by another pallet without any lock, hold or freeze.
	Consumer,
}

/// A lock identifier pallet-revive does not own.
const FOREIGN_LOCK: [u8; 8] = *b"foreign ";

/// The balance a `Terminate` contract from [`encumbered_contract`] holds on top of the ED.
const SPENDABLE: u128 = 1_000;

/// An amount below one native unit, which only the dust of an account can hold.
const DUST: u32 = 123_456;

/// The account entry a terminated contract leaves behind: a plain account if `dust` is left on
/// it, otherwise none.
fn leftover_account_info(dust: u32) -> Option<AccountInfo<Test>> {
	(dust != 0).then(|| AccountInfo { account_type: AccountType::EOA, dust })
}

fn storage_hold() -> RuntimeHoldReason {
	HoldReason::StorageDepositReserve.into()
}

fn foreign_hold() -> RuntimeHoldReason {
	pallet_dummy::HoldReason::Foreign.into()
}

fn foreign_freeze() -> RuntimeFreezeReason {
	pallet_dummy::FreezeReason::Foreign.into()
}

fn terminate_constructor(skip: bool, method: u8) -> Vec<u8> {
	Terminate::constructorCall { skip, method, beneficiary: DJANGO_ADDR.0.into() }.abi_encode()
}

/// Deploy a `Terminate` contract with [`SPENDABLE`] on top of the ED and apply `encumbrance`.
///
/// The beneficiary and the payout recipient exist already, so that transfers to them do not
/// charge their ED to the origin.
fn encumbered_contract(fixture_type: FixtureType, encumbrance: Encumbrance) -> Contract<Test> {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
	let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
	let _ = <Test as Config>::Currency::set_balance(&BOB, 1_000_000);

	let contract = builder::bare_instantiate(Code::Upload(code))
		.constructor_data(terminate_constructor(true, METHOD_PRECOMPILE))
		.build_and_unwrap_contract();

	let _ = <Test as Config>::Currency::set_balance(
		&contract.account_id,
		Contracts::min_balance() + SPENDABLE,
	);
	match encumbrance {
		Encumbrance::None => {},
		Encumbrance::Lock(amount) => {
			Balances::set_lock(FOREIGN_LOCK, &contract.account_id, amount, WithdrawReasons::all())
		},
		Encumbrance::Hold(amount) => {
			assert_ok!(Balances::hold(&foreign_hold(), &contract.account_id, amount));
		},
		Encumbrance::Freeze(amount) => {
			assert_ok!(Balances::set_freeze(&foreign_freeze(), &contract.account_id, amount));
		},
		Encumbrance::Consumer => {
			assert_ok!(System::inc_consumers(&contract.account_id));
		},
	}
	contract
}

fn call_terminate(addr: H160, method: u8) -> crate::ExecReturnValue {
	builder::bare_call(addr)
		.data(Terminate::terminateCall { method, beneficiary: DJANGO_ADDR.0.into() }.abi_encode())
		.build_and_unwrap_result()
}

/// `System.terminate` succeeds and deletes the contract despite encumbrances the contract did
/// not create. Only what the encumbrance pins stays on the account.
///
/// The storage deposit is refunded to the origin before the payout, as far as the freeze
/// allows. A lock the free balance covers leaves the whole deposit to the origin: a lock of 1
/// only keeps the ED on the account, a lock of 500 also comes out of the payout. Refunding after
/// the payout would instead leave the hold to cover the lock of 500 and take it from the origin.
/// A lock of 1,000,000 pins the whole account: nothing is refunded or paid out. A freeze behaves
/// like a lock of the same amount. A foreign hold stays in place and only the free balance is paid
/// out.
///
/// See <https://github.com/paritytech/polkadot-sdk/issues/13017>.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[
		Encumbrance::None,
		Encumbrance::Lock(1),
		Encumbrance::Lock(500),
		Encumbrance::Lock(1_000_000),
		Encumbrance::Freeze(1),
		Encumbrance::Freeze(500),
		Encumbrance::Freeze(1_000_000),
		Encumbrance::Hold(1),
		Encumbrance::Consumer,
	]
)]
fn precompile_terminate_with_encumbered_balance(
	fixture_type: FixtureType,
	encumbrance: Encumbrance,
) {
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, encumbrance);
		let ed = Contracts::min_balance();
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let code_deposit = get_code_deposit(&get_contract(&addr).code_hash);
		let alice_before = get_balance(&ALICE);
		let django_before = get_balance(&DJANGO);

		let result = call_terminate(addr, METHOD_PRECOMPILE);

		// The ED of the account was not paid in this transaction, so it stays on the account.
		let (refunded, paid_out, left) = match encumbrance {
			Encumbrance::None => (deposit, SPENDABLE, ed),
			Encumbrance::Lock(frozen) | Encumbrance::Freeze(frozen) if frozen <= ed + SPENDABLE => {
				let pinned = frozen.max(ed);
				(deposit, ed + SPENDABLE - pinned, pinned)
			},
			Encumbrance::Lock(_) | Encumbrance::Freeze(_) => (0, 0, ed + SPENDABLE + deposit),
			Encumbrance::Hold(amount) => (deposit, SPENDABLE - amount, ed + amount),
			Encumbrance::Consumer => (deposit, SPENDABLE, ed),
		};
		assert!(!result.did_revert(), "terminate must succeed with {encumbrance:?}");
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(get_balance(&DJANGO) - django_before, paid_out, "beneficiary payout");
		assert_eq!(
			get_balance(&ALICE) - alice_before,
			refunded + code_deposit,
			"origin must get the storage deposit back",
		);
		assert_eq!(
			get_balance_on_hold(&storage_hold(), &account_id),
			deposit - refunded,
			"only the part the freeze needs stays on hold",
		);
		assert_eq!(Balances::total_balance(&account_id), left, "balance left on the account");
		match encumbrance {
			Encumbrance::Hold(amount) => assert_eq!(
				get_balance_on_hold(&foreign_hold(), &account_id),
				amount,
				"the foreign hold must stay in place",
			),
			Encumbrance::Freeze(amount) => assert_eq!(
				Balances::balance_frozen(&foreign_freeze(), &account_id),
				amount,
				"the foreign freeze must stay in place",
			),
			Encumbrance::Consumer => {
				assert_eq!(System::consumers(&account_id), 1, "the foreign consumer must stay")
			},
			Encumbrance::None | Encumbrance::Lock(_) => {},
		}
	});
}

/// Funds that arrive after `System.terminate` go to the beneficiary as long as the balance covers
/// the lock or freeze.
///
/// The ED is 50 and the late funds are either below it or above it. The sweep sends everything
/// above the ED and what an encumbrance pins, before the ED is burned. Without an encumbrance the
/// burn then reaps the account, so nothing is left. An encumbrance keeps the account alive, so the
/// ED is kept, and the sweep still sent the whole late amount. A lock or freeze of 1,000,000 is
/// more than the whole balance: the sweep sends nothing and the late funds stay on the account.
/// Late funds that are not a multiple of the native-to-EVM ratio carry dust. No encumbrance
/// applies to the dust, so the sweep always sends it and the account keeps no entry for it.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[
		Encumbrance::None,
		Encumbrance::Lock(500),
		Encumbrance::Lock(1_000_000),
		Encumbrance::Freeze(500),
		Encumbrance::Freeze(1_000_000),
		Encumbrance::Hold(1),
		Encumbrance::Consumer,
	],
	[(43, 0), (57, 0), (43, DUST)]
)]
fn precompile_terminate_with_encumbered_balance_and_late_funds(
	fixture_type: FixtureType,
	encumbrance: Encumbrance,
	(late, late_dust): (u128, u32),
) {
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, encumbrance);
		let ed = Contracts::min_balance();
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				// Sending dust burns one more unit.
				.native_value(late + 1)
				.build_and_unwrap_contract();
		let django_before = get_balance(&DJANGO);
		let django_evm_before = Pallet::<Test>::evm_balance(&DJANGO_ADDR);

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::sendFundsAfterTerminateCall {
					terminate_addr: addr.0.into(),
					value: alloy_core::primitives::U256::from_limbs(evm_value(late, late_dust).0),
					method: METHOD_PRECOMPILE,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		// The ED of the account was not paid in this transaction, so it stays on the account.
		let (paid_out, swept, left) = match encumbrance {
			Encumbrance::None => (SPENDABLE, late, ed),
			Encumbrance::Lock(frozen) | Encumbrance::Freeze(frozen) if frozen <= ed + SPENDABLE => {
				let pinned = frozen.max(ed);
				(ed + SPENDABLE - pinned, late, pinned)
			},
			Encumbrance::Lock(_) | Encumbrance::Freeze(_) => {
				(0, 0, ed + SPENDABLE + deposit + late)
			},
			Encumbrance::Hold(amount) => (SPENDABLE - amount, late, ed + amount),
			Encumbrance::Consumer => (SPENDABLE, late, ed),
		};
		assert!(!result.did_revert(), "call must succeed: {}", decode_error(&result.data));
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(
			get_balance(&DJANGO) - django_before,
			paid_out + swept,
			"beneficiary gets the payout and the late funds the encumbrance does not pin",
		);
		assert_eq!(
			Pallet::<Test>::evm_balance(&DJANGO_ADDR) - django_evm_before,
			evm_value(paid_out + swept, late_dust),
			"beneficiary gets the dust of the late funds as well",
		);
		assert_eq!(Balances::total_balance(&account_id), left, "balance left on the account");
		assert_eq!(AccountInfoOf::<Test>::get(addr), None, "no dust is left on the account");
		match encumbrance {
			Encumbrance::None => {},
			Encumbrance::Lock(amount) => assert!(
				Balances::locks(&account_id)
					.iter()
					.any(|lock| lock.id == FOREIGN_LOCK && lock.amount == amount),
				"the foreign lock must stay in place",
			),
			Encumbrance::Hold(amount) => assert_eq!(
				get_balance_on_hold(&foreign_hold(), &account_id),
				amount,
				"the foreign hold must stay in place",
			),
			Encumbrance::Freeze(amount) => assert_eq!(
				Balances::balance_frozen(&foreign_freeze(), &account_id),
				amount,
				"the foreign freeze must stay in place",
			),
			Encumbrance::Consumer => {
				assert_eq!(System::consumers(&account_id), 1, "the foreign consumer must stay")
			},
		}
	});
}

/// Funds that arrive after `System.terminate` stay on the account if sending them fails. Here the
/// beneficiary does not exist and the deposit limit does not cover the ED that creating it
/// charges, as in #13039.
///
/// The ED is 50. The ED stays with the late funds, with or without a lock or freeze of 1, so the
/// balance of the address is exactly the late funds. This includes late funds that are not a
/// multiple of the native-to-EVM ratio: their dust stays on the account as well, also when it is
/// all that is left above the ED.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[Encumbrance::None, Encumbrance::Lock(1), Encumbrance::Freeze(1)],
	[(43, 0), (57, 0), (43, DUST), (0, DUST)]
)]
fn precompile_terminate_when_late_funds_cannot_be_sent(
	fixture_type: FixtureType,
	encumbrance: Encumbrance,
	(late, late_dust): (u128, u32),
) {
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, encumbrance);
		let ed = Contracts::min_balance();
		// Nothing to pay out when `System.terminate` is called. The payout would create the
		// beneficiary already.
		let _ = <Test as Config>::Currency::set_balance(&account_id, ed);
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let code_deposit = get_code_deposit(&get_contract(&addr).code_hash);
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				// Sending dust burns one more unit.
				.native_value(late + 1)
				.build_and_unwrap_contract();
		let beneficiary = H160::from([0x42u8; 20]);
		let beneficiary_account = <Test as Config>::AddressMapper::to_account_id(&beneficiary);
		let alice_before = get_balance(&ALICE);

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::sendFundsAfterTerminateCall {
					terminate_addr: addr.0.into(),
					value: alloy_core::primitives::U256::from_limbs(evm_value(late, late_dust).0),
					method: METHOD_PRECOMPILE,
					beneficiary: beneficiary.0.into(),
				}
				.abi_encode(),
			)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: 0,
			})
			.build_and_unwrap_result();

		assert!(!result.did_revert(), "call must succeed: {}", decode_error(&result.data));
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(get_balance(&beneficiary_account), 0, "beneficiary must not be created");
		assert_eq!(
			get_balance(&ALICE) - alice_before,
			deposit + code_deposit,
			"origin must get the storage deposit back",
		);
		assert_eq!(Balances::total_balance(&account_id), ed + late, "the ED stays");
		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(late, late_dust), "late funds");
		assert_eq!(AccountInfoOf::<Test>::get(addr), leftover_account_info(late_dust));
	});
}

/// The contract pays out `address(this).balance` before it calls `System.terminate` under a
/// lock. The free balance then no longer covers the lock, so the part of the storage deposit
/// that the lock needs stays on hold and only the rest is refunded. What stays behind is exactly
/// the locked amount, so only the one who placed the lock loses anything.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn precompile_terminate_after_payout_refunds_partially(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, Encumbrance::None);
		let ed = Contracts::min_balance();
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let code_deposit = get_code_deposit(&get_contract(&addr).code_hash);
		// Covered by the ED and half of the storage deposit once the balance is paid out.
		let lock = ed + deposit / 2;
		Balances::set_lock(FOREIGN_LOCK, &account_id, lock, WithdrawReasons::all());
		let alice_before = get_balance(&ALICE);
		let django_before = get_balance(&DJANGO);

		let result = builder::bare_call(addr)
			.data(
				Terminate::payoutAndTerminateCall {
					to: BOB_ADDR.0.into(),
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		let refunded = deposit - deposit / 2;
		assert!(!result.did_revert(), "terminate must succeed: {}", decode_error(&result.data));
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(get_balance(&DJANGO), django_before, "nothing is left to pay out");
		assert_eq!(get_balance(&ALICE) - alice_before, refunded + code_deposit);
		assert_eq!(get_balance_on_hold(&storage_hold(), &account_id), deposit / 2);
		assert_eq!(Balances::total_balance(&account_id), lock, "only the locked amount stays");
	});
}

/// `SELFDESTRUCT` of a contract created in the same transaction deletes it even under a lock.
/// The balance moves to the beneficiary when the opcode executes, and the lock keeps the ED on
/// the account.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_same_tx_with_lock(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let ed = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
		if fixture_type == FixtureType::Resolc {
			// Need to pre-upload code for PVM
			assert_ok!(<Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(ALICE.clone()),
				code,
				<BalanceOf<Test>>::MAX,
			));
		}
		let Contract { addr: caller_addr, account_id: caller_account } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(SPENDABLE)
				.build_and_unwrap_contract();

		// Lock the account the caller is about to create. A lock needs an existing account, and
		// instantiation takes it over.
		let addr = create1(&caller_addr, System::account_nonce(&caller_account).into());
		let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
		let _ = <Test as Config>::Currency::set_balance(&account_id, ed);
		Balances::set_lock(FOREIGN_LOCK, &account_id, 1, WithdrawReasons::all());
		let django_before = get_balance(&DJANGO);

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::createAndTerminateCall {
					value: alloy_core::primitives::U256::from_limbs(
						Pallet::<Test>::convert_native_to_evm(SPENDABLE).0,
					),
					method: METHOD_SYSCALL,
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(
			!result.did_revert(),
			"createAndTerminate reverted: {}",
			decode_error(&result.data)
		);
		let created =
			TerminateCaller::createAndTerminateCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(H160::from_slice(created.as_slice()), addr);
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(get_balance(&DJANGO) - django_before, SPENDABLE);
		assert_eq!(Balances::total_balance(&account_id), ed, "the lock keeps the ED");
	});
}

/// `SELFDESTRUCT` of a pre-existing contract under a lock keeps EIP-6780 semantics: the balance
/// moves to the beneficiary, and the contract keeps its code and its storage deposit.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_pre_existing_with_lock(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, Encumbrance::Lock(1));
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let code_hash = get_contract(&addr).code_hash;
		let refcount = CodeInfoOf::<Test>::get(code_hash).unwrap().refcount();
		let django_before = get_balance(&DJANGO);

		let result = call_terminate(addr, METHOD_SYSCALL);

		assert!(!result.did_revert());
		assert!(get_contract_checked(&addr).is_some(), "contract must stay");
		assert_eq!(get_balance(&DJANGO) - django_before, SPENDABLE);
		assert_eq!(get_balance_on_hold(&storage_hold(), &account_id), deposit);

		// The code is kept: the contract still runs it and holds its reference.
		let result = builder::bare_call(addr)
			.data(Terminate::echoCall { value: 7.try_into().unwrap() }.abi_encode())
			.build_and_unwrap_result();
		assert!(!result.did_revert());
		let echoed = Terminate::echoCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(echoed, alloy_core::primitives::U256::from(7));
		assert_eq!(get_contract(&addr).code_hash, code_hash);
		assert_eq!(CodeInfoOf::<Test>::get(code_hash).unwrap().refcount(), refcount);
	});
}

/// A lock can keep the account of a terminated contract alive as a plain account. A contract
/// deployed to the same address later takes it over.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn redeploy_onto_leftover_account(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, Encumbrance::Lock(1));
		assert!(!call_terminate(addr, METHOD_PRECOMPILE).did_revert());
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(Balances::total_balance(&account_id), Contracts::min_balance());

		// The deletion queue has to clear the old contract's deposit bookkeeping first.
		Contracts::on_idle(System::block_number(), Weight::MAX);

		let redeployed = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(terminate_constructor(true, METHOD_PRECOMPILE))
			.build_and_unwrap_contract();

		assert_eq!(redeployed.addr, addr);
		let result = builder::bare_call(addr)
			.data(Terminate::echoCall { value: 7.try_into().unwrap() }.abi_encode())
			.build_and_unwrap_result();
		assert!(!result.did_revert());
		let echoed = Terminate::echoCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(echoed, alloy_core::primitives::U256::from(7));
	});
}

/// A contract that terminates to itself with nothing but dust above the ED leaves the ED and the
/// dust on the account. A contract deployed to the same address later takes over both, without
/// minting another ED.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn redeploy_onto_leftover_dust(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, Encumbrance::None);
		set_balance_with_dust(&addr, BalanceWithDust::new_unchecked::<Test>(0, DUST));
		let result = builder::bare_call(addr)
			.data(
				Terminate::terminateCall { method: METHOD_PRECOMPILE, beneficiary: addr.0.into() }
					.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!result.did_revert(), "call must succeed: {}", decode_error(&result.data));
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(Balances::total_balance(&account_id), Contracts::min_balance());
		assert_eq!(AccountInfoOf::<Test>::get(addr), leftover_account_info(DUST));

		// The deletion queue has to clear the old contract's deposit bookkeeping first.
		Contracts::on_idle(System::block_number(), Weight::MAX);

		let redeployed = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(terminate_constructor(true, METHOD_PRECOMPILE))
			.build_and_unwrap_contract();

		assert_eq!(redeployed.addr, addr);
		assert!(get_contract_checked(&addr).is_some(), "contract must be deployed");
		assert_eq!(
			Pallet::<Test>::evm_balance(&addr),
			evm_value(0, DUST),
			"the contract has the dust and no second ED",
		);
	});
}

/// Fund the account `OnBurn` resolves to, so that burned amounts below the ED reach it as well,
/// and return its balance.
fn fund_burn_destination() -> u128 {
	let _ = <Test as Config>::Currency::set_balance(&BurnDestination::get(), 1_000_000);
	get_balance(&BurnDestination::get())
}

/// The amount `OnBurn` received since [`fund_burn_destination`] returned `before`.
fn burned(before: u128) -> u128 {
	get_balance(&BurnDestination::get()) - before
}

/// `System.terminate` with the contract itself as the beneficiary deletes the contract and leaves
/// its balance on the account, including funds that arrive after the call, as in EIP-8246.
/// Nothing is burned through `OnBurn`. The ED is 50. With a zero balance the ED is burned and the
/// account is reaped. With any other balance the ED stays with it, so the balance of the address
/// does not change apart from the late funds. This includes a balance that is not a multiple of
/// the native-to-EVM ratio, whose dust stays as well, also when it is all there is above the ED.
/// Under a lock of 500 the ED stays as well.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[
		(Encumbrance::None, 0, 0, 0, 50),
		(Encumbrance::None, 43, 0, 0, 50 + 43),
		(Encumbrance::None, 43, 7, 0, 50 + 50),
		(Encumbrance::None, 57, 0, 0, 50 + 57),
		(Encumbrance::None, 43, 0, DUST, 50 + 43),
		(Encumbrance::None, 0, 0, DUST, 50),
		(Encumbrance::Lock(500), SPENDABLE, 7, 0, 50 + SPENDABLE + 7),
		(Encumbrance::Lock(500), SPENDABLE, 7, DUST, 50 + SPENDABLE + 7),
	]
)]
fn precompile_terminate_to_itself_keeps_balance(
	fixture_type: FixtureType,
	(encumbrance, spendable, late, dust, left): (Encumbrance, u128, u128, u32, u128),
) {
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, encumbrance);
		set_balance_with_dust(&addr, BalanceWithDust::new_unchecked::<Test>(spendable, dust));
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let code_deposit = get_code_deposit(&get_contract(&addr).code_hash);
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(late)
				.build_and_unwrap_contract();
		let burned_before = fund_burn_destination();
		let alice_before = get_balance(&ALICE);

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::sendFundsAfterTerminateCall {
					terminate_addr: addr.0.into(),
					value: alloy_core::primitives::U256::from_limbs(
						Pallet::<Test>::convert_native_to_evm(late).0,
					),
					method: METHOD_PRECOMPILE,
					beneficiary: addr.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		// The lock pins more than the ED, so the contract sees only what is left above the lock.
		let seen = match encumbrance {
			Encumbrance::Lock(lock) => left - lock,
			_ => spendable + late,
		};
		assert!(!result.did_revert(), "call must succeed: {}", decode_error(&result.data));
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(burned(burned_before), 0, "nothing is burned");
		assert_eq!(Balances::total_balance(&account_id), left, "balance left on the account");
		assert_eq!(System::account_exists(&account_id), left != 0, "reaped only when empty");
		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(seen, dust), "balance of addr");
		assert_eq!(AccountInfoOf::<Test>::get(addr), leftover_account_info(dust));
		assert_eq!(
			get_balance(&ALICE) - alice_before,
			deposit + code_deposit,
			"origin must get the storage deposit back",
		);
	});
}

/// A contract created in the same transaction that terminates with itself as the beneficiary,
/// through `System.terminate` or `SELFDESTRUCT`, is deleted and its balance stays on the account
/// together with the ED, as in EIP-8246. This includes the dust of a balance that is not a
/// multiple of the native-to-EVM ratio. With a zero balance the account is reaped.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[METHOD_PRECOMPILE, METHOD_SYSCALL],
	[(0, 0), (SPENDABLE, 0), (SPENDABLE, DUST), (0, DUST)]
)]
fn same_tx_terminate_to_itself_keeps_balance(
	fixture_type: FixtureType,
	method: u8,
	(value, dust): (u128, u32),
) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		if fixture_type == FixtureType::Resolc {
			// Need to pre-upload code for PVM
			assert_ok!(<Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(ALICE.clone()),
				code,
				<BalanceOf<Test>>::MAX,
			));
		}
		let Contract { addr: caller_addr, account_id: caller_account } =
			builder::bare_instantiate(Code::Upload(caller_code))
				// Sending dust burns one more unit.
				.native_value(SPENDABLE + 1)
				.build_and_unwrap_contract();
		let addr = create1(&caller_addr, System::account_nonce(&caller_account).into());
		let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
		let burned_before = fund_burn_destination();

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::createAndTerminateCall {
					value: alloy_core::primitives::U256::from_limbs(evm_value(value, dust).0),
					method,
					beneficiary: addr.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		let left = if value == 0 && dust == 0 { 0 } else { Contracts::min_balance() + value };
		assert!(!result.did_revert(), "call must succeed: {}", decode_error(&result.data));
		let created =
			TerminateCaller::createAndTerminateCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(H160::from_slice(created.as_slice()), addr);
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(burned(burned_before), 0, "nothing is burned");
		assert_eq!(Balances::total_balance(&account_id), left, "the balance stays with the ED");
		assert_eq!(System::account_exists(&account_id), left != 0, "reaped only when empty");
		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(value, dust), "balance of addr");
		assert_eq!(AccountInfoOf::<Test>::get(addr), leftover_account_info(dust));
	});
}

/// `SELFDESTRUCT` of a pre-existing contract with itself as the beneficiary changes nothing, as
/// in EIP-6780: the contract stays, nothing is burned and the balance and deposit stay.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_pre_existing_to_itself_changes_nothing(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, Encumbrance::None);
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let total = Balances::total_balance(&account_id);
		let burned_before = fund_burn_destination();

		let result = builder::bare_call(addr)
			.data(
				Terminate::terminateCall { method: METHOD_SYSCALL, beneficiary: addr.0.into() }
					.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(!result.did_revert(), "call must succeed: {}", decode_error(&result.data));
		assert!(get_contract_checked(&addr).is_some(), "contract must stay");
		assert_eq!(burned(burned_before), 0, "nothing is burned");
		assert_eq!(Balances::total_balance(&account_id), total, "the balance stays");
		assert_eq!(get_balance_on_hold(&storage_hold(), &account_id), deposit);
	});
}

/// A contract terminated twice in one transaction sends the funds that arrive afterwards to the
/// beneficiary it named last. A pre-existing contract calls `System.terminate` with `DJANGO` and
/// runs `SELFDESTRUCT` with itself as the beneficiary, in either order, and then receives late
/// funds. They stay on the account with the ED if it named itself last, as in EIP-8246, and go to
/// `DJANGO` otherwise. Either way the contract is deleted and its deposit is refunded once.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn terminate_twice_late_funds_stay_or_go_to_last_beneficiary(
	fixture_type: FixtureType,
	itself_last: bool,
) {
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	let late = 7;
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, Encumbrance::None);
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let code_deposit = get_code_deposit(&get_contract(&addr).code_hash);
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(late)
				.build_and_unwrap_contract();
		let burned_before = fund_burn_destination();
		let alice_before = get_balance(&ALICE);
		let django_before = get_balance(&DJANGO);

		let to_django = (METHOD_PRECOMPILE, DJANGO_ADDR.0.into());
		let to_itself = (METHOD_SYSCALL, addr.0.into());
		let ((method1, beneficiary1), (method2, beneficiary2)) =
			if itself_last { (to_django, to_itself) } else { (to_itself, to_django) };
		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::terminateTwiceAndSendFundsCall {
					terminate_addr: addr.0.into(),
					value: alloy_core::primitives::U256::from_limbs(
						Pallet::<Test>::convert_native_to_evm(late).0,
					),
					method1,
					beneficiary1,
					method2,
					beneficiary2,
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		let ed = Contracts::min_balance();
		// The ED of the account was not paid in this transaction, so it stays on the account.
		let (to_beneficiary, left, seen) =
			if itself_last { (SPENDABLE, ed + late, late) } else { (SPENDABLE + late, ed, 0) };
		assert!(!result.did_revert(), "call must succeed: {}", decode_error(&result.data));
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(get_balance(&DJANGO) - django_before, to_beneficiary, "beneficiary payout");
		assert_eq!(burned(burned_before), 0, "nothing is burned");
		assert_eq!(Balances::total_balance(&account_id), left, "balance left on the account");
		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(seen, 0), "balance of addr");
		assert_eq!(
			get_balance(&ALICE) - alice_before,
			deposit + code_deposit,
			"origin must get the storage deposit back once",
		);
	});
}

/// Only the first `System.terminate` of a contract refunds its storage deposit. Terminating it
/// twice in one call must still report that refund once.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn precompile_terminate_twice_reports_refund_once(fixture_type: FixtureType) {
	let storage_deposit = |data: Vec<u8>| {
		ExtBuilder::default().build().execute_with(|| {
			let Contract { addr, .. } = encumbered_contract(fixture_type, Encumbrance::None);
			let result = builder::bare_call(addr).data(data).build();
			assert!(!result.result.unwrap().did_revert());
			result.storage_deposit
		})
	};

	let once = storage_deposit(
		Terminate::terminateCall { method: METHOD_PRECOMPILE, beneficiary: DJANGO_ADDR.0.into() }
			.abi_encode(),
	);
	let twice = storage_deposit(
		Terminate::terminateTwiceCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode(),
	);

	assert!(matches!(once, StorageDeposit::Refund(amount) if amount > 0), "{once:?}");
	assert_eq!(twice, once);
}

fn terminate_then_selfdestruct(via_delegate_call: bool) -> Vec<u8> {
	Terminate::terminateThenSelfdestructCall {
		beneficiary: DJANGO_ADDR.0.into(),
		viaDelegateCall: via_delegate_call,
	}
	.abi_encode()
}

/// Call the pre-existing contract from [`encumbered_contract`] with `data`, which terminates it,
/// and check that it is deleted and its storage deposit is refunded exactly once.
fn terminate_pre_existing(fixture_type: FixtureType, data: Vec<u8>) {
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, account_id } = encumbered_contract(fixture_type, Encumbrance::None);
		let deposit = get_balance_on_hold(&storage_hold(), &account_id);
		let code_deposit = get_code_deposit(&get_contract(&addr).code_hash);
		let alice_before = get_balance(&ALICE);
		let django_before = get_balance(&DJANGO);

		let result = builder::bare_call(addr).data(data).build();
		let output = result.result.unwrap();

		assert!(!output.did_revert(), "terminate must succeed: {}", decode_error(&output.data));
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(get_balance(&DJANGO) - django_before, SPENDABLE, "beneficiary payout");
		assert_eq!(
			get_balance(&ALICE) - alice_before,
			deposit + code_deposit,
			"origin must get the storage deposit back once",
		);
		assert_eq!(get_balance_on_hold(&storage_hold(), &account_id), 0);
		// The ED of the account was not paid in this transaction, so it stays on the account.
		assert_eq!(
			Balances::total_balance(&account_id),
			Contracts::min_balance(),
			"only the ED is left on the account",
		);
		assert_eq!(result.storage_deposit, StorageDeposit::Refund(deposit));
	})
}

/// `System.terminate` followed by `SELFDESTRUCT` deletes a pre-existing contract, whether the
/// `SELFDESTRUCT` runs in the same frame or in a delegate call. The `SELFDESTRUCT` must not turn
/// the termination into one that only applies to a contract created in the same transaction: the
/// deposit was already refunded when `System.terminate` was called.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn precompile_terminate_then_syscall_pre_existing(
	fixture_type: FixtureType,
	via_delegate_call: bool,
) {
	terminate_pre_existing(fixture_type, terminate_then_selfdestruct(via_delegate_call));
}

/// `SELFDESTRUCT` in a delegate call followed by `System.terminate` deletes a pre-existing
/// contract. The `SELFDESTRUCT` schedules a termination that only applies to a contract created in
/// the same transaction. The later `System.terminate` makes it unconditional and refunds the
/// deposit once.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_then_precompile_terminate_pre_existing(fixture_type: FixtureType) {
	terminate_pre_existing(
		fixture_type,
		Terminate::selfdestructThenTerminateCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode(),
	);
}

/// `System.terminate` followed by `SELFDESTRUCT` deletes a contract created in the same
/// transaction, with the same balances and storage deposit as `System.terminate` alone.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn precompile_terminate_then_syscall_same_tx(fixture_type: FixtureType, via_delegate_call: bool) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	let value = alloy_core::primitives::U256::from_limbs(
		Pallet::<Test>::convert_native_to_evm(SPENDABLE).0,
	);
	let terminate = |data: Vec<u8>| {
		ExtBuilder::default().build().execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
			let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
			if fixture_type == FixtureType::Resolc {
				// Need to pre-upload code for PVM
				assert_ok!(<Pallet<Test>>::upload_code(
					RuntimeOrigin::signed(ALICE.clone()),
					code.clone(),
					<BalanceOf<Test>>::MAX,
				));
			}
			let Contract { addr: caller_addr, .. } =
				builder::bare_instantiate(Code::Upload(caller_code.clone()))
					.native_value(SPENDABLE)
					.build_and_unwrap_contract();
			let alice_before = get_balance(&ALICE);
			let django_before = get_balance(&DJANGO);

			let result = builder::bare_call(caller_addr).data(data).build();
			let output = result.result.unwrap();

			assert!(!output.did_revert(), "terminate must succeed: {}", decode_error(&output.data));
			let created =
				TerminateCaller::createAndTerminateCall::abi_decode_returns(&output.data).unwrap();
			let addr = H160::from_slice(created.as_slice());
			let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
			assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
			assert_eq!(get_balance(&DJANGO) - django_before, SPENDABLE, "beneficiary payout");
			assert_eq!(Balances::total_balance(&account_id), 0, "nothing is left on the account");
			// Signed: with PVM the pre-uploaded code is removed and its deposit refunded.
			(result.storage_deposit, get_balance(&ALICE) as i128 - alice_before as i128)
		})
	};

	let once = terminate(
		TerminateCaller::createAndTerminateCall {
			value,
			method: METHOD_PRECOMPILE,
			beneficiary: DJANGO_ADDR.0.into(),
		}
		.abi_encode(),
	);
	let then_syscall = terminate(
		TerminateCaller::createAndTerminateThenSelfdestructCall {
			value,
			beneficiary: DJANGO_ADDR.0.into(),
			viaDelegateCall: via_delegate_call,
		}
		.abi_encode(),
	);

	assert_eq!(then_syscall, once);
}

/// The refcount of every stored code.
fn code_infos() -> alloc::collections::BTreeMap<H256, u64> {
	CodeInfoOf::<Test>::iter().map(|(hash, info)| (hash, info.refcount())).collect()
}

/// `SELFDESTRUCT` in the constructor of a top-level instantiation deletes the contract it
/// creates. The value goes to the beneficiary and every deposit goes back to the origin.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_in_top_level_constructor_deletes_contract(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
		let code_infos_before = code_infos();
		let alice_before = get_balance(&ALICE);
		let django_before = get_balance(&DJANGO);

		let result = builder::bare_instantiate(Code::Upload(code))
			.native_value(SPENDABLE)
			.constructor_data(terminate_constructor(false, METHOD_SYSCALL))
			.build();
		let output = result.result.unwrap();

		assert!(!output.result.did_revert(), "instantiate must succeed");
		let account_id = <Test as Config>::AddressMapper::to_account_id(&output.addr);
		assert!(get_contract_checked(&output.addr).is_none(), "contract must be deleted");
		assert_eq!(get_balance(&DJANGO) - django_before, SPENDABLE, "beneficiary payout");
		assert_eq!(Balances::total_balance(&account_id), 0, "nothing is left on the account");
		assert_eq!(
			alice_before - get_balance(&ALICE),
			SPENDABLE,
			"origin must only pay the value it sent",
		);
		assert_eq!(code_infos(), code_infos_before, "no code reference stays behind");
	});
}

/// `SELFDESTRUCT` in the constructor of a contract created by another contract deletes it. With
/// EVM the termination is scheduled while the new contract still points at the init code, so the
/// teardown has to release the runtime code the constructor returns. No code and no deposit stay
/// behind.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn syscall_in_nested_constructor_deletes_contract(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(SPENDABLE)
				.build_and_unwrap_contract();
		let code_infos_before = code_infos();
		let alice_before = get_balance(&ALICE);
		let django_before = get_balance(&DJANGO);
		if fixture_type == FixtureType::Resolc {
			// Need to pre-upload code for PVM. Nothing else references it, so the teardown
			// removes it again and refunds its deposit.
			assert_ok!(<Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(ALICE.clone()),
				code,
				<BalanceOf<Test>>::MAX,
			));
		}

		let result = builder::bare_call(caller_addr)
			.data(
				TerminateCaller::createAndSelfdestructInConstructorCall {
					value: alloy_core::primitives::U256::from_limbs(
						Pallet::<Test>::convert_native_to_evm(SPENDABLE).0,
					),
					beneficiary: DJANGO_ADDR.0.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		assert!(!result.did_revert(), "call must succeed: {}", decode_error(&result.data));
		let created = TerminateCaller::createAndSelfdestructInConstructorCall::abi_decode_returns(
			&result.data,
		)
		.unwrap();
		let addr = H160::from_slice(created.as_slice());
		let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
		assert!(get_contract_checked(&addr).is_none(), "contract must be deleted");
		assert_eq!(get_balance(&DJANGO) - django_before, SPENDABLE, "beneficiary payout");
		assert_eq!(Balances::total_balance(&account_id), 0, "nothing is left on the account");
		assert_eq!(code_infos(), code_infos_before, "no code reference stays behind");
		assert_eq!(get_balance(&ALICE), alice_before, "origin must get every deposit back");
	});
}

/// How `RedeployFactory` deploys its child.
enum ChildCreation {
	/// CREATE2 with a fixed salt.
	Create2,
	/// CREATE1.
	Create1,
}

/// `RedeployFactory` and `RedeployChild` compiled for one backend.
struct Redeploy {
	factory_code: Vec<u8>,
	child_code: Vec<u8>,
	fixture_type: FixtureType,
	creation: ChildCreation,
}

impl Redeploy {
	fn compile(fixture_type: FixtureType, creation: ChildCreation) -> Self {
		let (factory_code, _) = compile_module_with_type("RedeployFactory", fixture_type).unwrap();
		let (child_code, _) = compile_module_with_type("RedeployChild", fixture_type).unwrap();
		Self { factory_code, child_code, fixture_type, creation }
	}

	/// Calls that upload `codes` for PVM, which needs the code of a contract uploaded before
	/// another contract can create it. Deleting the last contract that uses a code removes it
	/// again, so every redeployment uploads it again. Returns no calls for EVM.
	fn pvm_uploads(&self, codes: &[&Vec<u8>]) -> Vec<RuntimeCall> {
		if self.fixture_type != FixtureType::Resolc {
			return vec![];
		}
		codes
			.iter()
			.map(|code| {
				RuntimeCall::Contracts(crate::Call::upload_code {
					code: code.to_vec(),
					storage_deposit_limit: deposit_limit::<Test>(),
				})
			})
			.collect()
	}

	/// Deploys the factory and lets it deploy one child.
	fn deploy(&self) -> (Contract<Test>, H160) {
		let factory = builder::bare_instantiate(Code::Upload(self.factory_code.clone()))
			.build_and_unwrap_contract();
		let uploads = self.pvm_uploads(&[&self.child_code]);
		assert_ok!(Utility::batch_all(
			RuntimeOrigin::signed(ALICE),
			uploads.into_iter().map(Into::into).collect()
		));
		let child = match self.creation {
			ChildCreation::Create2 => {
				let data = RedeployFactory::deployChildCall {}.abi_encode();
				let result = call_ok(factory.addr, data);
				RedeployFactory::deployChildCall::abi_decode_returns(&result.data).unwrap()
			},
			ChildCreation::Create1 => {
				let data = RedeployFactory::deployChildCreate1Call {}.abi_encode();
				let result = call_ok(factory.addr, data);
				RedeployFactory::deployChildCreate1Call::abi_decode_returns(&result.data).unwrap()
			},
		};
		(factory, H160::from_slice(child.as_slice()))
	}
}

/// Calls `dest` from ALICE and asserts that the call did not revert.
fn call_ok(dest: H160, data: Vec<u8>) -> ExecReturnValue {
	let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(ALICE), dest)
		.data(data)
		.build_and_unwrap_result();
	assert!(!result.did_revert(), "call to {dest:?} reverted: {}", decode_error(&result.data));
	result
}

/// A storage slot of `RedeployChild`.
enum Slot {
	Value,
	Other,
}

/// Stores `value` in `slot` of `child`.
fn set(child: H160, slot: Slot, value: u64) {
	let new_value = alloy_core::primitives::U256::from(value);
	let data = match slot {
		Slot::Value => RedeployChild::setValueCall { newValue: new_value }.abi_encode(),
		Slot::Other => RedeployChild::setOtherCall { newValue: new_value }.abi_encode(),
	};
	call_ok(child, data);
}

/// Reads `slot` of `child`.
fn get(child: H160, slot: Slot) -> u64 {
	let value = match slot {
		Slot::Value => {
			let result = call_ok(child, RedeployChild::valueCall {}.abi_encode());
			RedeployChild::valueCall::abi_decode_returns(&result.data)
		},
		Slot::Other => {
			let result = call_ok(child, RedeployChild::otherCall {}.abi_encode());
			RedeployChild::otherCall::abi_decode_returns(&result.data)
		},
	};
	value.unwrap().to::<u64>()
}

/// Asserts that the contract at `child` does not use the trie of a contract in the deletion queue.
fn assert_trie_not_queued(child: H160) {
	let trie_id = get_contract(&child).trie_id;
	let queued: Vec<_> = DeletionQueue::<Test>::iter().map(|(_, item)| item.trie_id).collect();
	assert!(!queued.is_empty(), "the terminated child is still queued");
	assert!(!queued.contains(&trie_id), "the new child has its own trie");
}

/// Terminates the child and then the factory.
fn terminate_child_and_factory(factory: &Contract<Test>, child: H160) {
	let beneficiary = DJANGO_ADDR.0.into();
	call_ok(child, RedeployChild::terminateCall { beneficiary }.abi_encode());
	assert!(get_contract_checked(&child).is_none(), "child must be deleted");
	call_ok(factory.addr, RedeployFactory::terminateCall { beneficiary }.abi_encode());

	let child_account = <Test as Config>::AddressMapper::to_account_id(&child);
	assert!(get_contract_checked(&factory.addr).is_none(), "factory must be deleted");
	assert!(!System::account_exists(&factory.account_id), "factory account is reaped");
	assert_eq!(DeletionQueue::<Test>::iter().count(), 2, "both tries are queued");
	assert_eq!(NativeDepositOf::<Test>::iter_prefix(&factory.account_id).count(), 0);
	assert_eq!(NativeDepositOf::<Test>::iter_prefix(&child_account).count(), 0);
}

/// Storage deposit held on `account`, native and PGAS combined.
fn deposit_held(account: &AccountId32) -> u128 {
	<<Test as Config>::Deposit as Deposit<Test>>::total_on_hold(
		HoldReason::StorageDepositReserve,
		account,
	)
}

/// Runs `test` with ALICE funded in native currency and PGAS.
fn with_pgas_funded_alice(test: impl FnOnce()) {
	ExtBuilder::default()
		.with_pgas_balances(vec![(ALICE, 1_000_000_000_000)])
		.build()
		.execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
			test();
		});
}

/// A contract created at the address of a terminated contract gets its own trie and starts with
/// empty storage.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[ChildCreation::Create2, ChildCreation::Create1]
)]
fn redeployed_child_does_not_share_storage_with_queued_child(
	fixture_type: FixtureType,
	creation: ChildCreation,
) {
	let fixture = Redeploy::compile(fixture_type, creation);
	with_pgas_funded_alice(|| {
		let (factory, child) = fixture.deploy();
		set(child, Slot::Value, 42);
		assert_eq!(get(child, Slot::Value), 42);
		terminate_child_and_factory(&factory, child);

		let (new_factory, new_child) = fixture.deploy();
		assert_eq!(new_factory.addr, factory.addr);
		assert_eq!(new_child, child);
		assert_trie_not_queued(new_child);
		assert_eq!(get(new_child, Slot::Value), 0, "the new child starts with empty storage");
	});
}

/// A contract created at the address of a terminated contract keeps its storage when the deletion
/// queue runs.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[ChildCreation::Create2, ChildCreation::Create1]
)]
fn draining_queued_child_keeps_storage_of_redeployed_child(
	fixture_type: FixtureType,
	creation: ChildCreation,
) {
	let fixture = Redeploy::compile(fixture_type, creation);
	with_pgas_funded_alice(|| {
		let (factory, child) = fixture.deploy();
		set(child, Slot::Value, 42);
		let old_trie = get_contract(&child).child_trie_info();
		terminate_child_and_factory(&factory, child);
		let (_, new_child) = fixture.deploy();
		assert_eq!(new_child, child);

		let first_key = || sp_io::default_child_storage::next_key(old_trie.storage_key(), &[]);
		assert!(first_key().is_some(), "the queued child's trie holds its storage");
		set(new_child, Slot::Other, 7);
		Contracts::on_idle(System::block_number(), Weight::MAX);
		assert_eq!(DeletionQueue::<Test>::iter().count(), 0, "deletion queue drained");
		assert_eq!(first_key(), None, "the queued child's trie is empty");
		assert_eq!(get(new_child, Slot::Other), 7, "the new child keeps its storage");
		assert_eq!(get(new_child, Slot::Value), 0, "the new child does not see the old value");
	});
}

/// A contract created at the address of a terminated contract is charged for what it writes, the
/// same as the original contract, and its storage counters record it.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn redeployed_child_pays_deposit_for_storage_it_writes(fixture_type: FixtureType) {
	let fixture = Redeploy::compile(fixture_type, ChildCreation::Create2);
	with_pgas_funded_alice(|| {
		let (factory, child) = fixture.deploy();
		let child_account = <Test as Config>::AddressMapper::to_account_id(&child);
		let held_before = deposit_held(&child_account);
		set(child, Slot::Value, 42);
		let paid = deposit_held(&child_account) - held_before;
		assert!(paid > 0, "writing a new slot charges a deposit");
		let info = get_contract(&child);
		terminate_child_and_factory(&factory, child);

		let (_, new_child) = fixture.deploy();
		assert_eq!(new_child, child);
		let held_before = deposit_held(&child_account);
		set(new_child, Slot::Value, 7);
		let new_info = get_contract(&new_child);
		assert_eq!(
			(
				deposit_held(&child_account) - held_before,
				new_info.storage_bytes,
				new_info.storage_items,
			),
			(paid, info.storage_bytes, info.storage_items),
			"deposit charged and (bytes, items) recorded for the first write of the new child",
		);
	});
}

/// Writing zero to an empty slot of a contract created at the address of a terminated contract
/// changes neither its deposit nor its storage counters.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn redeployed_child_does_not_refund_storage_of_queued_child(fixture_type: FixtureType) {
	let fixture = Redeploy::compile(fixture_type, ChildCreation::Create2);
	with_pgas_funded_alice(|| {
		let (factory, child) = fixture.deploy();
		set(child, Slot::Value, 42);
		terminate_child_and_factory(&factory, child);
		let (_, new_child) = fixture.deploy();
		assert_eq!(new_child, child);
		let child_account = <Test as Config>::AddressMapper::to_account_id(&child);

		set(new_child, Slot::Other, 5);
		let held_before = deposit_held(&child_account);
		let info_before = get_contract(&new_child);
		let alice_pgas_before = Assets::balance(PGAS_ASSET_ID, &ALICE);

		set(new_child, Slot::Value, 0);
		let info_after = get_contract(&new_child);
		assert_eq!(
			(
				deposit_held(&child_account),
				info_after.extra_deposit(),
				info_after.storage_items,
				Assets::balance(PGAS_ASSET_ID, &ALICE),
			),
			(held_before, info_before.extra_deposit(), 1, alice_pgas_before),
			"(deposit held, extra deposit, storage items, ALICE PGAS) after clearing an empty slot",
		);
		assert_eq!(get(new_child, Slot::Other), 5);
	});
}

/// A contract created at the address of a contract terminated earlier in the same extrinsic gets
/// its own trie and starts with empty storage.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn child_redeployed_in_same_batch_does_not_share_storage(fixture_type: FixtureType) {
	let fixture = Redeploy::compile(fixture_type, ChildCreation::Create2);
	with_pgas_funded_alice(|| {
		let (factory, child) = fixture.deploy();
		set(child, Slot::Value, 42);

		let call = |dest: H160, data: Vec<u8>| {
			RuntimeCall::Contracts(crate::Call::call {
				dest,
				value: 0,
				weight_limit: WEIGHT_LIMIT,
				storage_deposit_limit: deposit_limit::<Test>(),
				data,
			})
		};
		let beneficiary = DJANGO_ADDR.0.into();
		let mut calls = vec![
			call(child, RedeployChild::terminateCall { beneficiary }.abi_encode()),
			call(factory.addr, RedeployFactory::terminateCall { beneficiary }.abi_encode()),
		];
		calls.extend(fixture.pvm_uploads(&[&fixture.child_code]));
		calls.push(RuntimeCall::Contracts(crate::Call::instantiate_with_code {
			value: 0,
			weight_limit: WEIGHT_LIMIT,
			storage_deposit_limit: deposit_limit::<Test>(),
			code: fixture.factory_code.clone(),
			data: vec![],
			salt: Some([0; 32]),
		}));
		calls.push(call(factory.addr, RedeployFactory::deployChildCall {}.abi_encode()));
		assert_ok!(Utility::batch_all(
			RuntimeOrigin::signed(ALICE),
			calls.into_iter().map(Into::into).collect()
		));

		assert!(get_contract_checked(&factory.addr).is_some(), "factory deployed again");
		assert_eq!(DeletionQueue::<Test>::iter().count(), 2, "both tries are queued");
		assert_trie_not_queued(child);
		assert_eq!(get(child, Slot::Value), 0, "the new child starts with empty storage");
	});
}

/// A contract created at the address of a contract deleted by `SELFDESTRUCT` in an earlier
/// transaction gets its own trie and starts with empty storage.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn child_recreated_after_same_tx_selfdestruct_does_not_share_storage(fixture_type: FixtureType) {
	let fixture = Redeploy::compile(fixture_type, ChildCreation::Create2);
	let (deployer_code, _) = compile_module_with_type("RedeployDeployer", fixture_type).unwrap();
	with_pgas_funded_alice(|| {
		let upload_factory_and_child = || {
			let uploads = fixture.pvm_uploads(&[&fixture.factory_code, &fixture.child_code]);
			assert_ok!(Utility::batch_all(
				RuntimeOrigin::signed(ALICE),
				uploads.into_iter().map(Into::into).collect()
			));
		};
		let deployer = builder::bare_instantiate(Code::Upload(deployer_code))
			.build_and_unwrap_contract()
			.addr;

		upload_factory_and_child();
		let data = RedeployDeployer::createAndDestroyCall {
			value: alloy_core::primitives::U256::from(42),
		};
		let result = call_ok(deployer, data.abi_encode());
		let created =
			RedeployDeployer::createAndDestroyCall::abi_decode_returns(&result.data).unwrap();
		let factory = H160::from_slice(created.factory.as_slice());
		let child = H160::from_slice(created.child.as_slice());
		let factory_account = <Test as Config>::AddressMapper::to_account_id(&factory);
		assert!(get_contract_checked(&factory).is_none(), "factory must be deleted");
		assert!(get_contract_checked(&child).is_none(), "child must be deleted");
		assert!(!System::account_exists(&factory_account), "factory account is reaped");
		assert_eq!(DeletionQueue::<Test>::iter().count(), 2, "both tries are queued");

		upload_factory_and_child();
		let result = call_ok(deployer, RedeployDeployer::createPairCall {}.abi_encode());
		let created = RedeployDeployer::createPairCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(H160::from_slice(created.factory.as_slice()), factory);
		assert_eq!(H160::from_slice(created.child.as_slice()), child);
		assert_trie_not_queued(child);
		assert_eq!(get(child, Slot::Value), 0, "the new child starts with empty storage");
	});
}

/// A precompile with contract info gets a trie id derived from its address and a zero nonce on
/// its first call. Earlier terminations do not change it.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn precompile_trie_id_does_not_depend_on_terminations(fixture_type: FixtureType) {
	let fixture = Redeploy::compile(fixture_type, ChildCreation::Create2);
	let (deployer_code, _) = compile_module_with_type("RedeployDeployer", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("Caller", fixture_type).unwrap();
	let precompile = H160(WithInfo::<Test>::MATCHER.base_address());
	with_pgas_funded_alice(|| {
		let uploads = fixture.pvm_uploads(&[&fixture.factory_code, &fixture.child_code]);
		assert_ok!(Utility::batch_all(
			RuntimeOrigin::signed(ALICE),
			uploads.into_iter().map(Into::into).collect()
		));
		let deployer = builder::bare_instantiate(Code::Upload(deployer_code))
			.build_and_unwrap_contract()
			.addr;
		let data = RedeployDeployer::createAndDestroyCall {
			value: alloy_core::primitives::U256::from(42),
		};
		call_ok(deployer, data.abi_encode());
		assert_eq!(
			DeletionQueueCounter::<Test>::get().as_test_tuple(),
			(2, 0),
			"(insert, delete) counters after both contracts were terminated",
		);
		assert!(get_contract_checked(&precompile).is_none(), "precompile has no contract info yet");

		let caller = builder::bare_instantiate(Code::Upload(caller_code))
			.build_and_unwrap_contract()
			.addr;
		let data = Caller::normalCall {
			_callee: precompile.0.into(),
			_value: 0,
			_data: IWithInfo::dummyCall {}.abi_encode().into(),
			_gas: u64::MAX,
		};
		let result = call_ok(caller, data.abi_encode());
		let result = Caller::normalCall::abi_decode_returns(&result.data).unwrap();
		assert!(result.success, "the precompile call must succeed");

		let nonce = <Test as frame_system::Config>::Nonce::zero();
		let expected = ("bcontract_trie_v1", precompile, nonce)
			.using_encoded(<Test as frame_system::Config>::Hashing::hash);
		assert_eq!(get_contract(&precompile).trie_id.to_vec(), expected.as_ref().to_vec());
	});
}

/// The call tracer reports `System.terminate` as it reports `SELFDESTRUCT`: as a call from the
/// contract to the beneficiary that carries the payout. It is recorded below the call to the
/// pre-compile.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn precompile_terminate_is_reported_to_call_tracer(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, .. } = encumbered_contract(fixture_type, Encumbrance::None);

		let mut tracer = CallTracer::new(Default::default());
		trace(&mut tracer, || {
			assert!(!call_terminate(addr, METHOD_PRECOMPILE).did_revert());
		});

		assert!(get_contract_checked(&addr).is_none());
		let top = tracer.collect_trace().unwrap();
		let [precompile] = &top.calls[..] else {
			panic!("expected the call to the pre-compile, got {:?}", top.calls)
		};
		assert_eq!(
			(precompile.from, precompile.to, &precompile.call_type),
			(addr, H160(pallet_revive_uapi::SYSTEM_PRECOMPILE_ADDR), &CallType::Call),
		);
		let [payout] = &precompile.calls[..] else {
			panic!("expected the payout, got {:?}", precompile.calls)
		};
		assert_eq!(
			(payout.from, payout.to, &payout.call_type, payout.value),
			(addr, DJANGO_ADDR, &CallType::Selfdestruct, Some(evm_value(SPENDABLE, 0))),
		);
	});
}

/// The prestate tracer learns of the beneficiary of `System.terminate`, which no call frame
/// names. Its balance before the payout is part of the prestate. In diff mode its balance after
/// the payout is part of the post state.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn precompile_terminate_is_reported_to_prestate_tracer(fixture_type: FixtureType, diff_mode: bool) {
	ExtBuilder::default().build().execute_with(|| {
		let Contract { addr, .. } = encumbered_contract(fixture_type, Encumbrance::None);
		let django = Pallet::<Test>::evm_balance(&DJANGO_ADDR);
		let payout = evm_value(SPENDABLE, 0);
		let balance = |info: Option<&PrestateTraceInfo>| info.and_then(|info| info.balance);

		let config = PrestateTracerConfig { diff_mode, ..Default::default() };
		let mut tracer = PrestateTracer::<Test>::new(config);
		trace(&mut tracer, || {
			assert!(!call_terminate(addr, METHOD_PRECOMPILE).did_revert());
		});

		assert!(get_contract_checked(&addr).is_none());
		let (pre, post) = match tracer.collect_trace() {
			PrestateTrace::Prestate(pre) => (pre, None),
			PrestateTrace::DiffMode { pre, post } => (pre, Some(post)),
		};
		assert_eq!(post.is_some(), diff_mode);
		assert_eq!(balance(pre.get(&DJANGO_ADDR)), Some(django));
		assert_eq!(balance(pre.get(&addr)), Some(payout));
		if let Some(post) = post {
			assert_eq!(balance(post.get(&DJANGO_ADDR)), Some(django + payout));
			assert_eq!(balance(post.get(&addr)), Some(U256::zero()));
		}
	});
}

/// A contract created and terminated in the same transaction is left out of the post state of
/// the prestate tracer, whether it is terminated through `System.terminate` or `SELFDESTRUCT`.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [METHOD_PRECOMPILE, METHOD_SYSCALL])]
fn created_and_terminated_contract_is_left_out_of_post_state(
	fixture_type: FixtureType,
	method: u8,
) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let (caller_code, _) = compile_module_with_type("TerminateCaller", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		if fixture_type == FixtureType::Resolc {
			// PVM can only create it from uploaded code.
			let origin = RuntimeOrigin::signed(ALICE);
			assert_ok!(Contracts::upload_code(origin, code, deposit_limit::<Test>()));
		}
		let caller = builder::bare_instantiate(Code::Upload(caller_code))
			.native_value(125)
			.build_and_unwrap_contract()
			.addr;
		let data = TerminateCaller::createAndTerminateCall {
			value: alloy_core::primitives::U256::from(123_000_000u64),
			method,
			beneficiary: DJANGO_ADDR.0.into(),
		};

		let config = PrestateTracerConfig { diff_mode: true, ..Default::default() };
		let mut tracer = PrestateTracer::<Test>::new(config);
		let result = trace(&mut tracer, || call_ok(caller, data.abi_encode()));

		let created = H160::from_slice(&result.data[12..]);
		assert!(get_contract_checked(&created).is_none());
		let PrestateTrace::DiffMode { post, .. } = tracer.collect_trace() else {
			panic!("the tracer runs in diff mode")
		};
		assert!(post.contains_key(&caller), "the creating contract changed");
		assert!(!post.contains_key(&created));
	});
}

/// The revert reason of `System.terminate` for a contract without a `TerminationAllowed` entry.
const NOT_ALLOWED: &str = "allowTermination was not called in the constructor";

/// Builds the instantiation of `TerminationOptIn` by ALICE. The fixture describes `mode`.
fn opt_in(code: &[u8], mode: u8, helper: H160) -> BareInstantiateBuilder<Test> {
	let data = TerminationOptIn::constructorCall { mode, helper: helper.0.into() }.abi_encode();
	builder::bare_instantiate(Code::Upload(code.to_vec())).constructor_data(data)
}

/// ALICE calls `terminate(DJANGO_ADDR)` on `addr`. Returns the revert reason if it reverts.
fn terminate_opt_in(addr: H160) -> Result<(), String> {
	let data = TerminationOptIn::terminateCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode();
	let result = builder::bare_call(addr).data(data).build_and_unwrap_result();
	(!result.did_revert()).then_some(()).ok_or_else(|| decode_error(&result.data))
}

/// Instantiates `TerminationOptInFactory`, whose constructor creates a `TerminationOptIn`. PVM
/// can only create it from uploaded code.
fn opt_in_factory(fixture_type: FixtureType) -> H160 {
	let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
	let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
	let (code, _) = compile_module_with_type("TerminationOptIn", fixture_type).unwrap();
	let (factory, _) = compile_module_with_type("TerminationOptInFactory", fixture_type).unwrap();
	if fixture_type == FixtureType::Resolc {
		let origin = RuntimeOrigin::signed(ALICE);
		assert_ok!(Contracts::upload_code(origin, code, deposit_limit::<Test>()));
	}
	let factory = builder::bare_instantiate(Code::Upload(factory)).build_and_unwrap_contract();
	factory.addr
}

/// Calls `create(mode, beneficiary)` on the factory and returns the address it returns.
fn factory_create(factory: H160, mode: u8, beneficiary: H160) -> H160 {
	let beneficiary = beneficiary.0.into();
	let data = TerminationOptInFactory::createCall { mode_: mode, beneficiary }.abi_encode();
	H160::from_slice(&call_ok(factory, data).data[12..])
}

/// A contract whose constructor called `System.allowTermination` pays one item more base deposit
/// for its `TerminationAllowed` entry. `System.terminate` deletes it in a later transaction: the
/// origin gets the whole deposit back and the beneficiary the balance.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn opted_in_contract_is_terminated_in_later_transaction(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("TerminationOptIn", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
		// The instance without an entry keeps the code in use when the other one is terminated.
		let without = opt_in(&code, 0, H160::zero()).build_and_unwrap_contract();
		let Contract { addr, account_id } =
			opt_in(&code, 1, H160::zero()).native_value(1_000).build_and_unwrap_contract();
		assert!(TerminationAllowed::<Test>::contains_key(addr));
		assert!(!TerminationAllowed::<Test>::contains_key(without.addr));
		let base = |addr: &H160| get_contract(addr).storage_base_deposit();
		assert_eq!(base(&addr), base(&without.addr) + crate::tests::DepositPerItem::get());
		for (addr, account) in [(addr, &account_id), (without.addr, &without.account_id)] {
			assert_eq!(base(&addr), contract_base_deposit(&addr));
			assert_eq!(deposit_held(account), get_contract(&addr).total_deposit());
		}
		let held = deposit_held(&account_id);
		let (alice, django) = (get_balance(&ALICE), get_balance(&DJANGO));

		assert_eq!(terminate_opt_in(addr), Ok(()));

		assert!(get_contract_checked(&addr).is_none());
		assert!(!TerminationAllowed::<Test>::contains_key(addr));
		assert_eq!(deposit_held(&account_id), 0);
		assert_eq!(get_balance(&ALICE), alice + held);
		assert_eq!(get_balance(&DJANGO), django + 1_000);
	});
}

/// `System.terminate` fails for a contract whose constructor did not call
/// `System.allowTermination` and changes nothing. `System.allowTermination` fails outside of the
/// constructor, so `System.terminate` keeps failing.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn terminate_fails_without_opt_in(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("TerminationOptIn", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, account_id } =
			opt_in(&code, 0, H160::zero()).native_value(1_000).build_and_unwrap_contract();
		let state = || {
			let balances = [&account_id, &ALICE, &DJANGO].map(get_balance);
			let queued = DeletionQueue::<Test>::iter().count();
			(get_contract_checked(&addr), deposit_held(&account_id), balances, queued)
		};
		let before = state();

		assert_eq!(terminate_opt_in(addr), Err(NOT_ALLOWED.into()));
		let data = TerminationOptIn::allowTerminationCall {}.abi_encode();
		let result = builder::bare_call(addr).data(data).build_and_unwrap_result();
		assert!(result.did_revert());
		let reason = "allowTermination can only be called from the constructor";
		assert_eq!(decode_error(&result.data), reason);
		assert_eq!(terminate_opt_in(addr), Err(NOT_ALLOWED.into()));

		assert!(!TerminationAllowed::<Test>::contains_key(addr));
		assert_eq!(state(), before);
	});
}

/// A constructor fails if it reaches `System.allowTermination` through a delegate call, to the
/// precompile (mode 2) or to a contract that calls it (mode 3), or if it reverts after the call
/// (mode 4). It leaves neither a contract nor a `TerminationAllowed` entry.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [2, 3, 4])]
fn failed_constructor_leaves_no_entry(fixture_type: FixtureType, mode: u8) {
	let (code, _) = compile_module_with_type("TerminationOptIn", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let helper = opt_in(&code, 0, H160::zero()).build_and_unwrap_contract().addr;

		let result = opt_in(&code, mode, helper).build_and_unwrap_result();

		assert!(result.result.did_revert());
		let reason = match mode {
			4 => "constructor reverted",
			_ => "illegal to call this pre-compile via delegate call",
		};
		assert_eq!(decode_error(&result.result.data), reason);
		assert!(get_contract_checked(&result.addr).is_none());
		assert_eq!(TerminationAllowed::<Test>::iter().count(), 0);
	});
}

/// A contract created with CREATE2 at the address of a terminated contract has no
/// `TerminationAllowed` entry unless its own constructor called `System.allowTermination`.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn recreated_contract_needs_own_opt_in(fixture_type: FixtureType, allow_again: bool) {
	ExtBuilder::default().build().execute_with(|| {
		let factory = opt_in_factory(fixture_type);
		let child = factory_create(factory, 1, H160::zero());
		assert!(TerminationAllowed::<Test>::contains_key(child));
		assert_eq!(terminate_opt_in(child), Ok(()));
		assert!(get_contract_checked(&child).is_none());
		assert!(!TerminationAllowed::<Test>::contains_key(child));
		// The address is free once the deletion queue cleared the child's native deposit rows.
		Contracts::on_idle(System::block_number(), Weight::MAX);

		assert_eq!(factory_create(factory, allow_again as u8, H160::zero()), child);
		assert_eq!(TerminationAllowed::<Test>::contains_key(child), allow_again);
		let expected = allow_again.then_some(()).ok_or(NOT_ALLOWED.to_string());
		assert_eq!(terminate_opt_in(child), expected);
		assert_eq!(get_contract_checked(&child).is_some(), !allow_again);
	});
}

/// A constructor that creates a contract whose constructor calls `System.allowTermination` gets
/// no `TerminationAllowed` entry and pays for none. A created contract whose constructor reverts
/// after the call leaves no entry. `SELFDESTRUCT` deletes a contract created in the same
/// transaction although it has no entry.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn opt_in_of_contract_created_by_contract(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let factory = opt_in_factory(fixture_type);
		let child = call_ok(factory, TerminationOptInFactory::childCall {}.abi_encode());
		let child = H160::from_slice(&child.data[12..]);
		assert!(TerminationAllowed::<Test>::contains_key(child));
		assert_eq!(TerminationAllowed::<Test>::iter().count(), 1);
		for addr in [factory, child] {
			assert_eq!(get_contract(&addr).storage_base_deposit(), contract_base_deposit(&addr));
		}

		assert_eq!(factory_create(factory, 4, H160::zero()), H160::zero());
		assert_eq!(TerminationAllowed::<Test>::iter().count(), 1);

		let destroyed = factory_create(factory, 0, DJANGO_ADDR);
		assert_ne!(destroyed, H160::zero());
		assert!(get_contract_checked(&destroyed).is_none());
		assert_eq!(TerminationAllowed::<Test>::iter().count(), 1);
	});
}
