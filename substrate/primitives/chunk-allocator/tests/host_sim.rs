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

//! Tests `ChunkAllocator` on top of the real host allocator (`FreeingBumpHeapAllocator`) over a
//! simulated wasm linear memory.

use sc_allocator::{AllocationStats, FreeingBumpHeapAllocator, Memory};
use sp_chunk_allocator::{
	ChunkAllocator, HostAllocator, CHUNK_SIZE, LARGE_ALLOCATION_THRESHOLD, PAGE_SIZE,
};
use sp_wasm_interface::Pointer;
use std::{
	alloc::Layout,
	sync::{Arc, Mutex},
};

const PAGE: usize = 64 * 1024;
const HEAP_BASE: u32 = 1024;
const MIB: usize = 1 << 20;

/// Simulated wasm linear memory backed by a fixed buffer, so addresses stay stable when it grows.
struct SimMemory {
	base: *mut u8,
	pages: u32,
	max_pages: u32,
}

// SAFETY: the buffer is owned by `SimHostInner` and only accessed behind its mutex.
unsafe impl Send for SimMemory {}

impl Memory for SimMemory {
	fn with_access_mut<R>(&mut self, run: impl FnOnce(&mut [u8]) -> R) -> R {
		run(unsafe { std::slice::from_raw_parts_mut(self.base, self.pages as usize * PAGE) })
	}

	fn with_access<R>(&self, run: impl FnOnce(&[u8]) -> R) -> R {
		run(unsafe { std::slice::from_raw_parts(self.base, self.pages as usize * PAGE) })
	}

	fn grow(&mut self, additional: u32) -> Result<(), ()> {
		if self.pages + additional > self.max_pages {
			return Err(());
		}
		self.pages += additional;
		Ok(())
	}

	fn pages(&self) -> u32 {
		self.pages
	}

	fn max_pages(&self) -> Option<u32> {
		Some(self.max_pages)
	}
}

struct SimHostInner {
	_buffer: Box<[u8]>,
	memory: SimMemory,
	allocator: FreeingBumpHeapAllocator,
}

/// The host side: `FreeingBumpHeapAllocator` over a `SimMemory`. Clones share the same host.
#[derive(Clone)]
struct SimHost(Arc<Mutex<SimHostInner>>);

impl SimHost {
	fn new(max_pages: u32) -> Self {
		let mut buffer = vec![0u8; max_pages as usize * PAGE].into_boxed_slice();
		let memory = SimMemory { base: buffer.as_mut_ptr(), pages: 1, max_pages };
		Self(Arc::new(Mutex::new(SimHostInner {
			_buffer: buffer,
			memory,
			allocator: FreeingBumpHeapAllocator::new(HEAP_BASE),
		})))
	}

	fn stats(&self) -> AllocationStats {
		self.0.lock().unwrap().allocator.stats()
	}
}

impl HostAllocator for SimHost {
	fn malloc(&self, size: usize) -> *mut u8 {
		let mut inner = self.0.lock().unwrap();
		let inner = &mut *inner;
		match inner.allocator.allocate(&mut inner.memory, size as u32) {
			Ok(ptr) => unsafe { inner.memory.base.add(u32::from(ptr) as usize) },
			Err(_) => std::ptr::null_mut(),
		}
	}

	fn free(&self, ptr: *mut u8) {
		let mut inner = self.0.lock().unwrap();
		let inner = &mut *inner;
		let offset = ptr as usize - inner.memory.base as usize;
		inner
			.allocator
			.deallocate(&mut inner.memory, Pointer::new(offset as u32))
			.expect("host free of a pointer the host did not allocate");
	}
}

/// Host heap in the tests: 256 MiB.
const MAX_PAGES: u32 = 4096;
const BUDGET: usize = 120 * MIB;
const N: usize = BUDGET / CHUNK_SIZE;

type Alloc<const N: usize> = ChunkAllocator<SimHost, N>;

fn new_alloc() -> (SimHost, Box<Alloc<N>>) {
	let host = SimHost::new(MAX_PAGES);
	let alloc = Box::new(ChunkAllocator::new(host.clone(), BUDGET));
	(host, alloc)
}

fn fill(ptr: *mut u8, len: usize, tag: u8) {
	unsafe { std::ptr::write_bytes(ptr, tag, len) }
}

fn check(ptr: *const u8, len: usize, tag: u8) {
	let data = unsafe { std::slice::from_raw_parts(ptr, len) };
	assert!(data.iter().all(|b| *b == tag), "memory corrupted");
}

/// Small deterministic PRNG (xorshift64*).
struct Rng(u64);

impl Rng {
	fn next(&mut self) -> u64 {
		self.0 ^= self.0 >> 12;
		self.0 ^= self.0 << 25;
		self.0 ^= self.0 >> 27;
		self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
	}

	fn below(&mut self, n: u64) -> u64 {
		self.next() % n
	}

	/// Log-distributed size in `1..=16 MiB`, so both the chunk and the large paths are used.
	fn size(&mut self) -> usize {
		let bits = self.below(25);
		1 + self.below(1 << bits) as usize
	}
}

#[test]
fn small_allocations_round_trip() {
	let (host, mut alloc) = new_alloc();
	let mut live = Vec::new();
	for (i, size) in [1usize, 7, 8, 9, 63, 64, 65, 1000, 4096, 100_000, LARGE_ALLOCATION_THRESHOLD]
		.into_iter()
		.enumerate()
	{
		for align in [1usize, 2, 4, 8, 16, 64, 4096] {
			let layout = Layout::from_size_align(size, align).unwrap();
			let ptr = unsafe { alloc.alloc(layout) };
			assert!(!ptr.is_null());
			assert_eq!(ptr as usize % align, 0);
			fill(ptr, size, i as u8);
			live.push((ptr, layout, i as u8));
		}
	}
	for (ptr, layout, tag) in live {
		check(ptr, layout.size(), tag);
		unsafe { alloc.dealloc(ptr, layout) };
	}
	let stats = alloc.stats();
	assert_eq!(stats.large_allocations, 0);
	// Only whole chunks are held from the host.
	assert_eq!(host.stats().bytes_allocated as usize, stats.chunks * (CHUNK_SIZE + 8));
}

/// The largest request `dlmalloc` serves, at the largest alignment it serves, fits one fresh
/// chunk: it neither falls back to the host nor needs a second chunk.
#[test]
fn threshold_request_fits_one_chunk() {
	for align in [1usize, 8, 16, 4096, PAGE_SIZE] {
		let (host, mut alloc) = new_alloc();
		let layout = Layout::from_size_align(LARGE_ALLOCATION_THRESHOLD, align).unwrap();
		let ptr = unsafe { alloc.alloc(layout) };
		assert!(!ptr.is_null());
		assert_eq!(ptr as usize % align, 0);
		fill(ptr, layout.size(), 0x3C);
		let stats = alloc.stats();
		assert_eq!((stats.chunks, stats.large_allocations, stats.fallback_allocations), (1, 0, 0));
		check(ptr, layout.size(), 0x3C);
		unsafe { alloc.dealloc(ptr, layout) };
		assert_only_chunks_left(&host, &alloc);
	}
	// Alignments above a page always take the large path.
	let (_host, mut alloc) = new_alloc();
	let layout = Layout::from_size_align(64, 2 * PAGE_SIZE).unwrap();
	let ptr = unsafe { alloc.alloc(layout) };
	assert_eq!(ptr as usize % layout.align(), 0);
	assert_eq!(alloc.stats().large_allocations, 1);
	assert_eq!(alloc.stats().reserved, CHUNK_SIZE);
	unsafe { alloc.dealloc(ptr, layout) };
	assert_eq!(alloc.stats().large_allocations, 0);
}

#[test]
fn large_allocations_use_dedicated_host_blocks() {
	let (host, mut alloc) = new_alloc();
	for align in [1usize, 8, 16, 4096] {
		let size = LARGE_ALLOCATION_THRESHOLD + 1;
		let layout = Layout::from_size_align(size, align).unwrap();
		let ptr = unsafe { alloc.alloc(layout) };
		assert!(!ptr.is_null());
		assert_eq!(ptr as usize % align, 0);
		fill(ptr, size, 0xAB);
		let stats = alloc.stats();
		assert_eq!(stats.large_allocations, 1);
		assert_eq!(stats.reserved, CHUNK_SIZE);
		check(ptr, size, 0xAB);
		unsafe { alloc.dealloc(ptr, layout) };
		assert_eq!(alloc.stats().large_allocations, 0);
		assert_eq!(alloc.stats().reserved, 0);
		assert_eq!(host.stats().bytes_allocated, 0);
	}
}

#[test]
fn host_allocated_pointers_are_returned_to_the_host() {
	let (host, mut alloc) = new_alloc();
	// Interleave runtime allocations with host-function buffers.
	let small = Layout::from_size_align(100, 8).unwrap();
	let a = unsafe { alloc.alloc(small) };
	let host_buf = host.malloc(300);
	let b = unsafe { alloc.alloc(small) };
	let host_big = host.malloc(3 * MIB);
	assert!(!host_buf.is_null() && !host_big.is_null());

	let before = host.stats().bytes_allocated;
	// Host buffers are rebuilt as `Vec<u8>`s, so they come back with byte layouts.
	unsafe { alloc.dealloc(host_buf, Layout::from_size_align(300, 1).unwrap()) };
	unsafe { alloc.dealloc(host_big, Layout::from_size_align(3 * MIB, 1).unwrap()) };
	let after = host.stats().bytes_allocated;
	assert_eq!(before - after, (512 + 8) + (4 * MIB as u32 + 8));
	// Host buffers are not charged to the runtime allocator.
	assert_eq!(alloc.stats().large_allocations, 0);

	unsafe {
		alloc.dealloc(a, small);
		alloc.dealloc(b, small);
	}
}

fn small_budget_alloc<const N: usize>(max_pages: u32) -> (SimHost, Box<Alloc<N>>) {
	let host = SimHost::new(max_pages);
	let alloc = Box::new(ChunkAllocator::<_, N>::new(host.clone(), N * CHUNK_SIZE));
	(host, alloc)
}

/// Only whole chunks remain on the host once every allocation is freed.
fn assert_only_chunks_left<const N: usize>(host: &SimHost, alloc: &Alloc<N>) {
	let stats = alloc.stats();
	assert_eq!(stats.large_allocations, 0);
	assert_eq!(host.stats().bytes_allocated as usize, stats.chunks * (CHUNK_SIZE + 8));
}

#[test]
fn over_budget_falls_back_to_host() {
	const N: usize = 2;
	let (host, mut alloc) = small_budget_alloc::<N>(MAX_PAGES);
	let layout = Layout::from_size_align(64 * 1024, 8).unwrap();
	// Twice the budget in 64 KiB blocks.
	let mut live: Vec<(*mut u8, Layout)> = Vec::new();
	for i in 0..(2 * N * CHUNK_SIZE / layout.size()) as u32 {
		let ptr = unsafe { alloc.alloc(layout) };
		assert!(!ptr.is_null());
		fill(ptr, layout.size(), i as u8);
		live.push((ptr, layout));
	}
	let stats = alloc.stats();
	assert!(stats.fallback_allocations > 0, "{stats:?}");
	// The chunk footprint never exceeds the budget.
	assert!(stats.reserved_peak <= N * CHUNK_SIZE, "{stats:?}");
	assert!(stats.chunks_acquired - stats.chunks_released <= N);

	// Large allocations over budget fall back too, with any alignment.
	for align in [1usize, 64, 4096] {
		let large = Layout::from_size_align(LARGE_ALLOCATION_THRESHOLD + 1, align).unwrap();
		let ptr = unsafe { alloc.alloc(large) };
		assert!(!ptr.is_null());
		assert_eq!(ptr as usize % align, 0);
		fill(ptr, large.size(), 0xC3);
		live.push((ptr, large));
	}
	assert!(alloc.stats().reserved <= N * CHUNK_SIZE);

	// Growing a fallback allocation past a chunk keeps its contents.
	let (ptr, old) = live.pop().unwrap();
	let new_size = 2 * CHUNK_SIZE;
	let new = unsafe { alloc.realloc(ptr, old, new_size) };
	assert!(!new.is_null());
	check(new, old.size(), 0xC3);
	live.push((new, Layout::from_size_align(new_size, old.align()).unwrap()));

	for (i, (ptr, layout)) in live.into_iter().enumerate() {
		if layout.size() == 64 * 1024 {
			check(ptr, layout.size(), i as u8);
		}
		unsafe { alloc.dealloc(ptr, layout) };
	}
	assert_only_chunks_left(&host, &alloc);
}

#[test]
fn fallback_preserves_alignment_above_host_alignment() {
	const N: usize = 1;
	let (host, mut alloc) = small_budget_alloc::<N>(MAX_PAGES);
	// Use up the budget.
	let filler = Layout::from_size_align(64 * 1024, 8).unwrap();
	let mut fillers = Vec::new();
	while alloc.stats().fallback_allocations == 0 {
		fillers.push(unsafe { alloc.alloc(filler) });
	}
	let before = alloc.stats().fallback_allocations;
	for (i, align) in [1usize, 8, 16, 64, 256, 4096, 32768].into_iter().enumerate() {
		// Larger than any space left in the chunk after the 64 KiB fillers.
		let layout = Layout::from_size_align(100 * 1024, align).unwrap();
		let ptr = unsafe { alloc.alloc(layout) };
		assert!(!ptr.is_null());
		assert_eq!(ptr as usize % align, 0);
		assert_eq!(alloc.stats().fallback_allocations, before + i + 1);
		fill(ptr, layout.size(), 0x77);
		// A host-function buffer freed in between must still go back to the host intact.
		let host_buf = host.malloc(48);
		unsafe { alloc.dealloc(host_buf, Layout::from_size_align(48, 1).unwrap()) };
		check(ptr, layout.size(), 0x77);
		unsafe { alloc.dealloc(ptr, layout) };
	}
	for ptr in fillers {
		unsafe { alloc.dealloc(ptr, filler) };
	}
	assert_only_chunks_left(&host, &alloc);
}

/// With the fallback, allocation keeps working past the budget, up to nearly the whole host heap.
///
/// The test stops short of a failed allocation: the host allocator poisons itself on failure (in
/// a runtime the call traps), after which frees fail too.
#[test]
fn fallback_uses_the_whole_host_heap() {
	const N: usize = 1;
	// A 16 MiB host heap.
	let (host, mut alloc) = small_budget_alloc::<N>(256);
	let layout = Layout::from_size_align(64 * 1024, 8).unwrap();
	// 15 MiB: well past the 8 MiB budget.
	let live: Vec<_> = (0..240)
		.map(|_| {
			let ptr = unsafe { alloc.alloc(layout) };
			assert!(!ptr.is_null());
			ptr
		})
		.collect();
	let stats = alloc.stats();
	assert!(stats.reserved <= N * CHUNK_SIZE && stats.fallback_allocations > 0, "{stats:?}");
	println!(
		"15 MiB live in a 16 MiB heap: host address space {} KiB, {} fallback allocations",
		host.stats().address_space_used / 1024,
		stats.fallback_allocations
	);
	for ptr in live {
		unsafe { alloc.dealloc(ptr, layout) };
	}
	assert_only_chunks_left(&host, &alloc);
}

#[test]
#[ignore = "dlmalloc stores each segment record in the previous top segment as an in-use \
	chunk (`add_segment`), which pins that segment: not every empty chunk can be released"]
fn empty_chunks_are_returned_on_trim() {
	let (host, mut alloc) = new_alloc();
	let layout = Layout::from_size_align(MIB, 8).unwrap();
	let ptrs: Vec<_> = (0..64).map(|_| unsafe { alloc.alloc(layout) }).collect();
	assert!(alloc.stats().chunks >= 8);
	for ptr in ptrs {
		unsafe { alloc.dealloc(ptr, layout) };
	}
	unsafe { alloc.trim() };
	let stats = alloc.stats();
	// dlmalloc never releases its first segment.
	assert!(stats.chunks <= 1, "{stats:?}");
	assert_eq!(host.stats().bytes_allocated as usize, stats.chunks * (CHUNK_SIZE + 8));
}

#[test]
fn realloc_preserves_contents_across_paths() {
	let (_host, mut alloc) = new_alloc();
	let mut layout = Layout::from_size_align(16, 8).unwrap();
	let mut ptr = unsafe { alloc.alloc(layout) };
	fill(ptr, 16, 0x5A);
	// Grow like a `Vec` through the chunk path into the large path, then shrink back.
	let mut sizes: Vec<usize> = (5..=24).map(|s| 1usize << s).collect();
	sizes.extend((4..24).rev().map(|s| 1usize << s));
	for new_size in sizes {
		let keep = layout.size().min(new_size);
		ptr = unsafe { alloc.realloc(ptr, layout, new_size) };
		assert!(!ptr.is_null());
		check(ptr, keep.min(16), 0x5A);
		layout = Layout::from_size_align(new_size, 8).unwrap();
		fill(ptr, new_size, 0x5A);
	}
	unsafe { alloc.dealloc(ptr, layout) };
	assert_eq!(alloc.stats().large_allocations, 0);
}

#[test]
fn realloc_of_host_pointer_moves_to_runtime_memory() {
	let (host, mut alloc) = new_alloc();
	let host_buf = host.malloc(40);
	fill(host_buf, 40, 0x11);
	let layout = Layout::from_size_align(40, 1).unwrap();
	let ptr = unsafe { alloc.realloc(host_buf, layout, 4000) };
	check(ptr, 40, 0x11);
	unsafe { alloc.dealloc(ptr, Layout::from_size_align(4000, 1).unwrap()) };
	// The host buffer was freed: only whole chunks remain on the host.
	assert_eq!(host.stats().bytes_allocated as usize, alloc.stats().chunks * (CHUNK_SIZE + 8));
}

/// Each step allocates and frees blocks in a different power-of-two order. With the host
/// allocator alone, freed memory is stranded per order and the heap grows with the number of
/// orders. With the chunk allocator, memory freed by one step is reused by the next.
#[test]
fn cross_order_pattern_does_not_accumulate() {
	const PER_EXTRINSIC: usize = 8 * MIB;
	let orders = 4..=22; // 16 B ..= 4 MiB

	// Baseline: the host allocator directly.
	let baseline = SimHost::new(MAX_PAGES);
	for order in orders.clone() {
		let size = 1usize << order;
		let ptrs: Vec<_> = (0..PER_EXTRINSIC / size).map(|_| baseline.malloc(size)).collect();
		assert!(ptrs.iter().all(|p| !p.is_null()));
		for ptr in ptrs {
			baseline.free(ptr);
		}
	}
	let baseline_used = baseline.stats().address_space_used as usize;

	let (host, mut alloc) = new_alloc();
	for order in orders.clone() {
		let size = 1usize << order;
		let layout = Layout::from_size_align(size, 8).unwrap();
		let ptrs: Vec<_> =
			(0..PER_EXTRINSIC / size).map(|_| unsafe { alloc.alloc(layout) }).collect();
		assert!(ptrs.iter().all(|p| !p.is_null()));
		for ptr in ptrs {
			unsafe { alloc.dealloc(ptr, layout) };
		}
	}
	let chunked_used = host.stats().address_space_used as usize;
	let peak = alloc.stats().reserved_peak;

	println!(
		"baseline {} MiB, chunked {} MiB (peak reserved {} MiB)",
		baseline_used / MIB,
		chunked_used / MIB,
		peak / MIB
	);
	let n_orders = orders.count();
	// The host allocator strands roughly one extrinsic's worth of memory per order.
	assert!(baseline_used >= n_orders * PER_EXTRINSIC);
	// The chunk allocator needs about one extrinsic's worth (plus per-allocation overhead).
	assert!(peak <= 2 * PER_EXTRINSIC + 2 * CHUNK_SIZE, "peak {peak}");
	assert!(chunked_used <= peak + 2 * CHUNK_SIZE);
}

/// Random allocate/free/realloc trace with content checks, mixing host-function buffers.
#[test]
fn random_trace() {
	// A larger host heap: host-function buffers and large allocations still strand memory in
	// the host's per-order free lists.
	let host = SimHost::new(4 * MAX_PAGES);
	let mut alloc = Box::new(ChunkAllocator::<_, N>::new(host.clone(), BUDGET));
	let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
	// (ptr, layout, tag)
	let mut live: Vec<(*mut u8, Layout, u8)> = Vec::new();
	let mut live_bytes = 0usize;

	for step in 0..200_000u32 {
		let tag = step as u8;
		match rng.below(10) {
			0..=4 => {
				// Log-distributed sizes up to 2 MiB.
				let size = rng.size();
				if live_bytes + size > 32 * MIB {
					continue;
				}
				let align = 1usize << rng.below(7);
				let layout = Layout::from_size_align(size, align).unwrap();
				let ptr = if rng.below(8) == 0 && align <= 8 {
					// A host-function return buffer.
					host.malloc(size)
				} else {
					unsafe { alloc.alloc(layout) }
				};
				assert!(!ptr.is_null(), "allocation failed at step {step}");
				assert_eq!(ptr as usize % align, 0);
				fill(ptr, size.min(256), tag);
				live.push((ptr, layout, tag));
				live_bytes += size;
			},
			5..=8 if !live.is_empty() => {
				let i = rng.below(live.len() as u64) as usize;
				let (ptr, layout, tag) = live.swap_remove(i);
				check(ptr, layout.size().min(256), tag);
				unsafe { alloc.dealloc(ptr, layout) };
				live_bytes -= layout.size();
			},
			9 if !live.is_empty() => {
				let i = rng.below(live.len() as u64) as usize;
				let (ptr, layout, tag) = live[i];
				let new_size = rng.size();
				if live_bytes - layout.size() + new_size > 32 * MIB {
					continue;
				}
				check(ptr, layout.size().min(256), tag);
				let new = unsafe { alloc.realloc(ptr, layout, new_size) };
				assert!(!new.is_null());
				check(new, layout.size().min(new_size).min(256), tag);
				fill(new, new_size.min(256), tag);
				live[i] = (new, Layout::from_size_align(new_size, layout.align()).unwrap(), tag);
				live_bytes = live_bytes - layout.size() + new_size;
			},
			_ => {},
		}
	}
	for (ptr, layout, tag) in live {
		check(ptr, layout.size().min(256), tag);
		unsafe { alloc.dealloc(ptr, layout) };
	}
	let stats = alloc.stats();
	assert_eq!(stats.large_allocations, 0);
	assert!(stats.reserved_peak <= BUDGET);
	println!(
		"peak reserved {} MiB, host address space {} MiB",
		stats.reserved_peak / MIB,
		host.stats().address_space_used as usize / MIB
	);
	assert_eq!(host.stats().bytes_allocated as usize, stats.chunks * (CHUNK_SIZE + 8));
}
