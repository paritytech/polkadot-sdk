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

use core::alloc::{GlobalAlloc, Layout};
#[cfg(not(feature = "chunk-allocator"))]
use core::ptr;

/// The type used to store the offset between the real pointer and the returned pointer.
#[cfg(not(feature = "chunk-allocator"))]
type Offset = u16;

/// The length of [`Offset`].
#[cfg(not(feature = "chunk-allocator"))]
const OFFSET_LENGTH: usize = core::mem::size_of::<Offset>();

/// Allocator used by Substrate from within the runtime.
///
/// The allocator needs to align the returned pointer to given layout. We assume that on the host
/// side the freeing-bump allocator is used with a fixed alignment of `8` and a `HEADER_SIZE` of
/// `8`. The freeing-bump allocator is storing the header in the 8 bytes before the actual pointer
/// returned by `alloc`. The problem is that the runtime not only sees pointers allocated by this
/// `RuntimeAllocator`, but also pointers allocated by the host. The header is stored as a
/// little-endian `u64`. The allocation header consists of 8 bytes. The first four bytes (as written
/// in memory) are used to store the order of the allocation (or the link to the next slot, if
/// unallocated). Then the least significant bit of the next byte determines whether a given slot is
/// occupied or free, and the last three bytes are unused.
///
/// The `RuntimeAllocator` aligns the pointer to the required alignment before returning it to the
/// user code. As we are assuming the freeing-bump allocator that already aligns by `8` by default,
/// we only need to take care of alignments above `8`. The offset is stored in two bytes before the
/// pointer that we return to the user. Depending on the alignment, we may write into the header,
/// but given the assumptions above this should be no problem.
#[cfg(not(feature = "chunk-allocator"))]
struct RuntimeAllocator;

#[cfg(not(feature = "chunk-allocator"))]
#[global_allocator]
static ALLOCATOR: RuntimeAllocator = RuntimeAllocator;

#[cfg(not(feature = "chunk-allocator"))]
unsafe impl GlobalAlloc for RuntimeAllocator {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		let align = layout.align();
		let size = layout.size();

		// Allocate for the required size, plus a potential alignment.
		//
		// As the host side already aligns the pointer by `8`, we only need to account for any
		// excess.
		let ptr = crate::allocator::malloc((size + align.saturating_sub(8)) as u32);

		// Calculate the required alignment.
		let ptr_offset = ptr.align_offset(align);

		// Should never happen, but just to be sure.
		if ptr_offset > u16::MAX as usize || ptr.is_null() {
			return ptr::null_mut();
		}

		// Align the pointer.
		let ptr = ptr.add(ptr_offset);

		unsafe {
			(ptr.sub(OFFSET_LENGTH) as *mut Offset).write_unaligned(ptr_offset as Offset);
		}

		ptr
	}

	unsafe fn dealloc(&self, ptr: *mut u8, _: Layout) {
		let offset = unsafe { (ptr.sub(OFFSET_LENGTH) as *const Offset).read_unaligned() };

		crate::allocator::free(ptr.sub(offset as usize))
	}
}

/// Global allocator backed by [`sp_chunk_allocator::ChunkAllocator`].
#[cfg(feature = "chunk-allocator")]
mod chunk {
	use super::*;
	use core::cell::UnsafeCell;
	use sp_chunk_allocator::{ChunkAllocator, HostAllocator, CHUNK_SIZE};

	/// Host memory the runtime allocator may hold in chunks and large allocations.
	///
	/// The default heap (`DEFAULT_HEAP_ALLOC_STRATEGY`, 2048 extra pages) is 128 MiB.
	/// Keeping 8 MiB of it out of the budget stops the runtime allocator from turning the host heap
	/// into mostly chunk-sized blocks, which the host allocator cannot split for other sizes (such
	/// as host-function buffers). Past the budget, allocations fall back to the host allocator, so
	/// the whole heap stays usable, also when it is larger than the default.
	///
	/// Chains that set `:heappages` or change the node's default heap pages must revisit this.
	pub const BUDGET: usize = 120 << 20;

	/// Capacity of the owned-region table: every region is charged at least one chunk.
	const MAX_REGIONS: usize = BUDGET / CHUNK_SIZE;

	const _: () = assert!(BUDGET % CHUNK_SIZE == 0, "the budget must be whole chunks");

	/// Chunks and large allocations come from the host allocator interface.
	struct Host;

	impl HostAllocator for Host {
		fn malloc(&self, size: usize) -> *mut u8 {
			// `usize` is 32 bits on wasm32. The host traps if it cannot satisfy the request.
			crate::allocator::malloc(size as u32)
		}

		fn free(&self, ptr: *mut u8) {
			crate::allocator::free(ptr)
		}
	}

	struct RuntimeAllocator(UnsafeCell<ChunkAllocator<Host, MAX_REGIONS>>);

	// SAFETY: the runtime is single-threaded.
	unsafe impl Sync for RuntimeAllocator {}

	impl RuntimeAllocator {
		#[allow(clippy::mut_from_ref)]
		fn get(&self) -> &mut ChunkAllocator<Host, MAX_REGIONS> {
			// SAFETY: the runtime is single-threaded and the allocator is not re-entered: the
			// host allocator never calls back into the runtime.
			unsafe { &mut *self.0.get() }
		}
	}

	#[global_allocator]
	static ALLOCATOR: RuntimeAllocator =
		RuntimeAllocator(UnsafeCell::new(ChunkAllocator::new(Host, BUDGET)));

	unsafe impl GlobalAlloc for RuntimeAllocator {
		unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
			unsafe { self.get().alloc(layout) }
		}

		unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
			// Also handles buffers allocated by host functions: those are returned to the host.
			unsafe { self.get().dealloc(ptr, layout) }
		}

		unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
			unsafe { self.get().realloc(ptr, layout, new_size) }
		}
	}
}
