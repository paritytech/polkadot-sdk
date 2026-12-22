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

//! A runtime-side allocator that sub-allocates fixed-size chunks obtained from the host.
//!
//! # Why
//!
//! The host allocator (`sc_allocator::FreeingBumpHeapAllocator`) rounds every request up to a
//! power-of-two order and keeps a separate free list per order. Freed blocks are never split or
//! coalesced, so memory freed in one order can never serve a request in another order. Over a
//! long runtime call whose allocation sizes shift over time, the memory stranded in each order
//! adds up, and the heap can run out while most of it is free.
//!
//! [`ChunkAllocator`] moves fine-grained allocation into the runtime. It requests
//! [`CHUNK_SIZE`] chunks from the host (all in the same host order, so they never strand memory in
//! other orders) and sub-allocates them with `dlmalloc`, which splits and coalesces free memory.
//!
//! # Ownership of pointers
//!
//! Host functions may allocate memory with the host allocator and hand it to the runtime (for
//! example the `AllocateAndReturn*` marshalling strategies, used by `storage::get`). Those
//! pointers are later freed through the runtime's global allocator. [`ChunkAllocator`] keeps a
//! sorted table of every host region it owns (chunks and large allocations); a pointer outside all
//! of them is host-allocated and is returned to the host with [`HostAllocator::free`]. A host
//! region can never lie inside a chunk, because the host itself hands out the chunks.
//!
//! # Budget
//!
//! The host allocator's bump pointer never moves down, so every chunk acquired turns heap space
//! into a chunk-order block for the rest of the runtime call. Freed chunks sit in the host's
//! chunk-order free list and cannot be split for other sizes (such as host-function buffers). To
//! keep the host heap from becoming mostly chunk-order blocks, the allocator never holds more than
//! a fixed `budget` of host memory (chunks plus large allocations, counted at their host order
//! size). Released chunks are reused by later chunk requests, so the heap space turned into
//! chunks never exceeds the budget.
//!
//! # Fallback
//!
//! When the budget is used up, allocations fall back to the host allocator directly, at their
//! own size. This keeps every allocation that the host allocator alone could serve working (a
//! larger heap than the budget assumes can still be used in full), while memory beyond the
//! budget behaves as it did before this allocator. Allocation only fails when the host
//! allocator itself is out of space.
//!
//! Fallback allocations are not tracked: like host-function buffers, they lie outside every owned
//! region and are freed with [`HostAllocator::free`]. For alignments above the host's 8 bytes,
//! the offset from the host pointer is stored in the two bytes before the returned pointer, as
//! the previous runtime allocator did. For pointers the host allocated, those two bytes are part
//! of the host allocator's block header and read as zero.
//!
//! # Large allocations
//!
//! Requests larger than [`LARGE_ALLOCATION_THRESHOLD`] (or aligned to more than a wasm page)
//! bypass `dlmalloc` and get a dedicated host allocation, tracked in the same table and counted
//! against the same budget.
//!
//! The threshold is just under [`CHUNK_SIZE`], so the host orders a large allocation can land in
//! are few: a request up to [`CHUNK_SIZE`] lands in the chunk order (where a freed block can be
//! reused as a chunk, and the other way round), and only larger requests land in higher orders,
//! where freed blocks are stranded as with the host allocator alone.

#![cfg_attr(not(feature = "std"), no_std)]

use core::{alloc::Layout, cell::UnsafeCell, ptr};
use dlmalloc::{Allocator, Dlmalloc};

/// Size of a chunk requested from the host.
///
/// A power of two, so the host allocator does not round it up, and every chunk lands in the same
/// host order. Large enough that almost every allocation is served from chunks (see
/// [`LARGE_ALLOCATION_THRESHOLD`]).
pub const CHUNK_SIZE: usize = 8 << 20;

/// Allocations larger than this are served by a dedicated host allocation instead of a chunk.
///
/// Two wasm pages below [`CHUNK_SIZE`]: `dlmalloc` asks for `size + alignment + overhead`, rounded
/// up to its 64 KiB granularity, so with alignment at most [`PAGE_SIZE`] a request up to this size
/// always fits a single fresh chunk.
pub const LARGE_ALLOCATION_THRESHOLD: usize = CHUNK_SIZE - 2 * PAGE_SIZE;

/// Alignment the host allocator guarantees for every pointer it returns.
const HOST_ALIGN: usize = 8;

/// The wasm page size, reported to `dlmalloc`.
pub const PAGE_SIZE: usize = 64 << 10;

/// Whether a request is served by a dedicated host allocation instead of `dlmalloc`.
fn is_large(size: usize, align: usize) -> bool {
	size > LARGE_ALLOCATION_THRESHOLD || align > PAGE_SIZE
}

/// The host allocator the chunks are obtained from.
///
/// In a runtime this is `sp_io::allocator::{malloc, free}`. The host returns pointers aligned to
/// 8 bytes.
pub trait HostAllocator {
	/// Allocate `size` bytes from the host. Returns null on failure.
	fn malloc(&self, size: usize) -> *mut u8;

	/// Free a pointer previously returned by the host allocator.
	fn free(&self, ptr: *mut u8);
}

/// Allocation statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
	/// Host memory currently held (chunks and large allocations, at host order size).
	pub reserved: usize,
	/// Peak of [`Stats::reserved`].
	pub reserved_peak: usize,
	/// Number of chunks currently held.
	pub chunks: usize,
	/// Number of large allocations currently live.
	pub large_allocations: usize,
	/// Number of chunks obtained from the host so far.
	pub chunks_acquired: usize,
	/// Number of chunks returned to the host so far.
	pub chunks_released: usize,
	/// Number of allocations served directly by the host allocator because the budget was used
	/// up.
	pub fallback_allocations: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegionKind {
	/// A chunk managed by `dlmalloc`.
	Chunk,
	/// A single large allocation.
	Large,
}

/// A host region owned by the allocator: `[start, end)`.
#[derive(Clone, Copy, Debug)]
struct Region {
	start: usize,
	end: usize,
	/// Host memory charged against the budget.
	charge: usize,
	kind: RegionKind,
}

impl Region {
	const EMPTY: Region = Region { start: 0, end: 0, charge: 0, kind: RegionKind::Chunk };
}

/// A fixed-capacity table of owned host regions, sorted by start address.
///
/// Regions never overlap, because the host allocator never hands out the same memory twice while
/// it is live.
struct RegionTable<const N: usize> {
	regions: [Region; N],
	len: usize,
}

impl<const N: usize> RegionTable<N> {
	const fn new() -> Self {
		Self { regions: [Region::EMPTY; N], len: 0 }
	}

	fn as_slice(&self) -> &[Region] {
		&self.regions[..self.len]
	}

	/// Returns the index of the region containing `addr`.
	fn find(&self, addr: usize) -> Option<usize> {
		let regions = self.as_slice();
		// Index of the first region starting above `addr`.
		let idx = regions.partition_point(|r| r.start <= addr);
		if idx == 0 {
			return None;
		}
		let idx = idx - 1;
		(addr < regions[idx].end).then_some(idx)
	}

	fn is_full(&self) -> bool {
		self.len == N
	}

	/// Inserts `region`, keeping the table sorted. The table must not be full.
	fn insert(&mut self, region: Region) {
		debug_assert!(!self.is_full());
		let pos = self.as_slice().partition_point(|r| r.start < region.start);
		debug_assert!(pos == 0 || self.regions[pos - 1].end <= region.start);
		debug_assert!(pos == self.len || region.end <= self.regions[pos].start);
		self.regions.copy_within(pos..self.len, pos + 1);
		self.regions[pos] = region;
		self.len += 1;
	}

	fn remove(&mut self, idx: usize) -> Region {
		let region = self.regions[idx];
		self.regions.copy_within(idx + 1..self.len, idx);
		self.len -= 1;
		region
	}
}

struct SourceState<const N: usize> {
	table: RegionTable<N>,
	stats: Stats,
}

/// The `dlmalloc` system allocator: hands out host chunks and tracks every owned host region.
///
/// `dlmalloc` only takes `&self`, so the state lives in an `UnsafeCell`. The runtime is
/// single-threaded and the host allocator never calls back into the runtime, so accesses never
/// overlap.
pub struct ChunkSource<H, const N: usize> {
	host: H,
	budget: usize,
	state: UnsafeCell<SourceState<N>>,
}

// SAFETY: `ChunkSource` is only used from a single thread at a time; the `UnsafeCell` holds plain
// integers.
unsafe impl<H: Send, const N: usize> Send for ChunkSource<H, N> {}

impl<H: HostAllocator, const N: usize> ChunkSource<H, N> {
	const fn new(host: H, budget: usize) -> Self {
		Self {
			host,
			budget,
			state: UnsafeCell::new(SourceState {
				table: RegionTable::new(),
				stats: Stats {
					reserved: 0,
					reserved_peak: 0,
					chunks: 0,
					large_allocations: 0,
					chunks_acquired: 0,
					chunks_released: 0,
					fallback_allocations: 0,
				},
			}),
		}
	}

	#[allow(clippy::mut_from_ref)]
	fn state(&self) -> &mut SourceState<N> {
		// SAFETY: see the type documentation; no two references are alive at the same time.
		unsafe { &mut *self.state.get() }
	}

	/// Requests `size` bytes from the host as a new owned region, charging `charge` bytes.
	fn reserve(&self, kind: RegionKind, size: usize, charge: usize) -> *mut u8 {
		let state = self.state();
		if state.table.is_full() || charge > self.budget - state.stats.reserved {
			return ptr::null_mut();
		}
		let ptr = self.host.malloc(size);
		if ptr.is_null() {
			return ptr;
		}
		let start = ptr as usize;
		state.table.insert(Region { start, end: start + size, charge, kind });
		let stats = &mut state.stats;
		stats.reserved += charge;
		stats.reserved_peak = stats.reserved_peak.max(stats.reserved);
		match kind {
			RegionKind::Chunk => {
				stats.chunks += 1;
				stats.chunks_acquired += 1;
			},
			RegionKind::Large => stats.large_allocations += 1,
		}
		ptr
	}

	/// Returns the owned region at `idx` to the host.
	fn release(&self, idx: usize) {
		let state = self.state();
		let region = state.table.remove(idx);
		let stats = &mut state.stats;
		stats.reserved -= region.charge;
		match region.kind {
			RegionKind::Chunk => {
				stats.chunks -= 1;
				stats.chunks_released += 1;
			},
			RegionKind::Large => stats.large_allocations -= 1,
		}
		self.host.free(region.start as *mut u8);
	}

	/// Returns the index and kind of the owned region containing `addr`.
	fn lookup(&self, addr: usize) -> Option<(usize, RegionKind, usize)> {
		let table = &self.state().table;
		table.find(addr).map(|idx| {
			let region = table.regions[idx];
			(idx, region.kind, region.start)
		})
	}
}

// SAFETY: chunks are valid, exclusively owned memory of `CHUNK_SIZE` bytes until `free` returns
// them to the host.
unsafe impl<H: HostAllocator + Send, const N: usize> Allocator for ChunkSource<H, N> {
	fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
		if size > CHUNK_SIZE {
			return (ptr::null_mut(), 0, 0);
		}
		let ptr = self.reserve(RegionKind::Chunk, CHUNK_SIZE, CHUNK_SIZE);
		if ptr.is_null() {
			(ptr, 0, 0)
		} else {
			(ptr, CHUNK_SIZE, 0)
		}
	}

	fn remap(&self, _ptr: *mut u8, _oldsize: usize, _newsize: usize, _can_move: bool) -> *mut u8 {
		ptr::null_mut()
	}

	fn free_part(&self, _ptr: *mut u8, _oldsize: usize, _newsize: usize) -> bool {
		false
	}

	fn free(&self, ptr: *mut u8, size: usize) -> bool {
		match self.lookup(ptr as usize) {
			Some((idx, RegionKind::Chunk, start))
				if start == ptr as usize && size == CHUNK_SIZE =>
			{
				self.release(idx);
				true
			},
			// Not exactly one of our chunks (for example if `dlmalloc` ever merged segments):
			// keep it, `dlmalloc` may reuse it.
			_ => false,
		}
	}

	fn can_release_part(&self, _flags: u32) -> bool {
		// Also gates releasing whole segments; partial releases are refused by `free_part`.
		true
	}

	fn allocates_zeros(&self) -> bool {
		// Chunks may be reused from the host's free list.
		false
	}

	fn page_size(&self) -> usize {
		PAGE_SIZE
	}
}

/// The type used to store the offset between the host pointer and the returned pointer.
type Offset = u16;

/// The length of [`Offset`].
const OFFSET_LENGTH: usize = core::mem::size_of::<Offset>();

/// Host memory charged for a host allocation of `size` bytes: the host's power-of-two order size.
fn host_order_size(size: usize) -> Option<usize> {
	size.max(HOST_ALIGN).checked_next_power_of_two()
}

/// The runtime-side allocator.
///
/// `N` is the capacity of the owned-region table. Every region is charged at least
/// [`CHUNK_SIZE`] (a large allocation exceeds [`LARGE_ALLOCATION_THRESHOLD`] or is aligned to more
/// than [`PAGE_SIZE`], so its host order is at least [`CHUNK_SIZE`]), so `N = budget / CHUNK_SIZE`
/// is always enough. A large allocation that would be charged less (a small request with a huge
/// alignment) is charged [`CHUNK_SIZE`].
pub struct ChunkAllocator<H, const N: usize> {
	dlmalloc: Dlmalloc<ChunkSource<H, N>>,
}

impl<H: HostAllocator + Send, const N: usize> ChunkAllocator<H, N> {
	/// Creates an allocator that holds at most `budget` bytes of host memory.
	pub const fn new(host: H, budget: usize) -> Self {
		Self { dlmalloc: Dlmalloc::new_with_allocator(ChunkSource::new(host, budget)) }
	}

	fn source(&self) -> &ChunkSource<H, N> {
		self.dlmalloc.allocator()
	}

	/// Current allocation statistics.
	pub fn stats(&self) -> Stats {
		self.source().state().stats
	}

	/// Returns empty chunks to the host. Returns `true` if any memory was released.
	///
	/// # Safety
	///
	/// Must not be called concurrently with any other method.
	pub unsafe fn trim(&mut self) -> bool {
		unsafe { self.dlmalloc.trim(0) }
	}

	/// Allocates memory for `layout`. Returns null if the host allocator is out of space.
	///
	/// # Safety
	///
	/// Same contract as [`core::alloc::GlobalAlloc::alloc`]: `layout` must have a non-zero size.
	pub unsafe fn alloc(&mut self, layout: Layout) -> *mut u8 {
		if is_large(layout.size(), layout.align()) {
			return unsafe { self.alloc_large(layout) };
		}
		let ptr = unsafe { self.dlmalloc.malloc(layout.size(), layout.align()) };
		if !ptr.is_null() {
			return ptr;
		}
		// No free space in the chunks and no budget for a new chunk. (Releasing empty chunks
		// would not help: an empty chunk is free space `dlmalloc` would already have used.)
		unsafe { self.alloc_fallback(layout) }
	}

	unsafe fn alloc_large(&mut self, layout: Layout) -> *mut u8 {
		let align = layout.align();
		let Some(size) = layout.size().checked_add(align.saturating_sub(HOST_ALIGN)) else {
			return ptr::null_mut();
		};
		let Some(charge) = host_order_size(size) else { return ptr::null_mut() };
		// Keeps `N = budget / CHUNK_SIZE` sufficient for the region table.
		let charge = charge.max(CHUNK_SIZE);

		let mut ptr = self.source().reserve(RegionKind::Large, size, charge);
		if ptr.is_null() {
			// Over budget: give empty chunks back and try once more.
			if unsafe { self.trim() } {
				ptr = self.source().reserve(RegionKind::Large, size, charge);
			}
			if ptr.is_null() {
				return unsafe { self.alloc_fallback(layout) };
			}
		}
		// SAFETY: `size` includes room to align forward by up to `align - HOST_ALIGN` bytes.
		unsafe { ptr.add(ptr.align_offset(align)) }
	}

	/// Allocates directly from the host allocator, outside the budget. See the crate
	/// documentation.
	unsafe fn alloc_fallback(&mut self, layout: Layout) -> *mut u8 {
		let align = layout.align();
		let Some(size) = layout.size().checked_add(align.saturating_sub(HOST_ALIGN)) else {
			return ptr::null_mut();
		};
		let host_ptr = self.source().host.malloc(size);
		if host_ptr.is_null() {
			return host_ptr;
		}
		let offset = host_ptr.align_offset(align);
		if offset > Offset::MAX as usize {
			self.source().host.free(host_ptr);
			return ptr::null_mut();
		}
		self.source().state().stats.fallback_allocations += 1;
		// SAFETY: `size` includes room to align forward by `offset` bytes. With `offset == 0` the
		// two bytes before the pointer are the unused top bytes of the host's block header, which
		// are zero; otherwise `offset >= HOST_ALIGN` and they are inside the alignment padding.
		unsafe {
			let ptr = host_ptr.add(offset);
			(ptr.sub(OFFSET_LENGTH) as *mut Offset).write_unaligned(offset as Offset);
			ptr
		}
	}

	/// Returns a pointer outside every owned region to the host: a host-function buffer or a
	/// fallback allocation.
	unsafe fn free_to_host(&mut self, ptr: *mut u8) {
		// SAFETY: see `alloc_fallback`; for host-function buffers the offset reads as zero.
		let offset = unsafe { (ptr.sub(OFFSET_LENGTH) as *const Offset).read_unaligned() };
		self.source().host.free(unsafe { ptr.sub(offset as usize) })
	}

	/// Frees `ptr`, which was allocated with `layout` by this allocator or by the host.
	///
	/// # Safety
	///
	/// Same contract as [`core::alloc::GlobalAlloc::dealloc`], except that `ptr` may also be a
	/// pointer returned by the host allocator, in which case it is returned to the host.
	pub unsafe fn dealloc(&mut self, ptr: *mut u8, layout: Layout) {
		match self.source().lookup(ptr as usize) {
			Some((_, RegionKind::Chunk, _)) => unsafe {
				self.dlmalloc.free(ptr, layout.size(), layout.align())
			},
			Some((idx, RegionKind::Large, _)) => self.source().release(idx),
			// Not ours: a host-function buffer or a fallback allocation.
			None => unsafe { self.free_to_host(ptr) },
		}
	}

	/// Reallocates `ptr` to `new_size` bytes.
	///
	/// # Safety
	///
	/// Same contract as [`core::alloc::GlobalAlloc::realloc`], except that `ptr` may also be a
	/// pointer returned by the host allocator.
	pub unsafe fn realloc(&mut self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
		if !is_large(layout.size(), layout.align()) && !is_large(new_size, layout.align()) {
			if let Some((_, RegionKind::Chunk, _)) = self.source().lookup(ptr as usize) {
				let new =
					unsafe { self.dlmalloc.realloc(ptr, layout.size(), layout.align(), new_size) };
				if !new.is_null() {
					return new;
				}
			}
		}

		// SAFETY: the caller guarantees `new_size`, rounded up to `layout.align()`, does not
		// overflow `isize`.
		let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
		let new = unsafe { self.alloc(new_layout) };
		if !new.is_null() {
			unsafe {
				ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
				self.dealloc(ptr, layout);
			}
		}
		new
	}
}
