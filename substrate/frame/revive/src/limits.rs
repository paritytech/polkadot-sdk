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

//! Limits that are observeable by contract code.
//!
//! It is important to never change this limits without supporting the old limits
//! for already deployed contracts. This is what the behaviour version stored with a contract's
//! code (`CodeInfo::behaviour_version`) is meant for. This is true for either increasing or
//! decreasing the limit.
//!
//! Limits in this file are different from the limits configured on the [`Config`] trait which are
//! generally only affect actions that cannot be performed by a contract: For example things related
//! to deposits and weights are allowed to be changed as they are paid by root callers which
//! are not contracts.
//!
//! Exceptions to this rule apply: Limits in the [`code`] module can be increased
//! without emulating the old values for existing contracts. Reason is that those limits are only
//! applied **once** at code upload time. Since this action cannot be performed by contracts we
//! can change those limits without breaking existing contracts. Please keep in mind that we should
//! only ever **increase** those values but never decrease.
//!
//! Exceptions: [`MAX_RECEIPT_LOGS_BYTES`] and the number of memory buffers that a call stack has
//! room for ([`frame_memory_buffers`]) apply to all code, including code that was deployed before
//! them, see their documentation.
//!
//! # Memory
//!
//! [`MEMORY_REQUIRED`] counts allocations per size class of the runtime's allocator, since freed
//! memory is only reused within its class. The buffers that hold the memory of a contract are
//! counted at run time by the call stack, see [`frame_memory_buffers`].

/// The amount of memory a call stack of [`CALL_STACK_DEPTH`] can take.
///
/// This is not a config knob but derived from the limits in this file.
pub const MEMORY_REQUIRED: u32 = memory_required(CALL_STACK_DEPTH + 1);

/// The maximum depth of the call stack.
///
/// A 0 means that no callings of other contracts are possible. In other words only the origin
/// called "root contract" is allowed to execute then.
pub const CALL_STACK_DEPTH: u32 = 25;

/// The size up to which every frame of a call stack can have a buffer for its memory.
///
/// The stack and the read-write data of a PVM contract and the memory of an EVM contract are
/// each backed by a buffer whose size is a power of two from [`PAGE_SIZE`] on. The call stack
/// counts these buffers, see [`frame_memory_buffers`]. A frame of PVM code that declares more
/// than the call stack has room for is not created. Code that declares a buffer larger than
/// this size is not accepted on upload. Code that was uploaded before this limit can declare
/// one: the call stack has room for a few buffers of each larger size, see
/// [`frame_memory_buffers`].
pub const PVM_MEMORY_REGION_BYTES: u32 = 512 * 1024;

/// The buffers of its own size class in which the runtime holds an extrinsic when it checks the
/// signature:
///
/// - the encoded extrinsic that the node passes to the runtime,
/// - the encoding that `frame_executive` makes of it for the block,
/// - the call that `frame_executive` decodes from that encoding,
/// - the encoded call that a decoded extrinsic keeps next to its call,
/// - the payload that was signed.
///
/// The code that a transaction uploads is in the decoded call.
const EXTRINSIC_COPIES: u32 = 5;

/// The buffers of [`EXTRINSIC_COPIES`] that the runtime still holds while it dispatches the
/// call: the encoded extrinsic that the node passed to the runtime and the decoded call.
const EXTRINSIC_COPIES_DISPATCHED: u32 = 2;

/// The memory the runtime needs to apply an extrinsic that runs a call stack.
///
/// It is [`MEMORY_REQUIRED`] plus what the rest of the runtime holds, counted per size class of
/// the allocator like [`MEMORY_REQUIRED`]: a buffer that is freed before the call stack runs,
/// or allocated after it returned, takes no room next to buffers of the same size that the
/// call stack holds. `max_extrinsic_len` is the length of the largest extrinsic of the normal
/// dispatch class.
pub const fn runtime_memory_required(max_extrinsic_len: u32) -> u32 {
	let extrinsic = transaction_memory(max_extrinsic_len, false);
	let eth_transaction = transaction_memory(MAX_TRANSACTION_PAYLOAD_SIZE, true);
	MEMORY_REQUIRED + if extrinsic > eth_transaction { extrinsic } else { eth_transaction }
}

/// What the rest of the runtime holds on top of the call stack while it applies a transaction
/// of `transaction_len` bytes. `eth` is whether the transaction is an Ethereum transaction,
/// which the Ethereum block builder adds to the block when the call stack returned.
const fn transaction_memory(transaction_len: u32, eth: bool) -> u32 {
	// The allocator serves nothing larger.
	let transaction_class = if transaction_len > sp_core::MAX_POSSIBLE_ALLOCATION {
		sp_core::MAX_POSSIBLE_ALLOCATION
	} else {
		size_class(transaction_len)
	};
	// A call that is nested in the call of an extrinsic keeps the bytes it was decoded from
	// until it is dispatched, see `frame_support::dispatch::CachedCall`. The buffer they are
	// collected in grows by doubling, which can take it to the next size class.
	let nested_call_class = if transaction_class < sp_core::MAX_POSSIBLE_ALLOCATION {
		2 * transaction_class
	} else {
		transaction_class
	};
	// The receipt is its logs and a few bytes more.
	let receipt_class = size_class(MAX_RECEIPT_LOGS_BYTES + 1);
	let mut total = 0;
	let mut class = MIN_SIZE_CLASS;
	while class <= sp_core::MAX_POSSIBLE_ALLOCATION {
		let call_stack =
			(CALL_STACK_DEPTH + 1) * frame_allocations(class) + stack_allocations(class);
		// The buffers of `class` held before the call stack runs, while it runs and after it
		// returned.
		let (mut before, mut during, mut after) = (0, 0, 0);
		if class == transaction_class {
			before += EXTRINSIC_COPIES;
			during += EXTRINSIC_COPIES_DISPATCHED;
			after += EXTRINSIC_COPIES_DISPATCHED;
		}
		// The logs of the transaction, which are collected while the call stack runs.
		if class == receipt_class {
			during += 1;
			after += 1;
		}
		if !eth && class == nested_call_class {
			before += 1;
			during += 1;
			after += 1;
		}
		if eth {
			// An Ethereum transaction has no signed payload and no nested call. Before the
			// call stack runs it is held decoded and as the copy for the block builder
			// instead. The block builder holds the transaction, its receipt and the receipt
			// before it, and one value that can grow to twice the size of a receipt.
			if class == transaction_class {
				before += 1;
				after += 1;
			}
			if class == receipt_class {
				after += 2;
			}
			if class == 2 * receipt_class {
				after += 1;
			}
		}
		let mut peak = during + call_stack;
		if before > peak {
			peak = before;
		}
		if after > peak {
			peak = after;
		}
		total += (peak - call_stack) * (class + ALLOCATION_HEADER_BYTES);
		class *= 2;
	}
	total
}

/// The size up to which every frame of a call stack can have a second buffer for its memory.
///
/// Code is accepted on upload when the buffer of the larger of its stack and its read-write
/// data is within [`PVM_MEMORY_REGION_BYTES`] and the buffer of the smaller one within this
/// size.
pub const PVM_MEMORY_SECOND_REGION_BYTES: u32 = 128 * 1024;

/// The maximum number of topics a call to [`crate::SyscallDoc::deposit_event`] can emit.
///
/// We set it to the same limit that ethereum has. It is unlikely to change.
pub const NUM_EVENT_TOPICS: u32 = 4;

/// Maximum size of an ethereum transaction's RLP encoded payload.
///
/// Room for the largest code blob and call data the pallet accepts, plus 64 KiB for the rest of
/// the transaction: its other fields, signature, access list and authorization list. An
/// `eth_transact` with a larger payload is rejected as an invalid transaction.
pub const MAX_TRANSACTION_PAYLOAD_SIZE: u32 = code::BLOB_BYTES + CALLDATA_BYTES + 64 * 1024;

/// Maximum size of storage items.
pub const STORAGE_BYTES: u32 = 416;

/// Maximum payload size of events.
pub const EVENT_BYTES: u32 = 64 * 1024;

/// Maximum number of bytes the logs of one ethereum transaction's receipt may take up.
///
/// Counted over the RLP encoding of every log the transaction keeps: address, topics and data,
/// each with its RLP headers. A log that would take the receipt past this limit fails the frame
/// that emits it with [`crate::Error::ReceiptTooLarge`], and the frame's state changes roll back
/// as for any other error. This includes a log the runtime mirrors on behalf of a contract inside
/// a frame. A mirrored log emitted outside any frame, such as while storage deposits are paid,
/// fails the whole transaction instead. If a storage layer inside the frame or the transaction
/// records the overflow and is then rolled back, the overflow flag rolls back with that layer's
/// other changes and fails nothing outside it.
///
/// The block's synthetic transaction, which collects logs emitted outside any ethereum
/// transaction, has the same limit. Nothing fails there: a log that does not fit stays a
/// substrate-only `ContractEmitted` event.
///
/// An Ethereum transaction stays below this limit: at the EIP-7825 cap of 2^24 gas it can log at
/// most about 2,092,700 bytes, by repeating `LOG0` over the same zeroed memory at 375 gas plus 8
/// gas per byte. This chain enforces neither that cap nor that `LOG` price, so a transaction here
/// can reach the limit.
///
/// The limit applies to all contracts, including those deployed before it, and is not selected by
/// a behaviour version. It counts the logs of every contract a transaction calls, and the Ethereum
/// block builder's memory and storage budget (`BLOCK_BUILDER_BYTES`) is derived from it.
pub const MAX_RECEIPT_LOGS_BYTES: u32 = 2 * 1024 * 1024;

/// The extra ref time charged per byte of an event's topics (32 bytes each) and data.
///
/// It bounds the event bytes (topics and data) a block can deposit; `integrity_test` checks that
/// this fits the storage available to the runtime. The Ethereum block builder is sized from
/// [`MAX_TRANSACTION_PAYLOAD_SIZE`] and [`MAX_RECEIPT_LOGS_BYTES`] instead.
pub const EXTRA_EVENT_CHARGE_PER_BYTE: u64 = 256 * 1024;

/// The maximum size for calldata and return data.
///
/// Please note that the calldata is limited to 128KB on geth anyways.
pub const CALLDATA_BYTES: u32 = 128 * 1024;

/// The maximum size of the transient storage in bytes.
///
/// This includes keys, values, and previous entries used for storage rollback.
pub const TRANSIENT_STORAGE_BYTES: u32 = 4 * 1024;

/// The maximum allowable length in bytes for (transient) storage keys.
pub const STORAGE_KEY_BYTES: u32 = 128;

/// The page size in which PolkaVM should allocate memory chunks.
pub const PAGE_SIZE: u32 = 4 * 1024;

/// The maximum amount of immutable bytes a single contract can store.
///
/// The current limit of 4kb allows storing up 16 U256 immutable variables.
/// Which should always be enough because Solidity allows for 16 local (stack) variables.
pub const IMMUTABLE_BYTES: u32 = 4 * 1024;

/// upperbound of memory that can be used by the EVM interpreter.
pub const EVM_MEMORY_BYTES: u32 = 1024 * 1024;

/// EVM interpreter stack limit.
pub const EVM_STACK_LIMIT: u32 = 1024;

/// Limits that are only enforced on code upload.
///
/// # Note
///
/// This limit can be increased later without breaking existing contracts
/// as it is only enforced at code upload time. Code already uploaded
/// will not be affected by those limits.
pub mod code {
	use super::{
		PAGE_SIZE, PVM_MEMORY_REGION_BYTES, PVM_MEMORY_SECOND_REGION_BYTES, memory_buffer_bytes,
	};
	use crate::{Config, Error, LOG_TARGET};
	use alloc::vec::Vec;
	use sp_runtime::{DispatchError, SaturatedConversion};

	/// The maximum length of a code blob in bytes.
	///
	/// This mostly exist to prevent parsing too big blobs and to
	/// have a maximum encoded length.
	pub const BLOB_BYTES: u32 = 1024 * 1024;

	/// The maximum amount of memory the interpreter is allowed to use for compilation artifacts.
	pub const INTERPRETER_CACHE_BYTES: u32 = 1024 * 1024;

	/// The maximum size of a basic block in number of instructions.
	///
	/// We need to limit the size of basic blocks because the interpreters lazy compilation
	/// compiles one basic block at a time. A malicious program could trigger the compilation
	/// of the whole program by creating one giant basic block otherwise.
	pub const BASIC_BLOCK_SIZE: u32 = 1000;

	/// The limit for memory that can be purged on demand.
	///
	/// It is the interpreter cache and the map of compiled blocks of a PVM frame. When a PVM
	/// frame starts, the innermost PVM frame that waits on a sub-call purges it. Hence we
	/// effectively only need to hold it once in RAM.
	pub const PURGABLE_MEMORY_LIMIT: u32 = INTERPRETER_CACHE_BYTES + 2 * 1024 * 1024;

	/// The limit for memory that needs to be kept alive for a contracts whole life time.
	///
	/// This means tuning this number affects the call stack depth.
	pub const BASELINE_MEMORY_LIMIT: u32 = BLOB_BYTES + 512 * 1024;

	/// Why [`check_pvm_code`] rejected a code blob.
	///
	/// The limits that were exceeded are reported alongside the measured value. They are not
	/// meant to be hard-coded by tooling since they may be raised in future releases.
	#[derive(Debug, PartialEq)]
	#[non_exhaustive]
	pub enum CodeRejection {
		/// The blob is larger than allowed. Sizes are in bytes.
		BlobTooLarge { size: u32, limit: u32 },
		/// A basic block is larger than allowed. Sizes are in number of instructions.
		BasicBlockTooLarge { size: u32, limit: u32 },
		/// The program needs more purgeable memory than allowed. Sizes are in bytes.
		PurgeableMemoryTooLarge { size: u32, limit: u32 },
		/// The program needs more baseline memory than allowed. Sizes are in bytes.
		BaselineMemoryTooLarge { size: u32, limit: u32 },
		/// The stack or the read-write data of the program needs a larger buffer than allowed,
		/// see [`PVM_MEMORY_REGION_BYTES`]. Sizes are in bytes.
		MemoryRegionTooLarge { size: u32, limit: u32 },
		/// The program contains an instruction that contracts are not allowed to use.
		InvalidInstruction,
		/// The blob failed to parse, is a 32 bit program, uses the wrong instruction set, or
		/// contains a malformed or unknown import.
		Malformed,
	}

	impl CodeRejection {
		/// The error the pallet returns on code upload for this rejection.
		fn into_error<T: Config>(self) -> Error<T> {
			match self {
				Self::BlobTooLarge { .. } => Error::<T>::BlobTooLarge,
				Self::BasicBlockTooLarge { .. } => Error::<T>::BasicBlockTooLarge,
				Self::PurgeableMemoryTooLarge { .. } |
				Self::BaselineMemoryTooLarge { .. } |
				Self::MemoryRegionTooLarge { .. } => Error::<T>::StaticMemoryTooLarge,
				Self::InvalidInstruction => Error::<T>::InvalidInstruction,
				Self::Malformed => Error::<T>::CodeRejected,
			}
		}
	}

	/// Make sure that the various program parts are within the defined limits.
	///
	/// This is the check the pallet runs on code upload. It is not generic over the runtime so
	/// that tooling can find out ahead of deployment whether a blob would be accepted.
	///
	/// The verdict only matches a production runtime when `pallet-revive` is built without the
	/// `runtime-benchmarks` feature. With it, a blob that uses the reserved `SENTINEL` ecalli
	/// passes here but is rejected with [`CodeRejection::InvalidInstruction`] on upload, and a
	/// blob that imports the benchmark-only `noop` syscall passes here but is rejected with
	/// [`CodeRejection::Malformed`]. Features unify across the build, so a dependency can
	/// enable it unasked.
	pub fn check_pvm_code(pvm_blob: &[u8]) -> Result<(), CodeRejection> {
		use polkavm_common::program::{
			EstimateInterpreterMemoryUsageArgs, ISA_ReviveV1, InstructionSetKind,
		};

		check_blob_size(pvm_blob)?;

		let available_syscalls = crate::vm::pvm::env::list_syscalls();

		let program = polkavm::ProgramBlob::parse(pvm_blob.into()).map_err(|err| {
			log::debug!(target: LOG_TARGET, "failed to parse polkavm blob: {err:?}");
			CodeRejection::Malformed
		})?;

		if !program.is_64_bit() {
			log::debug!(target: LOG_TARGET, "32bit programs are not supported.");
			Err(CodeRejection::Malformed)?;
		}

		if program.isa() != InstructionSetKind::ReviveV1 {
			log::debug!(target: LOG_TARGET, "Program instruction set '{}' is not '{}'", program.isa().name(), InstructionSetKind::ReviveV1.name());
			Err(CodeRejection::Malformed)?;
		}

		// Need to check that no non-existent syscalls are used. This allows us to add
		// new syscalls later without affecting already deployed code.
		for (idx, import) in program.imports().iter().enumerate() {
			// We are being defensive in case an attacker is able to somehow include
			// a lot of imports. This is important because we search the array of host
			// functions for every import.
			if idx == available_syscalls.len() {
				log::debug!(target: LOG_TARGET, "Program contains too many imports.");
				Err(CodeRejection::Malformed)?;
			}
			let Some(import) = import else {
				log::debug!(target: LOG_TARGET, "Program contains malformed import.");
				return Err(CodeRejection::Malformed);
			};
			if !available_syscalls.contains(&import.as_bytes()) {
				log::debug!(target: LOG_TARGET, "Program references unknown syscall: {}", import);
				Err(CodeRejection::Malformed)?;
			}
		}

		// This scans the whole program but we only do it once on code deployment.
		// It is safe to do unchecked math in u32 because the size of the program
		// was already checked above.
		let mut max_block_size: u32 = 0;
		let mut block_size: u32 = 0;
		let mut basic_block_count: u32 = 0;
		let mut instruction_count: u32 = 0;
		for inst in program.instructions_with_isa(ISA_ReviveV1) {
			use polkavm::program::Instruction;
			block_size += 1;
			instruction_count += 1;
			if inst.kind.opcode().starts_new_basic_block() {
				max_block_size = max_block_size.max(block_size);
				block_size = 0;
				basic_block_count += 1;
			}
			match inst.kind {
				Instruction::invalid => {
					log::debug!(target: LOG_TARGET, "invalid instruction at offset {}", inst.offset);
					return Err(CodeRejection::InvalidInstruction);
				},
				// Since polkavm `0.30.0` linker will fail if it detects sbrk instruction.
				// So this branch is never reached for programs built with polkavm >= 0.30.0.
				//
				// # Note
				//
				// The decoder might decode sbrk to `invalid` under our Revive isa. In this case,
				// this branch is _not_ hit for sbrk but the one above instead.
				Instruction::sbrk(_, _) => {
					log::debug!(target: LOG_TARGET, "sbrk instruction is not allowed. offset {}", inst.offset);
					return Err(CodeRejection::InvalidInstruction);
				},
				// Only benchmarking code is allowed to circumvent the import table. We might want
				// to remove this magic syscall number later. Hence we need to prevent contracts
				// from using it.
				//
				// The `as` conversion is fine here because we are just testing equality.
				#[cfg(not(feature = "runtime-benchmarks"))]
				Instruction::ecalli(idx) if idx as u32 == crate::SENTINEL => {
					log::debug!(target: LOG_TARGET, "reserved syscall idx {idx}. offset {}", inst.offset);
					return Err(CodeRejection::InvalidInstruction);
				},
				_ => (),
			}
		}
		max_block_size = max_block_size.max(block_size);

		if max_block_size > BASIC_BLOCK_SIZE {
			log::debug!(target: LOG_TARGET, "basic block too large: {max_block_size} limit: {BASIC_BLOCK_SIZE}");
			return Err(CodeRejection::BasicBlockTooLarge {
				size: max_block_size,
				limit: BASIC_BLOCK_SIZE,
			});
		}

		let usage_args = EstimateInterpreterMemoryUsageArgs::BoundedCache {
			max_cache_size_bytes: INTERPRETER_CACHE_BYTES,
			instruction_count,
			max_block_size,
			basic_block_count,
			page_size: PAGE_SIZE,
		};

		let program_info =
			program.estimate_interpreter_memory_usage(usage_args).map_err(|err| {
				log::debug!(target: LOG_TARGET, "failed to estimate memory usage of program: {err:?}");
				CodeRejection::Malformed
			})?;

		log::trace!(
			target: LOG_TARGET, "Contract memory usage: purgable={}/{} KB baseline={}/{}",
			program_info.purgeable_ram_consumption, PURGABLE_MEMORY_LIMIT,
			program_info.baseline_ram_consumption, BASELINE_MEMORY_LIMIT,
		);

		if program_info.purgeable_ram_consumption > PURGABLE_MEMORY_LIMIT {
			log::debug!(target: LOG_TARGET, "contract uses too much purgeable memory: {} limit: {}",
				program_info.purgeable_ram_consumption,
				PURGABLE_MEMORY_LIMIT,
			);
			return Err(CodeRejection::PurgeableMemoryTooLarge {
				size: program_info.purgeable_ram_consumption,
				limit: PURGABLE_MEMORY_LIMIT,
			});
		}

		if program_info.baseline_ram_consumption > BASELINE_MEMORY_LIMIT {
			log::debug!(target: LOG_TARGET, "contract uses too much baseline memory: {} limit: {}",
				program_info.baseline_ram_consumption,
				BASELINE_MEMORY_LIMIT,
			);
			return Err(CodeRejection::BaselineMemoryTooLarge {
				size: program_info.baseline_ram_consumption,
				limit: BASELINE_MEMORY_LIMIT,
			});
		}

		// The buffers of the stack and the read-write data, see `PVM_MEMORY_REGION_BYTES`.
		let stack = memory_buffer_bytes(program.stack_size());
		let rw_data = memory_buffer_bytes(program.rw_data_size());
		let (larger, smaller) = if stack > rw_data { (stack, rw_data) } else { (rw_data, stack) };
		for (size, limit) in
			[(larger, PVM_MEMORY_REGION_BYTES), (smaller, PVM_MEMORY_SECOND_REGION_BYTES)]
		{
			if size > limit {
				log::debug!(target: LOG_TARGET, "memory region too large: {size} limit: {limit}");
				return Err(CodeRejection::MemoryRegionTooLarge { size, limit });
			}
		}

		Ok(())
	}

	/// Runs [`check_pvm_code`] and turns a rejection into the pallet's dispatch error.
	pub fn enforce<T: Config>(pvm_blob: Vec<u8>) -> Result<Vec<u8>, DispatchError> {
		#[cfg(feature = "std")]
		if std::env::var_os("REVIVE_SKIP_VALIDATION").is_some() {
			check_blob_size(&pvm_blob).map_err(CodeRejection::into_error::<T>)?;
			log::warn!(target: LOG_TARGET, "Skipping validation because env var REVIVE_SKIP_VALIDATION is set");
			return Ok(pvm_blob);
		}

		check_pvm_code(&pvm_blob).map_err(CodeRejection::into_error::<T>)?;
		Ok(pvm_blob)
	}

	fn check_blob_size(pvm_blob: &[u8]) -> Result<(), CodeRejection> {
		let len: u64 = pvm_blob.len() as u64;
		if len > BLOB_BYTES.into() {
			log::debug!(target: LOG_TARGET, "contract blob too large: {len} limit: {BLOB_BYTES}");
			return Err(CodeRejection::BlobTooLarge {
				size: len.saturated_into(),
				limit: BLOB_BYTES,
			});
		}
		Ok(())
	}

	#[cfg(test)]
	mod tests {
		use super::{
			CodeRejection, PAGE_SIZE, PVM_MEMORY_REGION_BYTES, PVM_MEMORY_SECOND_REGION_BYTES,
			check_pvm_code,
		};
		use crate::{Error, tests::Test};
		use sp_runtime::DispatchError;

		fn to_error(rejection: CodeRejection) -> DispatchError {
			rejection.into_error::<Test>().into()
		}

		#[test]
		fn blob_too_large_maps_to_blob_too_large() {
			let rejection = CodeRejection::BlobTooLarge { size: 2, limit: 1 };
			assert_eq!(to_error(rejection), Error::<Test>::BlobTooLarge.into());
		}

		#[test]
		fn basic_block_too_large_maps_to_basic_block_too_large() {
			let rejection = CodeRejection::BasicBlockTooLarge { size: 2, limit: 1 };
			assert_eq!(to_error(rejection), Error::<Test>::BasicBlockTooLarge.into());
		}

		#[test]
		fn purgeable_memory_too_large_maps_to_static_memory_too_large() {
			let rejection = CodeRejection::PurgeableMemoryTooLarge { size: 2, limit: 1 };
			assert_eq!(to_error(rejection), Error::<Test>::StaticMemoryTooLarge.into());
		}

		#[test]
		fn baseline_memory_too_large_maps_to_static_memory_too_large() {
			let rejection = CodeRejection::BaselineMemoryTooLarge { size: 2, limit: 1 };
			assert_eq!(to_error(rejection), Error::<Test>::StaticMemoryTooLarge.into());
		}

		#[test]
		fn invalid_instruction_maps_to_invalid_instruction() {
			assert_eq!(
				to_error(CodeRejection::InvalidInstruction),
				Error::<Test>::InvalidInstruction.into()
			);
		}

		#[test]
		fn malformed_maps_to_code_rejected() {
			assert_eq!(to_error(CodeRejection::Malformed), Error::<Test>::CodeRejected.into());
		}

		#[test]
		fn memory_region_too_large_maps_to_static_memory_too_large() {
			let rejection = CodeRejection::MemoryRegionTooLarge { size: 2, limit: 1 };
			assert_eq!(to_error(rejection), Error::<Test>::StaticMemoryTooLarge.into());
		}

		/// A program that declares a stack and read-write data of the given sizes.
		fn program(stack_size: u32, rw_data_size: u32) -> Vec<u8> {
			polkavm_common::assembler::assemble(
				Some(polkavm_common::program::InstructionSetKind::ReviveV1),
				&format!(
					"%rw_data_size = {rw_data_size}\n%stack_size = {stack_size}\n\
					pub @deploy:\nret\npub @call:\nret\n"
				),
			)
			.unwrap()
		}

		#[test]
		fn declared_memory_within_the_limits_is_accepted() {
			let (first, second) = (PVM_MEMORY_REGION_BYTES, PVM_MEMORY_SECOND_REGION_BYTES);
			for (stack_size, rw_data_size) in [
				(0, 0),
				(first, 0),
				(0, first),
				(first, second),
				(second, first),
				(second, second),
				// Sizes are rounded up to pages.
				(first - 1, second - 1),
			] {
				assert_eq!(
					check_pvm_code(&program(stack_size, rw_data_size)),
					Ok(()),
					"stack_size={stack_size} rw_data_size={rw_data_size}"
				);
			}
		}

		#[test]
		fn declared_memory_over_the_limits_is_rejected() {
			let (first, second) = (PVM_MEMORY_REGION_BYTES, PVM_MEMORY_SECOND_REGION_BYTES);
			let rejected = |stack_size, rw_data_size| {
				let rejection = check_pvm_code(&program(stack_size, rw_data_size));
				// It does not matter which of the two is the larger one.
				assert_eq!(rejection, check_pvm_code(&program(rw_data_size, stack_size)));
				rejection
			};

			// The larger one needs a buffer of the next power of two.
			assert_eq!(
				rejected(first + 1, 0),
				Err(CodeRejection::MemoryRegionTooLarge { size: 2 * first, limit: first })
			);
			assert_eq!(
				rejected(first + PAGE_SIZE, second),
				Err(CodeRejection::MemoryRegionTooLarge { size: 2 * first, limit: first })
			);
			// The larger one is within its limit, the smaller one is not.
			assert_eq!(
				rejected(first, second + 1),
				Err(CodeRejection::MemoryRegionTooLarge { size: 2 * second, limit: second })
			);
			assert_eq!(
				rejected(2 * second, 2 * second),
				Err(CodeRejection::MemoryRegionTooLarge { size: 2 * second, limit: second })
			);
		}
	}
}

/// The size of the buffer that backs a memory region of `size` bytes: PolkaVM rounds the region
/// to pages and its buffer to the next power of two.
pub const fn memory_buffer_bytes(size: u32) -> u32 {
	if size == 0 {
		return 0;
	}
	let bytes = (size as u64).next_multiple_of(PAGE_SIZE as u64).next_power_of_two();
	if bytes > u32::MAX as u64 { u32::MAX } else { bytes as u32 }
}

/// The number of memory buffers of `size` bytes, a power of two, that the frames of a call
/// stack can hold at the same time. A buffer that can grow to `size` counts.
///
/// Every frame has room for the buffers of code within the upload limits, see
/// [`PVM_MEMORY_REGION_BYTES`]. Only code that was uploaded before these limits has a larger
/// buffer, up to the one of the largest memory region it could declare, see
/// [`code::BASELINE_MEMORY_LIMIT`]. A call stack has room for the buffers of one frame of such
/// code, and for `additional` more of each larger size, which is what the memory of the runtime
/// allows, see [`additional_memory_buffers`]. A frame of such code is created while the call
/// stack holds fewer buffers of its sizes.
///
/// The count applies to all code, including code that was deployed before it, and is not
/// selected by a behaviour version.
pub const fn frame_memory_buffers(size: u32, additional: u32) -> u32 {
	let deployed_code = deployed_code_memory_buffers(size);
	(CALL_STACK_DEPTH + 1) * frame_memory_allocations(size) +
		if deployed_code > 0 { deployed_code + additional } else { 0 }
}

/// The `additional` of [`frame_memory_buffers`] for a runtime with `runtime_memory` bytes of
/// memory, see [`crate::Config::RuntimeMemory`], whose largest extrinsic of the normal dispatch
/// class has `max_extrinsic_len` bytes.
///
/// It is one for every time that one buffer of each size above [`PVM_MEMORY_REGION_BYTES`]
/// fits into the memory that the runtime has on top of [`runtime_memory_required`], and at most
/// one for every frame of a call stack.
pub const fn additional_memory_buffers(runtime_memory: u32, max_extrinsic_len: u32) -> u32 {
	let required = runtime_memory_required(max_extrinsic_len);
	if runtime_memory <= required {
		return 0;
	}
	let mut buffers = 0;
	let mut class = 2 * PVM_MEMORY_REGION_BYTES;
	while deployed_code_memory_buffers(class) > 0 {
		buffers += class + ALLOCATION_HEADER_BYTES;
		class *= 2;
	}
	let additional = (runtime_memory - required) / buffers;
	if additional > CALL_STACK_DEPTH + 1 { CALL_STACK_DEPTH + 1 } else { additional }
}

/// The memory buffers of `class` that one frame of code from before the upload limits can have
/// on top of what is counted per frame: its stack and its read-write data can both be of a
/// size that is less than half of [`code::BASELINE_MEMORY_LIMIT`].
const fn deployed_code_memory_buffers(class: u32) -> u32 {
	if class <= PVM_MEMORY_REGION_BYTES || class > size_class(code::BASELINE_MEMORY_LIMIT) {
		0
	} else if class < code::BASELINE_MEMORY_LIMIT {
		2
	} else {
		1
	}
}

/// The smallest size class of the runtime's allocator.
const MIN_SIZE_CLASS: u32 = 8;

/// The bytes the runtime's allocator adds in front of every allocation.
const ALLOCATION_HEADER_BYTES: u32 = 8;

/// Allowance for the small allocations of a frame that [`frame_allocations`] does not count.
const FRAME_SMALL_ALLOCATIONS_BYTES: u32 = 64 * 1024;

/// Allowance for the small allocations of a call stack that [`stack_allocations`] does not
/// count, including the transient storage.
const STACK_SMALL_ALLOCATIONS_BYTES: u32 = 512 * 1024 + TRANSIENT_STORAGE_BYTES * 2;

/// The size class the runtime's allocator serves an allocation of `size` bytes from.
const fn size_class(size: u32) -> u32 {
	if size < MIN_SIZE_CLASS { MIN_SIZE_CLASS } else { size.next_power_of_two() }
}

/// The amount of memory a call stack of `frames` frames can take: for every size class, the
/// most allocations it can hold there at the same time.
///
/// Unchecked math is okay since we evaluate at compile time.
const fn memory_required(frames: u32) -> u32 {
	let mut total = crate::access_list::MAX_ACCESS_LIST_BYTES +
		STACK_SMALL_ALLOCATIONS_BYTES +
		frames * FRAME_SMALL_ALLOCATIONS_BYTES;
	let mut class = MIN_SIZE_CLASS;
	while class <= sp_core::MAX_POSSIBLE_ALLOCATION {
		let allocations = frames * frame_allocations(class) + stack_allocations(class);
		total += allocations * (class + ALLOCATION_HEADER_BYTES);
		class *= 2;
	}
	total
}

/// `count` if an allocation of up to `max_size` bytes can come from `class`, otherwise 0.
const fn up_to(max_size: u32, class: u32, count: u32) -> u32 {
	if class <= size_class(max_size) { count } else { 0 }
}

/// The memory buffers of `class` that are counted per frame: two up to
/// [`PVM_MEMORY_SECOND_REGION_BYTES`] and one up to [`PVM_MEMORY_REGION_BYTES`].
const fn frame_memory_allocations(class: u32) -> u32 {
	if class < PAGE_SIZE || class > PVM_MEMORY_REGION_BYTES {
		0
	} else if class > PVM_MEMORY_SECOND_REGION_BYTES {
		1
	} else {
		2
	}
}

/// The most allocations of `class` a frame can hold at the same time, for PVM or EVM code.
const fn frame_allocations(class: u32) -> u32 {
	// The call data and the output of the last call the frame made.
	let io = up_to(CALLDATA_BYTES, class, 2);
	let memory = frame_memory_allocations(class);

	// PVM: the code is read into a buffer with room for the largest blob.
	let pvm_code = if class == size_class(code::BLOB_BYTES) { 1 } else { 0 };
	let pvm = pvm_code + memory + io;

	// EVM: the memory, whose largest buffer is not among the counted memory buffers, the code
	// and its padded copy, the jump table with a bit per byte of code, and the stack.
	let evm_memory = if class == size_class(EVM_MEMORY_BYTES) || memory > 0 { 1 } else { 0 };
	let evm_code_bytes = revm::primitives::eip3860::MAX_INITCODE_SIZE as u32;
	let evm_code =
		up_to(evm_code_bytes + 64, class, 2) + up_to(evm_code_bytes.div_ceil(8), class, 1);
	let evm_stack = up_to(EVM_STACK_LIMIT * 32, class, 1);
	let evm = evm_memory + evm_code + evm_stack + io;

	if pvm > evm { pvm } else { evm }
}

/// The most allocations of `class` a call stack holds at the same time besides its frames.
/// Only the frame that runs holds them.
const fn stack_allocations(class: u32) -> u32 {
	// The interpreter's map of compiled blocks: 4 bytes per byte of code.
	let code_map = up_to(code::BLOB_BYTES * 4, class, 1);
	// The two vectors of the interpreter cache.
	let cache = up_to(code::INTERPRETER_CACHE_BYTES, class, 1) +
		up_to(code::INTERPRETER_CACHE_BYTES / 2, class, 1);
	// The encoded copy of the code that an upload writes to storage.
	let large_buffers = up_to(code::BASELINE_MEMORY_LIMIT, class, 1);
	// Keys, values, events and their encodings in host functions and pre-compiles.
	let small_buffers = up_to(CALLDATA_BYTES, class, 4);

	code_map + cache + large_buffers + small_buffers + deployed_code_memory_buffers(class)
}

// `frame_allocations` counts the largest buffer of the EVM memory with the PVM code buffer.
const _: () = assert!(
	PVM_MEMORY_REGION_BYTES.is_power_of_two() &&
		PVM_MEMORY_SECOND_REGION_BYTES.is_power_of_two() &&
		PVM_MEMORY_SECOND_REGION_BYTES <= PVM_MEMORY_REGION_BYTES &&
		EVM_MEMORY_BYTES == 2 * PVM_MEMORY_REGION_BYTES &&
		size_class(EVM_MEMORY_BYTES) == size_class(code::BLOB_BYTES),
	"the memory count of a frame is based on these sizes",
);

#[cfg(test)]
mod tests {
	use super::*;

	/// Pins the count, so that a change of it shows up in review.
	#[test]
	fn memory_required_is_as_documented() {
		assert_eq!(MEMORY_REQUIRED, 107_825_640);
		assert_eq!(memory_required(2) - memory_required(1), 3_158_704);
	}

	/// Pins what the integrity test requires for a block length of 5 MiB, of which three
	/// quarters are for normal extrinsics, as on Asset Hub Westend.
	#[test]
	fn runtime_memory_required_is_as_documented() {
		const MIB: u32 = 1024 * 1024;
		let max_extrinsic_len = 5 * MIB / 4 * 3;
		// Five copies of the extrinsic in the 4 MiB class, one of which the call stack has
		// room for already, and the bytes of a nested call in the next class.
		assert_eq!(transaction_memory(max_extrinsic_len, false), 4 * (4 * MIB + 8) + (8 * MIB + 8));
		// Three more buffers of the transaction's class than the call stack has, the receipt
		// and the one before it, and one value of twice their class.
		assert_eq!(
			transaction_memory(MAX_TRANSACTION_PAYLOAD_SIZE, true),
			3 * (2 * MIB + 8) + 2 * (4 * MIB + 8) + (8 * MIB + 8)
		);
		assert_eq!(runtime_memory_required(max_extrinsic_len), 132_991_504);
		assert!(runtime_memory_required(max_extrinsic_len) <= 128 * MIB);
		// The normal length can be up to 4 MiB, the next size class is too much for 128 MiB.
		assert_eq!(runtime_memory_required(4 * MIB), 132_991_504);
		assert!(runtime_memory_required(4 * MIB + 1) > 128 * MIB);
		// A length that no allocation can have counts as the largest one.
		assert_eq!(
			transaction_memory(u32::MAX, false),
			transaction_memory(sp_core::MAX_POSSIBLE_ALLOCATION, false)
		);
		assert!(transaction_memory(u32::MAX, false) > 5 * sp_core::MAX_POSSIBLE_ALLOCATION);
		// A small extrinsic takes no more than the call stack has room for, apart from the
		// copies that stay while the call is dispatched.
		assert_eq!(
			transaction_memory(1024, false),
			EXTRINSIC_COPIES_DISPATCHED * (1024 + 8) + (2048 + 8) + (4 * 1024 * 1024 + 8)
		);
	}

	#[test]
	fn every_memory_buffer_size_has_room() {
		let (first, second) = (PVM_MEMORY_REGION_BYTES, PVM_MEMORY_SECOND_REGION_BYTES);
		let frames = CALL_STACK_DEPTH + 1;
		// The sizes code can declare now: every frame of a call stack has room for them.
		assert_eq!(frame_memory_buffers(PAGE_SIZE, 0), 2 * frames);
		assert_eq!(frame_memory_buffers(second, 0), 2 * frames);
		assert_eq!(frame_memory_buffers(2 * second, 0), frames);
		assert_eq!(frame_memory_buffers(first, 0), frames);
		// The larger sizes that code from before the upload limit can declare, up to the buffer
		// of the largest memory region it could have: the buffers of one frame of such code.
		assert_eq!(memory_buffer_bytes(code::BASELINE_MEMORY_LIMIT), 4 * first);
		assert_eq!(frame_memory_buffers(2 * first, 0), 2);
		assert_eq!(frame_memory_buffers(4 * first, 0), 1);
		assert_eq!(frame_memory_buffers(8 * first, 0), 0);
		// What the runtime has room for on top applies to these sizes only.
		assert_eq!(frame_memory_buffers(2 * first, 3), 5);
		assert_eq!(frame_memory_buffers(4 * first, 3), 4);
		assert_eq!(frame_memory_buffers(8 * first, 3), 0);
		assert_eq!(frame_memory_buffers(first, 3), frames);
	}

	#[test]
	fn additional_memory_buffers_follow_the_runtime_memory() {
		const MIB: u32 = 1024 * 1024;
		let max_extrinsic_len = 5 * MIB / 4 * 3;
		let required = runtime_memory_required(max_extrinsic_len);
		// One buffer of 1 MiB and one of 2 MiB with their allocation headers.
		let buffers = 3 * MIB + 16;

		assert_eq!(additional_memory_buffers(0, max_extrinsic_len), 0);
		assert_eq!(additional_memory_buffers(required, max_extrinsic_len), 0);
		assert_eq!(additional_memory_buffers(required + buffers - 1, max_extrinsic_len), 0);
		assert_eq!(additional_memory_buffers(required + buffers, max_extrinsic_len), 1);
		assert_eq!(additional_memory_buffers(required + 2 * buffers, max_extrinsic_len), 2);
		// What nodes provide by default, and twice that.
		assert_eq!(additional_memory_buffers(128 * MIB, max_extrinsic_len), 0);
		assert_eq!(additional_memory_buffers(256 * MIB, max_extrinsic_len), CALL_STACK_DEPTH + 1);
		// A larger extrinsic leaves less room.
		assert_eq!(additional_memory_buffers(256 * MIB, 15 * MIB), 12);
	}
}
