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

//! Compares the runtime allocators on allocation-heavy workloads: the default `sp-io` allocator
//! (every allocation is a host call into `FreeingBumpHeapAllocator`) against the runtime-side
//! chunk allocator (`sp-io/chunk-allocator`).
//!
//! Both runtimes are the same test runtime (`sc-runtime-test`) built with and without the
//! `chunk-allocator` feature, run on wasmtime with the node's default instantiation strategy and
//! heap. Every benchmark call runs on a fresh instance, as every runtime call does in the node.
//!
//! Run with `cargo bench -p sp-chunk-allocator --bench runtime`.

use codec::{Decode, Encode};
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use sc_executor_common::{
	runtime_blob::RuntimeBlob,
	wasm_runtime::{WasmModule, DEFAULT_HEAP_ALLOC_STRATEGY},
};
use sc_executor_wasmtime::InstantiationStrategy;
use sc_runtime_test::{wasm_binary_chunk_allocator_unwrap, wasm_binary_unwrap};
use sp_io::TestExternalities;

fn module(code: &[u8]) -> Box<dyn WasmModule> {
	let blob = RuntimeBlob::uncompress_if_needed(code).unwrap();
	let config = sc_executor_wasmtime::Config {
		allow_missing_func_imports: true,
		cache_path: None,
		semantics: sc_executor_wasmtime::Semantics {
			heap_alloc_strategy: DEFAULT_HEAP_ALLOC_STRATEGY,
			instantiation_strategy: InstantiationStrategy::PoolingCopyOnWrite,
			deterministic_stack_limit: None,
			canonicalize_nans: false,
			parallel_compilation: true,
			wasm_multi_value: false,
			wasm_bulk_memory: false,
			wasm_reference_types: false,
			wasm_simd: false,
			epoch_interruption: false,
		},
	};
	Box::new(
		sc_executor_wasmtime::create_runtime::<sp_io::SubstrateHostFunctions>(blob, config)
			.unwrap(),
	)
}

/// (export, sizes): every export takes the workload size `n` and returns a `u64` checksum.
const WORKLOADS: &[(&str, &[u32])] = &[
	("bench_alloc_small_live", &[1, 10, 1_000, 10_000, 100_000]),
	("bench_alloc_small_churn", &[1_000, 10_000, 100_000]),
	("bench_vec_growth", &[1_000, 10_000, 100_000]),
	("bench_btree_map", &[1_000, 10_000, 100_000]),
	("bench_decode_nested", &[1_000, 10_000, 100_000]),
	("bench_decode_large_vec", &[100, 1_000, 10_000, 30_000]),
	("bench_storage_get", &[1, 10, 100, 1_000, 10_000]),
];

fn bench_allocators(c: &mut Criterion) {
	let allocators = [
		("host", module(wasm_binary_unwrap())),
		("chunk", module(wasm_binary_chunk_allocator_unwrap())),
	];

	for (export, sizes) in WORKLOADS {
		let mut group = c.benchmark_group(*export);
		for &n in *sizes {
			group.throughput(Throughput::Elements(n as u64));

			// Both allocators must compute the same result.
			let mut results = allocators.iter().map(|(_, module)| {
				let mut ext = TestExternalities::default();
				let mut ext = ext.ext();
				let mut instance = module.new_instance(DEFAULT_HEAP_ALLOC_STRATEGY).unwrap();
				let out = sp_externalities::set_and_run_with_externalities(&mut ext, || {
					instance.call_export(export, &n.encode()).unwrap()
				});
				u64::decode(&mut &out[..]).unwrap()
			});
			let expected = results.next().unwrap();
			assert!(results.all(|r| r == expected), "{export}({n}): allocators disagree");

			for (name, module) in &allocators {
				group.bench_with_input(BenchmarkId::new(*name, n), &n, |b, &n| {
					let input = n.encode();
					let mut ext = TestExternalities::default();
					let mut ext = ext.ext();
					b.iter(|| {
						let mut instance =
							module.new_instance(DEFAULT_HEAP_ALLOC_STRATEGY).unwrap();
						sp_externalities::set_and_run_with_externalities(&mut ext, || {
							instance.call_export(export, &input).unwrap()
						})
					})
				});
			}
		}
		group.finish();
	}
}

criterion_group!(benches, bench_allocators);
criterion_main!(benches);
