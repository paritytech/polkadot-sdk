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

//! Tests that the pallet enforces the `CallKind` a pre-compile declares for its functions.

use crate::{
	Code, Config, Error, H160, Pallet,
	address::AddressMapper,
	evm::CallTracer,
	precompiles::Precompile,
	test_utils::{ALICE, BOB, builder::Contract},
	tests::{
		Balances, ExtBuilder, INoInfo, NoInfo, RuntimeCall, Test, builder, test_utils::evm_value,
	},
	tracing::trace,
};
use alloy_core::{
	primitives::{Address, Bytes, U256},
	sol_types::{SolCall, SolValue},
};
use codec::Encode;
use frame_support::traits::fungible::Mutate;
use pallet_revive_fixtures::{Caller, FixtureType, compile_module_with_type};
use pallet_revive_uapi::{
	STORAGE_PRECOMPILE_ADDR, SYSTEM_PRECOMPILE_ADDR, StorageFlags,
	precompiles::{storage::IStorage, system::ISystem},
};
use pretty_assertions::assert_eq;
use test_case::test_case;

/// What the innermost call of a chain of calls through the `Caller` fixture did.
struct Outcome {
	success: bool,
	output: Vec<u8>,
	/// The error of the frame of that call.
	error: Option<String>,
	/// The gas that the frame of that call used.
	gas_used: u64,
}

impl Outcome {
	#[track_caller]
	fn assert_denied(&self) {
		assert!(!self.success);
		assert!(self.output.is_empty(), "the call traps, it does not revert");
		assert_eq!(self.error.as_deref(), Some(Error::<Test>::StateChangeDenied.as_str()));
		assert_eq!(self.gas_used, 0, "the call is denied before the pre-compile charges for it");
	}

	#[track_caller]
	fn assert_ran(&self) {
		assert!(self.success);
		assert_eq!(self.error, None);
	}
}

fn deploy_caller(fixture_type: FixtureType, salt: u8) -> H160 {
	let (code, _) = compile_module_with_type("Caller", fixture_type).unwrap();
	let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
	let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
		.salt(Some([salt; 32]))
		.build_and_unwrap_contract();
	addr
}

fn static_call(callee: [u8; 20], data: Vec<u8>) -> Vec<u8> {
	Caller::staticCallCall { _callee: callee.into(), _data: data.into(), _gas: u64::MAX }
		.abi_encode()
}

fn plain_call(callee: [u8; 20], data: Vec<u8>) -> Vec<u8> {
	Caller::normalCall { _callee: callee.into(), _value: 0, _data: data.into(), _gas: u64::MAX }
		.abi_encode()
}

fn delegate_call(callee: [u8; 20], data: Vec<u8>) -> Vec<u8> {
	Caller::delegateCall { _callee: callee.into(), _data: data.into(), _gas: u64::MAX }.abi_encode()
}

/// Calls `caller` with `data`, which makes `depth` nested calls through the fixture, and returns
/// what the innermost of them did.
fn run(caller: H160, data: Vec<u8>, depth: usize) -> Outcome {
	let mut tracer = CallTracer::new(Default::default());
	let result =
		trace(&mut tracer, || builder::bare_call(caller).data(data).build_and_unwrap_result());
	assert!(!result.did_revert());

	let mut frame = tracer.collect_trace().unwrap();
	let mut returned = result.data;
	let mut success = true;
	for _ in 0..depth {
		assert!(success, "an outer call failed");
		let (inner_success, output) = <(bool, Bytes)>::abi_decode_params(&returned).unwrap();
		success = inner_success;
		returned = output.into();
		frame = frame.calls.pop().unwrap();
	}
	assert!(frame.calls.is_empty());
	Outcome { success, output: returned, error: frame.error, gas_used: frame.gas_used }
}

/// The test pre-compile does not check for a read-only context itself. Only the check of the
/// kind it declares can deny the call.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn declared_kind_decides_in_static_call(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let caller = deploy_caller(fixture_type, 0);
		let caller_account = <Test as Config>::AddressMapper::to_account_id(&caller);
		let _ = <Test as Config>::Currency::set_balance(&caller_account, 1_000_000);
		let precompile = NoInfo::<Test>::MATCHER.base_address();

		// `identity` is declared as `ReadOnly`.
		let identity = INoInfo::identityCall { number: 42 }.abi_encode();
		let outcome = run(caller, static_call(precompile, identity), 1);
		outcome.assert_ran();
		assert_eq!(u64::abi_decode(&outcome.output).unwrap(), 42);

		// `callRuntime` is declared as `NonEthSemantics`.
		let transfer = RuntimeCall::Balances(pallet_balances::Call::transfer_allow_death {
			dest: BOB,
			value: 1_000,
		});
		let dispatch = INoInfo::callRuntimeCall { call: transfer.encode().into() }.abi_encode();
		run(caller, static_call(precompile, dispatch.clone()), 1).assert_denied();
		assert_eq!(Balances::free_balance(&BOB), 0);

		// The same call runs when the context is not read-only.
		run(caller, plain_call(precompile, dispatch), 1).assert_ran();
		assert_eq!(Balances::free_balance(&BOB), 1_000);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn system_precompile_in_static_call(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let caller = deploy_caller(fixture_type, 0);
		let caller_account = <Test as Config>::AddressMapper::to_account_id(&caller);
		let _ = <Test as Config>::Currency::set_balance(&caller_account, 1_000_000);
		let balance = Pallet::<Test>::evm_balance(&caller);

		let hash = ISystem::hashBlake256Call { input: Bytes::from_static(b"revive") }.abi_encode();
		let outcome = run(caller, static_call(SYSTEM_PRECOMPILE_ADDR, hash), 1);
		outcome.assert_ran();
		assert_eq!(outcome.output, sp_io::hashing::blake2_256(b"revive"));

		let burn = ISystem::burnCall { amount: U256::from_limbs(evm_value(5, 0).0) }.abi_encode();
		run(caller, static_call(SYSTEM_PRECOMPILE_ADDR, burn.clone()), 1).assert_denied();
		let terminate =
			ISystem::terminateCall { beneficiary: Address::repeat_byte(7) }.abi_encode();
		run(caller, static_call(SYSTEM_PRECOMPILE_ADDR, terminate), 1).assert_denied();
		assert_eq!(Pallet::<Test>::evm_balance(&caller), balance);

		run(caller, plain_call(SYSTEM_PRECOMPILE_ADDR, burn), 1).assert_ran();
		assert_eq!(Pallet::<Test>::evm_balance(&caller), balance - evm_value(5, 0));
	});
}

/// The pre-compile runs in the read-only context of the contract that reaches it by delegate
/// call.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn storage_precompile_in_static_call(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let outer = deploy_caller(fixture_type, 0);
		let inner = deploy_caller(fixture_type, 1);
		let flags = StorageFlags::empty().bits();
		let key = Bytes::from(vec![0u8; 32]);
		let through_inner = |data: Vec<u8>| delegate_call(STORAGE_PRECOMPILE_ADDR, data);

		let contains = IStorage::containsStorageCall { flags, isFixedKey: true, key: key.clone() }
			.abi_encode();
		run(outer, static_call(inner.0, through_inner(contains)), 2).assert_ran();

		let clear =
			IStorage::clearStorageCall { flags, isFixedKey: true, key: key.clone() }.abi_encode();
		run(outer, static_call(inner.0, through_inner(clear.clone())), 2).assert_denied();
		let take = IStorage::takeStorageCall { flags, isFixedKey: true, key }.abi_encode();
		run(outer, static_call(inner.0, through_inner(take)), 2).assert_denied();

		run(inner, through_inner(clear), 1).assert_ran();
	});
}
