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
<<<<<<< HEAD
	Code, Config, EthTxInfo, TransactionLimits,
	test_utils::{WEIGHT_LIMIT, builder::Contract, deposit_limit},
	tests::{ExtBuilder, Test, builder},
};
use alloy_core::sol_types::SolCall;
use frame_support::{traits::fungible::Mutate, weights::Weight};
=======
	AccountInfo, Code, Config, Error, EthTxInfo, ExecConfig, ExecReturnValue, H160, Pallet,
	TransactionLimits, U256, Weight,
	address::{AddressMapper, create1},
	evm::{CallTrace, CallTracer, GenericTransaction},
	test_utils::{
		self, ALICE, ALICE_ADDR, BOB, BOB_ADDR, ETH_GAS_LIMIT, WEIGHT_LIMIT, builder::Contract,
		deposit_limit,
	},
	tests::{
		Balances, ExtBuilder, GasScale, RuntimeOrigin, Test, builder,
		test_utils::{dispatch_eth_transaction, evm_value},
	},
	tracing::trace,
};
use alloy_core::sol_types::{SolCall, SolConstructor, SolValue};
use codec::Encode;
use frame_support::traits::fungible::{Inspect, Mutate};
>>>>>>> f8aa7314 (pallet-revive: prepare for the PGas ED reclaim incentive (#14151))
use pallet_revive_fixtures::{
	FixtureType, SendAndTransferTest, StipendTest, compile_module_with_type,
};
use test_case::test_case;

#[test]
fn evm_call_stipends_work_for_transfers() {
	let (code, _) = compile_module_with_type("StipendTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ =
			<Test as Config>::Currency::set_balance(&crate::test_utils::ALICE, 10_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(StipendTest::testTransferCall {}.abi_encode())
			.evm_value(1_000_000_u128.into())
			.build();

		assert!(!result.result.unwrap().did_revert());
	});
}

#[test]
fn evm_call_stipends_work_for_sends() {
	let (code, _) = compile_module_with_type("StipendTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ =
			<Test as Config>::Currency::set_balance(&crate::test_utils::ALICE, 10_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(StipendTest::testSendCall {}.abi_encode())
			.evm_value(1_000_000_u128.into())
			.build();

		assert!(!result.result.unwrap().did_revert());
	});
}

#[test]
fn evm_call_stipends_work_for_transfer_zero() {
	let (code, _) = compile_module_with_type("StipendTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ =
			<Test as Config>::Currency::set_balance(&crate::test_utils::ALICE, 10_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(StipendTest::testTransferZeroCall {}.abi_encode())
			.build();

		assert!(!result.result.unwrap().did_revert());
	});
}

#[test]
fn evm_call_stipends_work_for_send_zero() {
	let (code, _) = compile_module_with_type("StipendTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ =
			<Test as Config>::Currency::set_balance(&crate::test_utils::ALICE, 10_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(StipendTest::testSendZeroCall {}.abi_encode())
			.build();

		assert!(!result.result.unwrap().did_revert());
	});
}

/// A `transfer` gives its receiver no gas but the stipend, and here the existential deposit (ED)
/// is worth far more than the stipend's gas. The frame that makes the `transfer` is charged for the
/// ED of a receiver without native balance, in a Substrate and in an Ethereum transaction, so the
/// receiver gets the value and keeps the stipend's gas for its code. A receiver that fails takes
/// neither the value nor the ED.
/// `eth` selects the Ethereum transaction. The Substrate transaction has no deposit limit, so that
/// the limit does not decide the outcome.
#[test_case(false; "substrate tx")]
#[test_case(true; "eth tx")]
fn stipend_transfer_into_a_contract_without_native_balance_under_a_high_ed(eth: bool) {
	const ED: u128 = 100_000_000;
	let (code, _) = compile_module_with_type("StipendTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().existential_deposit(ED).build().execute_with(|| {
		assert!(
			U256::from(2_300) * Pallet::<Test>::evm_base_fee() * 1_000 <
				Pallet::<Test>::convert_native_to_evm(ED),
			"the ED is worth more than 1000 times the stipend's gas",
		);
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 10_000_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: u128::MAX,
			})
			.build_and_unwrap_contract();
		let [do_nothing_receiver, simple_receiver, complex_receiver] =
			[1, 2, 3].map(|nonce| create1(&addr, nonce));
		let free_balance = |receiver: &H160| {
			<Test as Config>::Currency::balance(&<Test as Config>::AddressMapper::to_account_id(
				receiver,
			))
		};
		for receiver in [&do_nothing_receiver, &simple_receiver, &complex_receiver] {
			assert_eq!(free_balance(receiver), 0, "{receiver:?} holds no native balance");
		}

		let data = StipendTest::testTransferCall {}.abi_encode();
		let value = Pallet::<Test>::convert_native_to_evm(4u128);
		let result = if eth {
			run_call_in_eth_tx(addr, data, value)
		} else {
			builder::bare_call(addr)
				.data(data)
				.evm_value(value)
				.exec_config(Pallet::<Test>::substrate_call_exec_config())
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: WEIGHT_LIMIT,
					deposit_limit: u128::MAX,
				})
				.build_and_unwrap_result()
		};

		assert!(!result.did_revert());
		for receiver in [&do_nothing_receiver, &simple_receiver] {
			assert_eq!(free_balance(receiver), ED + 1, "{receiver:?} holds the ED and the value");
			assert_eq!(
				Pallet::<Test>::evm_balance(receiver),
				Pallet::<Test>::convert_native_to_evm(1u128)
			);
		}
		assert_eq!(free_balance(&complex_receiver), 0, "the failed transfer leaves nothing");
	});
}

#[test_case(FixtureType::Solc, "BalanceReader", true, true)]
#[test_case(FixtureType::Resolc, "BalanceReader", true, true)]
#[test_case(FixtureType::Solc, "BalanceOfReader", true, true)]
#[test_case(FixtureType::Resolc, "BalanceOfReader", true, true)]
#[test_case(FixtureType::Solc, "SenderBalanceReader", false, false)]
#[test_case(FixtureType::Resolc, "SenderBalanceReader", false, false)]
#[test_case(FixtureType::Solc, "SimpleReceiver", true, true)]
// These receivers are charged more proof size than the stipend's weight contains.
#[test_case(FixtureType::Solc, "TwoEventsReceiver", false, true)]
#[test_case(FixtureType::Resolc, "TwoEventsReceiver", false, true)]
#[test_case(FixtureType::Solc, "ThreeWordEventReceiver", false, true)]
#[test_case(FixtureType::Resolc, "ThreeWordEventReceiver", false, true)]
fn call_stipends_cover_own_balance_reads_and_evm_events(
	fixture_type: FixtureType,
	receiver_name: &str,
	succeeds_in_substrate_mode: bool,
	succeeds_in_ethereum_mode: bool,
) {
	let (receiver_code, _) = compile_module_with_type(receiver_name, fixture_type).unwrap();
	let (test_code, _) = compile_module_with_type("SendAndTransferTest", fixture_type).unwrap();
	// Half of it moves one native unit plus dust.
	let value = 2_000_002_u128;
	let modes = [
		(
			"Substrate mode",
			TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: deposit_limit::<Test>(),
			},
			succeeds_in_substrate_mode,
		),
		(
			"Ethereum mode",
			TransactionLimits::EthereumGas {
				eth_gas_limit: u64::MAX.into(),
				weight_limit: WEIGHT_LIMIT,
				// The base weight is only proof size, so proof size is the larger cost, and the
				// receiver can use the proof size that the stipend's price pays for.
				eth_tx_info: EthTxInfo::new(0, Weight::from_parts(0, WEIGHT_LIMIT.proof_size())),
				authorization_deposit: Default::default(),
			},
			succeeds_in_ethereum_mode,
		),
	];

	ExtBuilder::default().build().execute_with(|| {
		let _ =
			<Test as Config>::Currency::set_balance(&crate::test_utils::ALICE, 10_000_000_000_000);

		let Contract { addr: receiver, .. } =
			builder::bare_instantiate(Code::Upload(receiver_code)).build_and_unwrap_contract();
		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(test_code)).build_and_unwrap_contract();
		// Keeps the sender's balance above 0, so `SenderBalanceReader` fails only because of the
		// cost of the balance read.
		<Test as Config>::Currency::mint_into(&account_id, 10_000_000_000_000).unwrap();

		for (mode, limits, succeeds) in modes {
			let result = builder::bare_call(addr)
				.data(
					SendAndTransferTest::testSendAndTransferCall { to: receiver.0.into() }
						.abi_encode(),
				)
				.evm_value(value.into())
				.transaction_limits(limits)
				.build_and_unwrap_result();

			assert_eq!(!result.did_revert(), succeeds, "{mode}");
		}
	});
}

/// Call stipends for PVM receivers built from assembly.
///
/// The receivers stop at the sentinel syscall that only the benchmarks accept. The CI job with
/// that feature selects tests whose path contains `benchmark`, hence the module name.
#[cfg(feature = "runtime-benchmarks")]
mod code_size_benchmark {
	use super::*;
	use crate::call_builder::VmBinaryModule;
	use test_case::test_case;

	/// `send` and `transfer` reach a PVM receiver of every code size the pallet accepts.
	///
	/// The receiver runs on the stipend alone. Its `call` export returns at once, so only the
	/// size of its code section varies, up to [`VmBinaryModule::MAX_CODE_BYTES`].
	#[test_case(FixtureType::Solc, 1024)]
	#[test_case(FixtureType::Solc, 32 * 1024)]
	#[test_case(FixtureType::Solc, 64 * 1024)]
	#[test_case(FixtureType::Solc, 96 * 1024)]
	#[test_case(FixtureType::Solc, 128 * 1024)]
	#[test_case(FixtureType::Solc, 256 * 1024)]
	#[test_case(FixtureType::Solc, VmBinaryModule::MAX_CODE_BYTES)]
	#[test_case(FixtureType::Resolc, 1024)]
	#[test_case(FixtureType::Resolc, 32 * 1024)]
	#[test_case(FixtureType::Resolc, 64 * 1024)]
	#[test_case(FixtureType::Resolc, 96 * 1024)]
	#[test_case(FixtureType::Resolc, 128 * 1024)]
	#[test_case(FixtureType::Resolc, 256 * 1024)]
	#[test_case(FixtureType::Resolc, VmBinaryModule::MAX_CODE_BYTES)]
	fn call_stipends_cover_pvm_receivers_of_any_code_size(
		fixture_type: FixtureType,
		code_bytes: u32,
	) {
		let receiver_code = VmBinaryModule::with_code_bytes(code_bytes).code;
		let (test_code, _) = compile_module_with_type("SendAndTransferTest", fixture_type).unwrap();

		ExtBuilder::default().build().execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(
				&crate::test_utils::ALICE,
				10_000_000_000_000,
			);

			let Contract { addr: receiver, .. } =
				builder::bare_instantiate(Code::Upload(receiver_code)).build_and_unwrap_contract();
			let Contract { addr, .. } =
				builder::bare_instantiate(Code::Upload(test_code)).build_and_unwrap_contract();

			let result = builder::bare_call(addr)
				.data(
					SendAndTransferTest::testSendAndTransferCall { to: receiver.0.into() }
						.abi_encode(),
				)
				.evm_value(2_000_002_u128.into())
				.build_and_unwrap_result();

			assert!(!result.did_revert(), "{:?}", crate::evm::decode_revert_reason(&result.data));
		});
	}
}

#[test]
fn evm_call_stipends_work_for_calls() {
	let (code, _) = compile_module_with_type("StipendTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ =
			<Test as Config>::Currency::set_balance(&crate::test_utils::ALICE, 10_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(StipendTest::testCallCall {}.abi_encode())
			.evm_value(1_000_000_u128.into())
			.build();

		assert!(!result.result.unwrap().did_revert());
	});
}

#[test]
fn evm_call_stipend_prevents_transfer_reentrancy() {
	let (code, _) = compile_module_with_type("StipendTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ =
			<Test as Config>::Currency::set_balance(&crate::test_utils::ALICE, 10_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(StipendTest::testTransferReentrancyCall {}.abi_encode())
			.evm_value(1_000_000_u128.into())
			.build();

		assert!(!result.result.unwrap().did_revert());
	});
}

#[test]
fn evm_call_stipend_prevents_send_reentrancy() {
	let (code, _) = compile_module_with_type("StipendTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ =
			<Test as Config>::Currency::set_balance(&crate::test_utils::ALICE, 10_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(StipendTest::testSendReentrancyCall {}.abi_encode())
			.evm_value(1_000_000_u128.into())
			.build();

		assert!(!result.result.unwrap().did_revert());
	});
}
