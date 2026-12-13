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

//! Tests for the memory of a PVM frame: it is allocated in full when the frame starts, and the
//! caller of the frame is charged for that.
//!
//! The contracts are PolkaVM programs built here. The fixture build compiles every Solidity
//! contract with the same heap and stack size, so a fixture cannot choose the sizes of the
//! read-write data and the stack that its code declares, which is what these tests vary.

use crate::{
	Code, Config, Error, H160, TransactionLimits, Weight,
	call_builder::{CallSetup, VmBinaryModule},
	limits,
	metering::slope,
	test_utils::{ALICE, deposit_limit},
	tests::{ExtBuilder, Test, builder},
	vm::pvm_memory_weight,
	weights::WeightInfo,
};
use frame_support::traits::fungible::Mutate;
use polkavm_common::{
	abi::{MemoryMap, MemoryMapBuilder},
	program::{Instruction, InstructionSetKind, Reg},
	writer::ProgramBlobBuilder,
};
use sp_core::H256;
use sp_io::hashing::keccak_256;

/// Pages of read-write data and of stack that a contract declares.
#[derive(Clone, Copy)]
struct Memory {
	rw_data_pages: u32,
	stack_pages: u32,
}

impl Memory {
	/// Little memory. Its sizes take as many bytes in a program as those of [`Self::LARGE`].
	const SMALL: Self = Self { rw_data_pages: 4, stack_pages: 4 };

	/// About the most memory the upload check admits: 1 MiB and 480 KiB.
	const LARGE: Self = Self { rw_data_pages: 256, stack_pages: 120 };

	/// What a contract compiled by resolc with the default heap and stack size declares.
	const RESOLC: Self = Self { rw_data_pages: 33, stack_pages: 32 };

	fn rw_data_size(self) -> u32 {
		self.rw_data_pages * limits::PAGE_SIZE
	}

	fn stack_size(self) -> u32 {
		self.stack_pages * limits::PAGE_SIZE
	}

	/// Where the interpreter puts this memory.
	fn map(self) -> MemoryMap {
		MemoryMapBuilder::new(limits::PAGE_SIZE)
			.rw_data_size(self.rw_data_size())
			.stack_size(self.stack_size())
			.build()
			.unwrap()
	}

	/// The weight a frame's caller is charged for this memory.
	fn weight(self) -> Weight {
		pvm_memory_weight(self.rw_data_size(), 0, self.stack_size())
	}

	/// What a frame with [`Self::LARGE`] memory is charged more than one with [`Self::SMALL`].
	fn large_over_small() -> Weight {
		let difference = Self::LARGE.weight().saturating_sub(Self::SMALL.weight());
		assert!(difference.ref_time() > 0);
		assert_eq!(difference.proof_size(), 0);
		difference
	}

	/// A program that declares this memory, with `call` as the code of its `call` export.
	///
	/// The `deploy` export returns at once. The code is one basic block and must end it.
	fn program(self, imports: &[&[u8]], call: &[Instruction]) -> ProgramBlobBuilder {
		let mut code = vec![Instruction::jump_indirect(Reg::RA.into(), 0)];
		code.extend_from_slice(call);
		let mut builder = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
		builder.set_rw_data_size(self.rw_data_size());
		builder.set_stack_size(self.stack_size());
		imports.iter().for_each(|import| builder.add_import(import));
		builder.set_code(&code, &[]);
		builder.add_export_by_basic_block(0, b"deploy");
		builder.add_export_by_basic_block(1, b"call");
		builder
	}

	/// A contract that declares this memory and returns at once from both exports.
	///
	/// The code is the same for every memory, so two such contracts differ only in what they
	/// declare.
	fn contract(self) -> Vec<u8> {
		self.program(&[], &[Instruction::jump_indirect(Reg::RA.into(), 0)])
			.into_vec()
			.unwrap()
	}

	/// A contract that declares this memory and writes to all of it.
	///
	/// Its `call` export stores a byte in every page of the read-write data and of the stack,
	/// from the near end of each region to its far end. Then it has `call_data_copy` write 32
	/// bytes to the far end of each region. With 16 bytes of call data the host function
	/// writes the first half of them and zeroes the second.
	fn contract_using_all_memory(self) -> Vec<u8> {
		const COPIED: u32 = 32;
		let map = self.map();
		let reg = |reg: Reg| reg.into();
		let store = |address: u32| Instruction::store_imm_u8(address.cast_signed(), 1);
		let call_data_copy = |out_ptr: u32| {
			[
				Instruction::load_imm64(reg(Reg::A0), out_ptr.into()),
				Instruction::load_imm64(reg(Reg::A1), COPIED.into()),
				Instruction::load_imm64(reg(Reg::A2), 0),
				Instruction::ecalli(0),
			]
		};

		let mut call = Vec::new();
		// The read-write data grows upwards from its lowest address.
		call.extend(
			(1..=self.rw_data_pages)
				.map(|pages| store(map.rw_data_address() + pages * limits::PAGE_SIZE - 1)),
		);
		// The stack grows downwards from its highest address.
		call.extend(
			(1..=self.stack_pages)
				.map(|pages| store(map.stack_address_high() - pages * limits::PAGE_SIZE)),
		);
		if self.rw_data_pages > 0 {
			call.extend(call_data_copy(map.rw_data_range().end - COPIED));
		}
		if self.stack_pages > 0 {
			call.extend(call_data_copy(map.stack_address_low()));
		}
		call.push(Instruction::jump_indirect(reg(Reg::RA), 0));
		self.program(&[b"call_data_copy"], &call).into_vec().unwrap()
	}

	/// A contract that declares this memory and returns `len` bytes of it from `address`.
	///
	/// The code gives the read-write data the initial contents `rw_data`, and the read-write
	/// data is declared as `rw_data_size` bytes instead of whole pages.
	fn contract_returning(
		self,
		rw_data_size: u32,
		rw_data: Vec<u8>,
		address: u32,
		len: u32,
	) -> Vec<u8> {
		assert_eq!(rw_data_size.div_ceil(limits::PAGE_SIZE), self.rw_data_pages);
		let reg = |reg: Reg| reg.into();
		let mut builder = self.program(
			&[b"seal_return"],
			&[
				Instruction::load_imm64(reg(Reg::A0), 0),
				Instruction::load_imm64(reg(Reg::A1), address.into()),
				Instruction::load_imm64(reg(Reg::A2), len.into()),
				Instruction::ecalli(0),
				Instruction::trap,
			],
		);
		builder.set_rw_data_size(rw_data_size);
		builder.set_rw_data(rw_data);
		builder.into_vec().unwrap()
	}
}

/// How a [`caller`] starts the frame of its callee.
#[derive(Clone, Copy)]
enum Start {
	/// `call` with this ref time limit for the callee.
	Call { ref_time_limit: u64 },
	/// `delegate_call`.
	DelegateCall,
	/// `call_evm` with 2300 gas and no value, the shape of a Solidity `transfer` or `send`: the
	/// callee gets the call stipend and nothing else.
	CallWithStipend,
	/// `instantiate`. The call data is a code hash instead of an address.
	Instantiate,
}

/// A contract that starts a frame `count` times and traps unless every one succeeds.
///
/// The callee is the address in the call data, or the code hash for [`Start::Instantiate`].
fn caller(start: Start, count: u32) -> Vec<u8> {
	// A deposit limit of `U256::MAX`, then a value of zero.
	let mut ro_data = vec![0xff; 32];
	ro_data.extend([0; 32]);
	let map = MemoryMapBuilder::new(limits::PAGE_SIZE)
		.ro_data_size(64)
		.rw_data_size(32)
		.build()
		.unwrap();
	let deposit_ptr = u64::from(map.ro_data_address());
	let value_ptr = deposit_ptr + 32;
	// The call data is copied here.
	let callee_ptr = u64::from(map.rw_data_address());
	let (syscall, callee_len, args): (&[u8], u64, [u64; 6]) = match start {
		Start::Call { ref_time_limit } => (
			b"call",
			20,
			[callee_ptr, ref_time_limit, u64::MAX, (deposit_ptr << 32) | value_ptr, 0, u64::MAX],
		),
		Start::DelegateCall => {
			(b"delegate_call", 20, [callee_ptr, u64::MAX, u64::MAX, deposit_ptr, 0, u64::MAX])
		},
		Start::CallWithStipend => (
			b"call_evm",
			20,
			[0, callee_ptr, value_ptr, revm::interpreter::gas::CALL_STIPEND, 0, u64::MAX],
		),
		// The input is the code hash alone. Neither the address nor a salt is passed.
		Start::Instantiate => (
			b"instantiate",
			32,
			[
				u64::MAX,
				u64::MAX,
				(deposit_ptr << 32) | value_ptr,
				(32 << 32) | callee_ptr,
				u64::MAX,
				u64::MAX,
			],
		),
	};

	const LOOP: u32 = 2;
	const TRAP: u32 = 5;
	let reg = |reg: Reg| reg.into();
	let mut code = vec![
		// Block 0, the `deploy` export.
		Instruction::jump_indirect(reg(Reg::RA), 0),
		// Block 1, the `call` export.
		Instruction::load_imm64(reg(Reg::A0), callee_ptr),
		Instruction::load_imm64(reg(Reg::A1), callee_len),
		Instruction::load_imm64(reg(Reg::A2), 0),
		Instruction::ecalli(0),
		Instruction::load_imm64(reg(Reg::S0), count.into()),
		Instruction::fallthrough,
	];
	// Block 2, `LOOP`.
	code.extend(
		Reg::ARG_REGS
			.into_iter()
			.zip(args)
			.map(|(arg, value)| Instruction::load_imm64(reg(arg), value)),
	);
	code.extend([
		Instruction::ecalli(1),
		Instruction::branch_not_eq_imm(reg(Reg::A0), 0, TRAP),
		// Block 3.
		Instruction::add_imm_64(reg(Reg::S0), reg(Reg::S0), -1),
		Instruction::branch_not_eq_imm(reg(Reg::S0), 0, LOOP),
		// Block 4.
		Instruction::jump_indirect(reg(Reg::RA), 0),
		// Block 5, `TRAP`.
		Instruction::trap,
	]);

	let mut builder = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
	builder.set_ro_data_size(64);
	builder.set_ro_data(ro_data);
	builder.set_rw_data_size(32);
	builder.add_import(b"call_data_copy");
	builder.add_import(syscall);
	builder.set_code(&code, &[]);
	builder.add_export_by_basic_block(0, b"deploy");
	builder.add_export_by_basic_block(1, b"call");
	builder.into_vec().unwrap()
}

/// Instantiates `code` and returns the address of the contract.
fn deploy(code: Vec<u8>) -> H160 {
	// The salt keeps the addresses of two contracts with the same deployer apart.
	let salt = keccak_256(&code);
	builder::bare_instantiate(Code::Upload(code))
		.salt(Some(salt))
		.build_and_unwrap_contract()
		.addr
}

/// Instantiates a contract with [`Memory::SMALL`] and one with [`Memory::LARGE`].
fn deploy_small_and_large() -> (H160, H160) {
	let (small, large) = (Memory::SMALL.contract(), Memory::LARGE.contract());
	// With the same length, loading the code costs the same.
	assert_eq!(small.len(), large.len());
	(deploy(small), deploy(large))
}

/// Calls `dest` with `data` and returns the weight the transaction consumed.
fn call_weight(dest: H160, data: &[u8]) -> Weight {
	let outcome = builder::bare_call(dest).data(data.to_vec()).build();
	assert!(outcome.result.is_ok_and(|output| !output.did_revert()));
	outcome.weight_consumed
}

/// What `count` frames of the large contract cost more than `count` frames of the small one,
/// when `start` starts them.
fn large_over_small(start: Start, count: u32, small: &[u8], large: &[u8]) -> Weight {
	let caller = deploy(caller(start, count));
	call_weight(caller, large).saturating_sub(call_weight(caller, small))
}

fn run(test: impl FnOnce()) {
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000_000_000);
		test()
	});
}

#[test]
fn call_charges_the_caller_for_the_memory_of_the_callee() {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let call = Start::Call { ref_time_limit: u64::MAX };
		let (small, large) = (small.as_bytes(), large.as_bytes());

		// The first call of a transaction to a contract is cold.
		let cold = large_over_small(call, 1, small, large);
		assert_eq!(cold, Memory::large_over_small());

		// Every further call is hot, and is charged for the memory again.
		let cold_and_hot = large_over_small(call, 51, small, large);
		assert_eq!(cold_and_hot, Memory::large_over_small().saturating_mul(51));
	});
}

#[test]
fn delegate_call_charges_the_caller_for_the_memory_of_the_callee() {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let (small, large) = (small.as_bytes(), large.as_bytes());

		let cold = large_over_small(Start::DelegateCall, 1, small, large);
		assert_eq!(cold, Memory::large_over_small());

		let cold_and_hot = large_over_small(Start::DelegateCall, 51, small, large);
		assert_eq!(cold_and_hot, Memory::large_over_small().saturating_mul(51));
	});
}

#[test]
fn instantiate_charges_the_caller_for_the_memory_of_the_constructor() {
	run(|| {
		let (small, large) = (Memory::SMALL.contract(), Memory::LARGE.contract());
		let (small_hash, large_hash) = (keccak_256(&small), keccak_256(&large));
		deploy(small);
		deploy(large);

		let instantiated = large_over_small(Start::Instantiate, 1, &small_hash, &large_hash);
		assert_eq!(instantiated, Memory::large_over_small());

		let instantiated = large_over_small(Start::Instantiate, 3, &small_hash, &large_hash);
		assert_eq!(instantiated, Memory::large_over_small().saturating_mul(3));
	});
}

#[test]
fn transaction_is_charged_for_the_memory_of_its_first_frame() {
	run(|| {
		// The constructor of a contract the transaction uploads.
		let instantiate_weight = |code: Code, salt: u8| {
			let outcome = builder::bare_instantiate(code).salt(Some([salt; 32])).build();
			assert!(outcome.result.is_ok_and(|output| !output.result.did_revert()));
			outcome.weight_consumed
		};
		let (small, large) = (Memory::SMALL.contract(), Memory::LARGE.contract());
		assert_eq!(small.len(), large.len());
		let (small_hash, large_hash) = (H256(keccak_256(&small)), H256(keccak_256(&large)));
		let uploaded = instantiate_weight(Code::Upload(large), 1)
			.saturating_sub(instantiate_weight(Code::Upload(small), 1));
		assert_eq!(uploaded, Memory::large_over_small());

		// The constructor of code that is on chain.
		let existing = instantiate_weight(Code::Existing(large_hash), 2)
			.saturating_sub(instantiate_weight(Code::Existing(small_hash), 2));
		assert_eq!(existing, Memory::large_over_small());

		// A call.
		let (small, large) = deploy_small_and_large();
		let called = call_weight(large, &[]).saturating_sub(call_weight(small, &[]));
		assert_eq!(called, Memory::large_over_small());
	});
}

#[test]
fn frame_is_charged_for_the_pages_its_code_declares() {
	run(|| {
		// Both contracts get a buffer of 64 pages for their read-write data from the
		// interpreter, which rounds to powers of two. The charge is for the pages that are
		// zeroed, which are the declared ones.
		let (resolc, rounded) = (Memory::RESOLC, Memory { rw_data_pages: 64, ..Memory::RESOLC });
		let (resolc_code, rounded_code) = (resolc.contract(), rounded.contract());
		assert_eq!(resolc_code.len(), rounded_code.len());
		let more_pages = rounded.weight().saturating_sub(resolc.weight());
		assert!(more_pages.ref_time() > 0);

		let (resolc, rounded) = (deploy(resolc_code), deploy(rounded_code));
		assert_eq!(call_weight(rounded, &[]).saturating_sub(call_weight(resolc, &[])), more_pages);
	});
}

#[test]
fn frame_is_charged_for_the_initial_data_its_memory_is_filled_with() {
	run(|| {
		// Two contracts of the same length that declare the same memory. One has initial
		// contents for 33 of its 64 pages of read-write data, which the interpreter copies from
		// the code. The other one has these bytes as read-only data, which is not copied, and
		// its read-write data is zeroed.
		let memory = Memory { rw_data_pages: 64, ..Memory::RESOLC };
		let initial_len = 32 * limits::PAGE_SIZE + 1;
		let ret = [Instruction::jump_indirect(Reg::RA.into(), 0)];
		let mut copied = memory.program(&[], &ret);
		copied.set_ro_data_size(initial_len);
		copied.set_rw_data(vec![1; initial_len as usize]);
		let mut zeroed = memory.program(&[], &ret);
		zeroed.set_ro_data_size(initial_len);
		zeroed.set_ro_data(vec![1; initial_len as usize]);
		let (copied, zeroed) = (copied.into_vec().unwrap(), zeroed.into_vec().unwrap());
		assert_eq!(copied.len(), zeroed.len());

		let with_initial_data =
			pvm_memory_weight(memory.rw_data_size(), initial_len, memory.stack_size());
		assert_ne!(with_initial_data, memory.weight());
		let (copied, zeroed) = (deploy(copied), deploy(zeroed));
		assert_eq!(
			call_weight(copied, &[]).saturating_add(memory.weight()),
			call_weight(zeroed, &[]).saturating_add(with_initial_data),
		);
	});
}

#[test]
fn frame_is_charged_the_benchmark_for_a_zeroed_page() {
	run(|| {
		let per_page = |weight_of: fn(u32) -> Weight| slope(weight_of, 1);
		let rw_data_page = per_page(<Test as Config>::WeightInfo::pvm_memory_rw_data_per_page);
		let stack_page = per_page(<Test as Config>::WeightInfo::pvm_memory_stack_per_page);
		assert!(rw_data_page.ref_time() > 0 && stack_page.ref_time() > 0);

		// Contracts of the same length that differ in the pages they declare. Neither has
		// initial contents, so all of their memory is zeroed.
		let base = Memory::SMALL;
		let more_rw_data = Memory { rw_data_pages: base.rw_data_pages + 7, ..base };
		let more_stack = Memory { stack_pages: base.stack_pages + 5, ..base };
		let (base, more_rw_data, more_stack) =
			(base.contract(), more_rw_data.contract(), more_stack.contract());
		assert!(base.len() == more_rw_data.len() && base.len() == more_stack.len());

		let base = call_weight(deploy(base), &[]);
		assert_eq!(
			call_weight(deploy(more_rw_data), &[]).saturating_sub(base),
			rw_data_page.saturating_mul(7),
		);
		assert_eq!(
			call_weight(deploy(more_stack), &[]).saturating_sub(base),
			stack_page.saturating_mul(5),
		);
	});
}

#[test]
fn frame_is_not_created_when_its_memory_cannot_be_paid() {
	run(|| {
		let (small, large) = deploy_small_and_large();

		// The limit pays for the call of the small contract and, on top of it, for half of the
		// memory of the large one.
		let small_weight = call_weight(small, &[]);
		let weight_limit = small_weight.saturating_add(Memory::LARGE.weight().saturating_div(2));
		let call = |dest: H160| {
			builder::bare_call(dest)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit,
					deposit_limit: deposit_limit::<Test>(),
				})
				.build()
		};

		assert!(call(small).result.is_ok_and(|output| !output.did_revert()));
		let outcome = call(large);
		assert_eq!(outcome.result, Err(Error::<Test>::OutOfGas.into()));
		// The charge that failed is not taken, and the contract did not run: less is consumed
		// than by the call of the small contract.
		assert!(outcome.weight_consumed.ref_time() < small_weight.ref_time());
	});
}

#[test]
fn callee_with_less_gas_than_its_memory_costs_runs() {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let (small, large) = (small.as_bytes(), large.as_bytes());

		// The callee may use a fraction of what its memory costs. The charge does not come out
		// of that limit, so the call succeeds and the caller pays for the memory.
		let ref_time_limit = Memory::LARGE.weight().ref_time() / 8;
		let limited = large_over_small(Start::Call { ref_time_limit }, 1, small, large);
		assert_eq!(limited, Memory::large_over_small());
	});
}

#[test]
fn callee_with_only_the_call_stipend_runs() {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let (small, large) = (small.as_bytes(), large.as_bytes());

		let with_stipend = large_over_small(Start::CallWithStipend, 1, small, large);
		assert_eq!(with_stipend, Memory::large_over_small());
	});
}

#[test]
fn contract_can_use_the_memory_it_declares() {
	run(|| {
		let caller = deploy(caller(Start::Call { ref_time_limit: u64::MAX }, 3));
		for memory in [Memory::SMALL, Memory::RESOLC, Memory::LARGE] {
			let contract = deploy(memory.contract_using_all_memory());
			call_weight(contract, &[7; 16]);

			// Called by another contract, the frame is charged to that contract.
			call_weight(caller, contract.as_bytes());
		}
	});
}

#[test]
fn memory_is_allocated_before_the_contract_runs() {
	run(|| {
		for memory in [
			Memory::SMALL,
			Memory::RESOLC,
			Memory::LARGE,
			Memory { rw_data_pages: 0, stack_pages: 2 },
			Memory { rw_data_pages: 3, stack_pages: 0 },
		] {
			let code = memory.contract_using_all_memory();
			let hash = H256(keccak_256(&code));
			let mut setup = CallSetup::<Test>::new(VmBinaryModule { code, hash });
			let (mut ext, module) = setup.ext();
			let mut prepared = CallSetup::<Test>::prepare_call(&mut ext, module, vec![7; 16]);

			// From here on the interpreter cannot allocate memory for the contract: a write
			// that needs a buffer it does not have traps the contract, and fails the host
			// function that makes it. The contract writes to every page it declares, and so
			// do host functions on its behalf.
			prepared.forbid_memory_allocation();
			let result = prepared.call();
			assert!(result.is_ok_and(|output| !output.did_revert()));
		}
	});
}

#[test]
fn memory_starts_as_the_initial_data_of_the_code_and_zero() {
	run(|| {
		let page = limits::PAGE_SIZE;
		let memory = Memory { rw_data_pages: 3, stack_pages: 2 };
		let map = memory.map();
		// No byte of the initial contents is zero, the last one included.
		let initial = |len: u32| (0..len).map(|i| (i % 251) as u8 + 1).collect::<Vec<_>>();
		let returned =
			|code: Vec<u8>| builder::bare_call(deploy(code)).build_and_unwrap_result().data;

		for (rw_data_size, initial_len) in [
			// The initial contents fill the read-write data to its last byte.
			(3 * page, 3 * page),
			// The same for a size that is not whole pages. The rest of the last page is zero.
			(2 * page + 100, 2 * page + 100),
			(3 * page, page + 7),
			(3 * page, 1),
			(3 * page, 0),
		] {
			let rw_data = map.rw_data_range();
			let code = memory.contract_returning(
				rw_data_size,
				initial(initial_len),
				rw_data.start,
				3 * page,
			);
			let mut expected = initial(initial_len);
			expected.resize(rw_data.len(), 0);
			assert_eq!(
				returned(code),
				expected,
				"rw_data_size = {rw_data_size}, initial_len = {initial_len}"
			);
		}

		let stack = map.stack_range();
		let code = memory.contract_returning(3 * page, initial(3 * page), stack.start, 2 * page);
		assert_eq!(returned(code), vec![0; stack.len()]);
	});
}
