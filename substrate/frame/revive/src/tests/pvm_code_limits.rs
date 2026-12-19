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

//! Tests for the limits on the sections and the exports of a PVM code blob: they hold when code
//! is uploaded, and for stored code whenever it is run.
//!
//! The contracts are PolkaVM programs built here. The toolchain decides which sections and
//! exports a blob has, so a fixture cannot choose how many of them its code carries, which is
//! what these tests vary. Their caller is the Solidity fixture `Caller` on both backends.

use crate::{
	Code, CodeRejection, Config, Error, H160, Pallet, PristineCode, limits,
	limits::code::{BLOB_EXPORTS, BLOB_SECTIONS},
	test_utils::{ALICE, deposit_limit},
	tests::{
		Contracts, ExtBuilder, RuntimeOrigin, Test, builder,
		test_utils::{evm_value, get_balance, get_contract},
	},
};
use alloy_core::sol_types::SolCall;
use frame_support::{assert_err, assert_noop, assert_ok, traits::fungible::Mutate};
use pallet_revive_fixtures::{Caller, FixtureType, compile_module_with_type};
use polkavm_common::{
	program::{Instruction, InstructionSetKind, Reg},
	writer::ProgramBlobBuilder,
};
use sp_core::H256;
use sp_io::hashing::keccak_256;
use test_case::test_case;

/// A program whose blob has `sections` sections and `exports` exports. Its `deploy` and its
/// `call` export return at once.
///
/// The two are the last exports of the blob, and the other exports are never run. The blob has
/// an exports and a code section. Its other sections are optional sections of a kind that
/// PolkaVM does not know and skips. Their lengths take one, two and three bytes to encode.
fn program(sections: u32, exports: u32) -> ProgramBlobBuilder {
	let ret = Instruction::jump_indirect(Reg::RA.into(), 0);
	let mut builder = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
	builder.set_code(&[ret, ret], &[]);
	for _ in 2..exports {
		builder.add_export_by_basic_block(0, b"unused");
	}
	builder.add_export_by_basic_block(0, b"deploy");
	builder.add_export_by_basic_block(1, b"call");
	for (_, len) in (2..sections).zip([1, 200, 20_000].into_iter().cycle()) {
		builder.add_custom_section(0xff, vec![0; len]);
	}
	builder
}

/// The blob of [`program`].
fn contract(sections: u32, exports: u32) -> Vec<u8> {
	program(sections, exports).into_vec().unwrap()
}

/// A blob with as many sections and exports as allowed.
fn at_the_limits() -> Vec<u8> {
	contract(BLOB_SECTIONS, BLOB_EXPORTS)
}

/// A blob with one section more than allowed, and one with one export more than allowed.
fn over_a_limit() -> [(Vec<u8>, CodeRejection); 2] {
	[
		(
			contract(BLOB_SECTIONS + 1, BLOB_EXPORTS),
			CodeRejection::TooManySections { limit: BLOB_SECTIONS },
		),
		(
			contract(BLOB_SECTIONS, BLOB_EXPORTS + 1),
			CodeRejection::TooManyExports { size: BLOB_EXPORTS + 1, limit: BLOB_EXPORTS },
		),
	]
}

/// Instantiates `code` and returns the address of the contract.
fn deploy(code: Vec<u8>, salt: [u8; 32]) -> H160 {
	builder::bare_instantiate(Code::Upload(code))
		.salt(Some(salt))
		.build_and_unwrap_contract()
		.addr
}

/// Returns the address of a contract whose stored code is `code`, without an upload of `code`.
///
/// This is code that was stored before a limit existed. The contract is instantiated with code
/// within the limits, and `code` is then put in its place. The code info keeps the length of
/// the code it was written for, which only the charge for loading the code depends on.
fn deploy_unchecked(code: Vec<u8>) -> H160 {
	let addr = deploy(at_the_limits(), keccak_256(&code));
	PristineCode::<Test>::insert(get_contract(&addr).code_hash, code);
	addr
}

fn run(test: impl FnOnce()) {
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000_000_000);
		test()
	});
}

#[test]
fn upload_check_counts_sections_and_exports() {
	assert_eq!(crate::check_pvm_code(&at_the_limits()), Ok(()));
	for (code, rejection) in over_a_limit() {
		assert_eq!(crate::check_pvm_code(&code), Err(rejection));
	}
}

#[test]
fn code_at_the_limits_is_uploaded_and_runs() {
	run(|| {
		// The constructor runs here.
		let addr = deploy(at_the_limits(), [0; 32]);
		let output = builder::bare_call(addr).build_and_unwrap_result();
		assert!(!output.did_revert());
	});
}

#[test]
fn code_over_a_limit_cannot_be_uploaded() {
	run(|| {
		for (code, _) in over_a_limit() {
			let code_hash = H256(keccak_256(&code));
			assert_err!(
				builder::bare_instantiate(Code::Upload(code.clone())).build().result,
				Error::<Test>::CodeRejected,
			);
			assert_noop!(
				Contracts::upload_code(RuntimeOrigin::signed(ALICE), code, deposit_limit::<Test>()),
				Error::<Test>::CodeRejected,
			);
			assert!(!PristineCode::<Test>::contains_key(code_hash));
		}
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn stored_code_over_a_limit_is_rejected_when_it_is_run(caller_type: FixtureType) {
	run(|| {
		let caller = deploy(compile_module_with_type("Caller", caller_type).unwrap().0, [0; 32]);
		// The value sent to the contracts below. `caller` owns enough to send it many times.
		let native_value = 1_000_000;
		let value = evm_value(native_value, 0);
		let _ = Pallet::<Test>::set_evm_balance(&caller, value * 10);
		// What ALICE, `caller` and `callee` own.
		let balance = |addr: H160| Pallet::<Test>::evm_balance(&addr);
		let balances = |callee: H160| (get_balance(&ALICE), balance(caller), balance(callee));
		// Has `caller` make the call in `data`. The transaction succeeds and returns whether
		// the call did.
		let succeeds_through_caller = |data: Vec<u8>| {
			let output = builder::bare_call(caller).data(data).build_and_unwrap_result();
			assert!(!output.did_revert());
			// `normal` and `delegate` return the same types.
			Caller::normalCall::abi_decode_returns(&output.data).unwrap().success
		};
		let call = |callee: H160, value: u64| {
			Caller::normalCall {
				_callee: callee.0.into(),
				_value: value,
				_data: Vec::new().into(),
				_gas: u64::MAX,
			}
			.abi_encode()
		};
		let delegate_call = |callee: H160| {
			Caller::delegateCall {
				_callee: callee.0.into(),
				_data: Vec::new().into(),
				_gas: u64::MAX,
			}
			.abi_encode()
		};

		// Code within the limits runs, also when it is put in storage the way the code over a
		// limit is below.
		let callee = deploy_unchecked(contract(BLOB_SECTIONS - 1, BLOB_EXPORTS - 1));
		assert_ok!(builder::bare_call(callee).build().result);
		assert!(succeeds_through_caller(call(callee, 0)));
		assert!(succeeds_through_caller(delegate_call(callee)));
		// It receives the value that a transaction and that `caller` send to it.
		let (_, of_caller, of_callee) = balances(callee);
		assert_ok!(builder::bare_call(callee).native_value(native_value).build().result);
		assert!(succeeds_through_caller(call(callee, value.as_u64())));
		assert_eq!(balance(caller), of_caller - value);
		assert_eq!(balance(callee), of_callee + value * 2);

		for (code, _) in over_a_limit() {
			let callee = deploy_unchecked(code);
			let before = balances(callee);
			// A transaction that calls the contract fails, with and without value.
			assert_err!(builder::bare_call(callee).build().result, Error::<Test>::CodeRejected);
			assert_err!(
				builder::bare_call(callee).native_value(native_value).build().result,
				Error::<Test>::CodeRejected,
			);
			// A contract that calls it sees a failed call and carries on.
			assert!(!succeeds_through_caller(call(callee, 0)));
			assert!(!succeeds_through_caller(call(callee, value.as_u64())));
			assert!(!succeeds_through_caller(delegate_call(callee)));
			// No value was moved.
			assert_eq!(balances(callee), before);
		}
	});
}

#[test]
fn stored_code_over_a_limit_cannot_be_instantiated() {
	run(|| {
		// Instantiates the stored code of `contract` once more, at an address of its own.
		let instantiate = |contract: H160| {
			builder::bare_instantiate(Code::Existing(get_contract(&contract).code_hash))
				.salt(None)
				.build()
				.result
		};

		assert_ok!(instantiate(deploy_unchecked(contract(BLOB_SECTIONS - 1, BLOB_EXPORTS - 1))));

		for (code, _) in over_a_limit() {
			let contract = deploy_unchecked(code);
			assert_noop!(instantiate(contract), Error::<Test>::CodeRejected);
		}
	});
}

#[test]
fn stored_code_over_a_limit_is_not_charged_for_the_memory_it_declares() {
	run(|| {
		// The weight of a transaction that calls a contract whose stored code declares
		// `rw_data_pages` pages of read-write data. The memory configuration is one more
		// section of the blob.
		let call_weight = |sections: u32, rw_data_pages: u32| {
			let mut program = program(sections - 1, BLOB_EXPORTS);
			program.set_rw_data_size(rw_data_pages * limits::PAGE_SIZE);
			let outcome = builder::bare_call(deploy_unchecked(program.into_vec().unwrap())).build();
			(outcome.result.map(|_| ()), outcome.weight_consumed)
		};

		// A frame of code within the limits is charged for the pages its code declares.
		let (small, large) = (call_weight(BLOB_SECTIONS, 1), call_weight(BLOB_SECTIONS, 64));
		assert_eq!((small.0, large.0), (Ok(()), Ok(())));
		assert!(large.1.ref_time() > small.1.ref_time());

		// Code over a limit is rejected before a frame gets its memory.
		let (small, large) =
			(call_weight(BLOB_SECTIONS + 1, 1), call_weight(BLOB_SECTIONS + 1, 64));
		assert_eq!(small.0, Err(Error::<Test>::CodeRejected.into()));
		assert_eq!(small, large);
	});
}
