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

use super::{slope, weight_of_evm_call, weight_of_solc_call};
use crate::{
	Code, Config, Error, ExecReturnValue, LOG_TARGET, Weight,
	evm::decode_revert_reason,
	limits::EVM_MEMORY_BYTES,
	precompiles::Token,
	test_utils::{ALICE, builder::Contract},
	tests::{Contracts, ExtBuilder, Test, builder},
	vm::evm::EvmDispatch,
	weights::WeightInfo,
};
use alloy_core::{
	primitives::U256,
	sol_types::{SolCall, SolInterface},
};
use frame_support::traits::fungible::Mutate;
use pallet_revive_fixtures::{
	FixtureType, FrameMemory, Memory, MemoryEvmOnly, compile_module_with_type,
};
use pallet_revive_uapi::ReturnFlags;
use pretty_assertions::assert_eq;
use revm::bytecode::opcode::{CALLDATACOPY, CODECOPY, MCOPY, PUSH0, RETURNDATACOPY, STOP};
use test_case::test_case;

type Weights = <Test as Config>::WeightInfo;

#[test]
fn memory_limit_works() {
	let (code, _) = compile_module_with_type("Memory", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let test_cases = [
			(
				"Writing 1 byte from 0 to the limit - 1 should work.",
				Memory::expandMemoryCall {
					memorySize: (crate::limits::EVM_MEMORY_BYTES - 1) as u64,
				},
				Ok(ExecReturnValue { data: vec![0u8; 32], flags: ReturnFlags::empty() }),
			),
			(
				"Writing 1 byte from the limit should revert.",
				Memory::expandMemoryCall { memorySize: crate::limits::EVM_MEMORY_BYTES as u64 },
				Err(Error::<Test>::OutOfGas.into()),
			),
		];

		for (reason, data, expected_result) in test_cases {
			let result = builder::bare_call(addr).data(data.abi_encode()).build().result;
			assert_eq!(result, expected_result, "{reason}");
		}
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn memory_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Memory", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(Memory::MemoryCalls::testMemory(Memory::testMemoryCall {}).abi_encode())
			.build_and_unwrap_result();
		if result.flags == ReturnFlags::REVERT {
			if let Some(revert_msg) = decode_revert_reason(&result.data) {
				log::error!(target: LOG_TARGET, "Revert message: {}", revert_msg);
			} else {
				log::error!(target: LOG_TARGET, "Revert without message, raw data: {:?}", result.data);
			}
		}
		assert!(!result.did_revert(), "test reverted");
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn msize_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Memory", fixture_type).unwrap();

	let offset = 512u64;

	ExtBuilder::default().build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(Memory::MemoryCalls::testMsize(Memory::testMsizeCall { offset }).abi_encode())
			.build_and_unwrap_result();
		assert!(!result.did_revert(), "test reverted");
		let decoded = Memory::testMsizeCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(offset + 32, decoded, "memory test should return {}", offset + 32);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn mcopy_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("Memory", fixture_type).unwrap();

	let expected_value = 0xBE;

	ExtBuilder::default().build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(
				Memory::MemoryCalls::testMcopy(Memory::testMcopyCall {
					dstOffset: 512,
					offset: 0,
					size: 32,
					value: expected_value,
				})
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!result.did_revert(), "test reverted");
		let decoded = Memory::testMcopyCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(expected_value, decoded, "memory test should return {expected_value}");
	});
}

#[test]
fn mcopy_charges_each_byte_after_the_first_64() {
	let weight_of = |len: u32| {
		weight_of_solc_call(
			"Memory",
			Memory::mcopyWithoutGrowthCall { len: U256::from(len) }.abi_encode(),
		)
	};

	let empty = weight_of(0);
	let fixed = weight_of(64);
	let one_more = weight_of(65);

	// A zero-length copy pays the fixed part too.
	assert_eq!(fixed, empty);
	assert_eq!(one_more, fixed.saturating_add(slope(Weights::evm_mcopy_per_byte)));
}

#[test]
fn mstore_at_a_high_offset_charges_growth_and_reallocation() {
	// The fixture expands memory to 1 KiB before the store.
	const EXPANDED_BYTES: u32 = 1024;
	let weight_of = |offset: u32| {
		weight_of_solc_call(
			"Memory",
			Memory::mstoreAtCall { offset: U256::from(offset) }.abi_encode(),
		)
	};

	let without_growth = weight_of(0);
	let to_the_limit = weight_of(EVM_MEMORY_BYTES - 32);

	// Growing past the 4 KiB buffer replaces it with one of the next power of two.
	let growth = slope(Weights::evm_memory_grow)
		.saturating_mul(((EVM_MEMORY_BYTES - EXPANDED_BYTES) / 32).into())
		.saturating_add(Weights::evm_memory_reallocate(EVM_MEMORY_BYTES.next_power_of_two() / 32));
	assert_eq!(to_the_limit, without_growth.saturating_add(growth));
}

#[test]
fn return_charges_copying_its_output() {
	// The fixture expands memory to 64 KiB before returning.
	const LEN: u32 = 64 * 1024;
	let weight_of = |len: u32| {
		weight_of_solc_call(
			"Memory",
			Memory::returnPrefixCall { len: U256::from(len) }.abi_encode(),
		)
	};

	let empty = weight_of(0);
	let large = weight_of(LEN);

	assert_eq!(large, empty.saturating_add(Weights::evm_memory_copy_out(LEN)));
}

#[test_case(CALLDATACOPY; "calldatacopy")]
#[test_case(CODECOPY; "codecopy")]
#[test_case(RETURNDATACOPY; "returndatacopy")]
fn copy_opcodes_charge_only_per_byte_work(opcode: u8) {
	let (code, _) = compile_module_with_type("MemoryEvmOnly", FixtureType::Solc)
		.expect("the EVM copy fixture compiled");
	let weight_of = |len: u32| {
		let len = U256::from(len);
		let data = match opcode {
			CALLDATACOPY => MemoryEvmOnly::calldatacopyWithoutGrowthCall { len }.abi_encode(),
			CODECOPY => MemoryEvmOnly::codecopyWithoutGrowthCall { len }.abi_encode(),
			RETURNDATACOPY => MemoryEvmOnly::returndatacopyWithoutGrowthCall { len }.abi_encode(),
			_ => unreachable!("only the three EVM copy op-codes are tested"),
		};
		ExtBuilder::default().build().execute_with(|| {
			<Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
			let Contract { addr, .. } =
				builder::bare_instantiate(Code::Upload(code.clone())).build_and_unwrap_contract();
			let source = match opcode {
				CALLDATACOPY => data.clone(),
				CODECOPY => Contracts::code(&addr),
				RETURNDATACOPY => vec![0x2a; 64],
				_ => unreachable!("only the three EVM copy op-codes are tested"),
			};
			let output = builder::bare_call(addr).data(data).build();
			let result = output.result.expect("the copy call succeeded");
			assert!(!result.did_revert(), "the copy call reverted");
			let mut expected = vec![0; 64];
			let copied = len.to::<usize>().min(source.len());
			expected[..copied].copy_from_slice(&source[..copied]);
			assert_eq!(result.data, expected);
			output.weight_consumed
		})
	};

	let empty = weight_of(0);
	for len in [1, 32, 64] {
		let per_byte =
			Weights::seal_copy_to_contract(len).saturating_sub(Weights::seal_copy_to_contract(0));
		assert_eq!(weight_of(len), empty.saturating_add(per_byte), "copy length {len}");
	}
}

#[test_case(CALLDATACOPY, Weights::evm_calldatacopy_opcode; "calldatacopy")]
#[test_case(CODECOPY, Weights::evm_codecopy_opcode; "codecopy")]
#[test_case(RETURNDATACOPY, Weights::evm_returndatacopy_opcode; "returndatacopy")]
#[test_case(MCOPY, Weights::evm_mcopy_opcode; "mcopy")]
fn zero_length_copies_pay_their_fixed_charge(opcode: u8, fixed_weight: fn(u32) -> Weight) {
	// Both programs push the same zero operands and load the same number of code bytes.
	// The baseline stops before the copy; its last STOP is padding.
	let baseline = weight_of_evm_call(vec![PUSH0, PUSH0, PUSH0, STOP, STOP]);
	let with_copy = weight_of_evm_call(vec![PUSH0, PUSH0, PUSH0, opcode, STOP]);
	let expected =
		<EvmDispatch as Token<Test>>::weight(&EvmDispatch).saturating_add(slope(fixed_weight));

	assert_eq!(with_copy, baseline.saturating_add(expected));
}

/// Calls `FrameMemory::recurse` and returns the number of frames that ran.
fn frames_run(addr: sp_core::H160, calls_left: u32, memory_size: u32) -> u32 {
	let result = builder::bare_call(addr)
		.data(
			FrameMemory::recurseCall { callsLeft: calls_left, memorySize: memory_size.into() }
				.abi_encode(),
		)
		.build_and_unwrap_result();
	assert!(!result.did_revert());
	FrameMemory::recurseCall::abi_decode_returns(&result.data).unwrap()
}

/// What a call stack counts for the memory of its frames leaves room for a call stack of the
/// full depth of the code that solc and resolc produce by default.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn call_stack_of_the_full_depth_has_room_for_the_memory_of_its_frames(fixture_type: FixtureType) {
	use crate::limits::CALL_STACK_DEPTH;
	let (code, _) = compile_module_with_type("FrameMemory", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// PVM code has the memory it declares from the start of its frame. EVM code starts
		// without memory.
		assert_eq!(frames_run(addr, CALL_STACK_DEPTH, 0), CALL_STACK_DEPTH + 1);
		// Memory within the heap that resolc declares by default, in every frame.
		assert_eq!(frames_run(addr, CALL_STACK_DEPTH, 64 * 1024), CALL_STACK_DEPTH + 1);
		// The call stack counts anew for the next call stack.
		assert_eq!(frames_run(addr, CALL_STACK_DEPTH, 64 * 1024), CALL_STACK_DEPTH + 1);
	});
}

/// The memory of EVM code grows to its limit in every frame of a call stack of the full depth.
/// PVM code cannot grow its memory.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn memory_grows_to_its_limit_at_the_full_call_depth(fixture_type: FixtureType) {
	use crate::limits::CALL_STACK_DEPTH;
	let (code, _) = compile_module_with_type("FrameMemory", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		match fixture_type {
			FixtureType::Solc => {
				assert_eq!(
					frames_run(addr, CALL_STACK_DEPTH, EVM_MEMORY_BYTES),
					CALL_STACK_DEPTH + 1
				);
				// A byte more is over the limit in the first frame already.
				let result = builder::bare_call(addr)
					.data(
						FrameMemory::recurseCall {
							callsLeft: 0,
							memorySize: u64::from(EVM_MEMORY_BYTES) + 1,
						}
						.abi_encode(),
					)
					.build()
					.result;
				assert_eq!(result, Err(Error::<Test>::OutOfGas.into()));
			},
			// The heap that resolc declares by default is smaller than the limit of the EVM
			// memory. A write past it fails the frame.
			_ => {
				let result = builder::bare_call(addr)
					.data(
						FrameMemory::recurseCall {
							callsLeft: 0,
							memorySize: EVM_MEMORY_BYTES.into(),
						}
						.abi_encode(),
					)
					.build()
					.result;
				assert_eq!(result, Err(Error::<Test>::ContractTrapped.into()));
			},
		}
	});
}

/// PVM code that declares a stack of `stack_size` and read-write data of `rw_data_size` bytes.
/// Its `call` export runs `body`.
fn pvm_program_with_memory(stack_size: u32, rw_data_size: u32, body: &str) -> Vec<u8> {
	polkavm_common::assembler::assemble(
		Some(polkavm_common::program::InstructionSetKind::ReviveV1),
		&format!(
			"%rw_data_size = {rw_data_size}\n%stack_size = {stack_size}\n\
			pub @deploy:\nret\npub @call:\n{body}\n"
		),
	)
	.unwrap()
}

/// PVM code that declares a stack of `stack_size` bytes. Its `call` export calls `callee` with
/// the input it got, ignores the result and returns.
fn pvm_program_calling(stack_size: u32, callee: sp_core::H160) -> Vec<u8> {
	use pallet_revive_uapi::CallFlags;
	use polkavm_common::{
		abi::MemoryMapBuilder,
		program::{Instruction, InstructionSetKind, Reg},
		writer::ProgramBlobBuilder,
	};

	// The callee address padded to 32 bytes, the deposit limit and the value.
	let mut ro_data = vec![0u8; 32];
	ro_data[..20].copy_from_slice(callee.as_bytes());
	ro_data.extend([u8::MAX; 32]);
	ro_data.extend([0u8; 32]);
	// A page of read-write data for the length of the output, which the call writes when it
	// fails.
	let memory_map = MemoryMapBuilder::new(crate::limits::PAGE_SIZE)
		.ro_data_size(ro_data.len() as u32)
		.rw_data_size(crate::limits::PAGE_SIZE)
		.stack_size(stack_size)
		.build()
		.unwrap();
	let ro_data_address = u64::from(memory_map.ro_data_address());
	let output_len_address = u64::from(memory_map.rw_data_address());
	let pack_hi_lo = |hi: u64, lo: u64| (hi << 32) | lo;

	let mut blob = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
	blob.set_stack_size(stack_size);
	blob.set_rw_data_size(crate::limits::PAGE_SIZE);
	blob.set_ro_data_size(ro_data.len() as u32);
	blob.set_ro_data(ro_data);
	blob.add_import(b"call");
	blob.add_export_by_basic_block(0, b"deploy");
	blob.add_export_by_basic_block(1, b"call");
	blob.set_code(
		&[
			// deploy: return
			Instruction::jump_indirect(Reg::RA.into(), 0),
			// call: call the callee with the forwarded input and without output, then return
			Instruction::load_imm64(
				Reg::A0.into(),
				pack_hi_lo(CallFlags::FORWARD_INPUT.bits().into(), ro_data_address),
			),
			Instruction::load_imm64(Reg::A1.into(), u64::MAX),
			Instruction::load_imm64(Reg::A2.into(), u64::MAX),
			Instruction::load_imm64(
				Reg::A3.into(),
				pack_hi_lo(ro_data_address + 32, ro_data_address + 64),
			),
			Instruction::load_imm64(Reg::A4.into(), 0),
			Instruction::load_imm64(
				Reg::A5.into(),
				pack_hi_lo(output_len_address, u32::MAX.into()),
			),
			Instruction::ecalli(0),
			Instruction::jump_indirect(Reg::RA.into(), 0),
		],
		&[],
	);
	blob.to_vec().unwrap()
}

/// Code that is on chain from before the upload limits can need a memory buffer that a call
/// stack has room for only [`crate::limits::DEPLOYED_CODE_MEMORY_BUFFERS`] times. A contract
/// that calls such code sees the call fail when there is no room, and a frame of such code
/// gives its buffers back when it returns or traps.
///
/// The Solidity contract is the caller. Only the code over the limits is assembled here, since
/// neither compiler produces it.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn calls_to_code_over_the_memory_limits_need_room_in_the_call_stack(fixture_type: FixtureType) {
	use crate::{PristineCode, limits, tests::test_utils::place_contract};
	use sp_core::{H160, H256};
	use sp_runtime::AccountId32;

	let (code, _) = compile_module_with_type("FrameMemory", fixture_type).unwrap();
	// A stack whose buffer is twice the largest that code can declare now.
	let large = limits::PVM_MEMORY_REGION_BYTES + limits::PAGE_SIZE;
	let room = limits::DEPLOYED_CODE_MEMORY_BUFFERS;

	ExtBuilder::default().build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let instantiate = |salt: u8| {
			builder::bare_instantiate(Code::Upload(code.clone()))
				.salt(Some([salt; 32]))
				.build_and_unwrap_contract()
				.addr
		};

		// Places code without the upload check, which rejects it.
		let mut placed = 0u8;
		let mut place = |code: Vec<u8>| {
			assert!(crate::check_pvm_code(&code).is_err());
			placed += 1;
			let code_hash = H256(sp_io::hashing::keccak_256(&code));
			PristineCode::<Test>::insert(code_hash, code);
			let mut account = [0x50 + placed; 32];
			account[20..].fill(0xee);
			place_contract(&AccountId32::new(account), code_hash);
			H160([0x50 + placed; 20])
		};
		let returns = place(pvm_program_with_memory(large, 0, "ret"));
		let traps = place(pvm_program_with_memory(large, 0, "trap"));
		// Two buffers of that size in one frame are more than a call stack has room for.
		let fits_no_call_stack = place(pvm_program_with_memory(large, large, "ret"));

		let caller = instantiate(1);
		let call_repeatedly = |callee: H160, target: H160, calls: u32| {
			builder::bare_call(callee)
				.data(
					FrameMemory::callRepeatedlyCall { target: target.0.into(), calls }.abi_encode(),
				)
				.build_and_unwrap_result()
		};
		let succeeded = |target: H160, calls: u32| {
			let result = call_repeatedly(caller, target, calls);
			assert!(!result.did_revert());
			FrameMemory::callRepeatedlyCall::abi_decode_returns(&result.data).unwrap()
		};

		// One call after the other: a frame gives its buffers back when it returns or traps,
		// so every call gets a frame.
		assert_eq!(succeeded(returns, room + 2), room + 2);
		assert_eq!(succeeded(traps, room + 2), 0);
		assert_eq!(succeeded(returns, room + 2), room + 2);

		// Code that fits no call stack gets no frame. Its caller keeps running, whether it is
		// EVM or PVM code.
		assert_eq!(succeeded(fits_no_call_stack, 3), 0);
		assert_eq!(succeeded(returns, 1), 1);

		// Frames of such code below the Solidity contract hold the buffers of that size, so
		// the calls of the contract to code that needs one get no frame.
		let caller = instantiate(2);
		let mut outermost = caller;
		for _ in 0..room {
			outermost = place(pvm_program_calling(large, outermost));
		}
		assert!(!call_repeatedly(outermost, returns, 3).did_revert());
		let state = |data: Vec<u8>| builder::bare_call(caller).data(data).build_and_unwrap_result();
		let finished = FrameMemory::finishedCall::abi_decode_returns(
			&state(FrameMemory::finishedCall {}.abi_encode()).data,
		)
		.unwrap();
		let succeeded = FrameMemory::succeededCall::abi_decode_returns(
			&state(FrameMemory::succeededCall {}.abi_encode()).data,
		)
		.unwrap();
		match fixture_type {
			// EVM code sees a failed call and keeps running.
			FixtureType::Solc => assert_eq!((finished, succeeded), (true, 0)),
			// PVM code traps, as it does when the call stack is at its full depth. What the
			// frame wrote is rolled back.
			_ => assert_eq!((finished, succeeded), (false, 0)),
		}
		// The same call from the top of a call stack finds room again.
		assert!(!call_repeatedly(caller, returns, 1).did_revert());
	});
}
