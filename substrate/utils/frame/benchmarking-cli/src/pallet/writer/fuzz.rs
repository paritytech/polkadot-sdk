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

//! Property based check of the calculated proof size against compact proofs of a synthetic trie.
//!
//! The invariant is `actual proof size <= calculated proof size`, where the calculated proof size
//! is the formula that `map_results` fits on benchmark samples, and the actual proof size is the
//! compact proof of the same storage accesses on a different state and at held-out components.
//!
//! - A synthetic runtime declares a few storage items with FRAME-like keys and `StorageInfo`.
//! - A benchmark is a list of storage reads as a function of the components `n` and `m`. Its setup
//!   writes the read keys with worst case values before the proof is recorded.
//! - Training measures the benchmark on a sparse state, like a development chain, over the same
//!   component grid as `--steps` does, and fits the formula with `map_results`.
//! - Testing measures the benchmark on random states, populated up to `max_values` of each item and
//!   to `16^additional_trie_layers` top-level items, at random components.
//!
//! The proof size is measured as `sc_client_db::BenchmarkingState::proof_size` does: the compact
//! encoded size of all recorded trie nodes, minus the size after reading the whitelisted keys.

use super::*;
use codec::Encode;
use frame_benchmarking::BenchmarkParameter;
use rand::{Rng, SeedableRng};
use rand_pcg::Pcg64;
use sp_core::{Blake2Hasher, H256};
use sp_crypto_hashing::{blake2_128, twox_128};
use sp_trie::{
	recorder::Recorder, LayoutV1, MemoryDB, Trie, TrieDBBuilder, TrieDBMutBuilder, TrieMut,
};
use std::collections::BTreeMap;

type Layout = LayoutV1<Blake2Hasher>;

/// The pallet of the synthetic storage items and benchmarks.
const PALLET: &str = "Fuzz";
/// The range of the component `n` is `0..=N_MAX`.
const N_MAX: u32 = 20;
/// The range of the component `m` is `0..=M_MAX`.
const M_MAX: u32 = 10;
/// The number of steps per component of the training samples.
const STEPS: u32 = 5;
/// The default of `--map-size`.
const MAP_SIZE: u32 = 1_000_000;
/// The number of top-level storage items outside of [`PALLET`]: `System::{Number, ParentHash}`.
const SYSTEM_ITEMS: u32 = 2;
/// Background map keys use indices from here on, so they never collide with benchmark keys.
const BACKGROUND_INDEX: u64 = 1_000_000;

/// A storage item of [`PALLET`].
struct Item {
	name: &'static str,
	/// The length of the encoded map key, `None` for a `StorageValue`.
	key_len: Option<u32>,
	/// The maximum encoded length of the value, `None` if unbounded.
	value_max: Option<u32>,
	max_values: Option<u32>,
	/// The number of background entries at a fill of 100%.
	background: u32,
}

impl Item {
	fn max_size(&self) -> Option<u32> {
		// `Blake2_128Concat` prepends 16 bytes of hash to the encoded key.
		self.value_max.map(|v| self.key_len.map_or(0, |k| 16 + k) + v)
	}
}

const COUNTER: usize = 0;
const CONFIG: usize = 1;
const SMALL: usize = 2;
const MEDIUM: usize = 3;
const LARGE: usize = 4;
const BLOBS: usize = 5;
const UNLIMITED: usize = 6;

const ITEMS: [Item; 7] = [
	Item { name: "Counter", key_len: None, value_max: Some(4), max_values: Some(1), background: 1 },
	// Above 32 bytes, so the value is a separate trie node in `LayoutV1`.
	Item {
		name: "Config",
		key_len: None,
		value_max: Some(101),
		max_values: Some(1),
		background: 1,
	},
	Item {
		name: "Small",
		key_len: Some(4),
		value_max: Some(16),
		max_values: Some(16),
		background: 16,
	},
	Item {
		name: "Medium",
		key_len: Some(8),
		value_max: Some(41),
		max_values: Some(256),
		background: 256,
	},
	Item {
		name: "Large",
		key_len: Some(4),
		value_max: Some(64),
		max_values: Some(4096),
		background: 4096,
	},
	// Unbounded values, which falls back to `Measured`.
	Item { name: "Blobs", key_len: Some(4), value_max: None, max_values: None, background: 512 },
	// Bounded values, but no `max_values`, so `--map-size` applies.
	Item {
		name: "Unlimited",
		key_len: Some(4),
		value_max: Some(8),
		max_values: None,
		background: 4096,
	},
];

fn prefix_of(pallet: &str, item: &str) -> Vec<u8> {
	[twox_128(pallet.as_bytes()), twox_128(item.as_bytes())].concat()
}

/// The storage key of `index` in `item`. The index is ignored for a `StorageValue`.
fn item_key(item: usize, index: u64) -> Vec<u8> {
	let mut key = prefix_of(PALLET, ITEMS[item].name);
	let encoded = match ITEMS[item].key_len {
		None => return key,
		Some(4) => (index as u32).encode(),
		Some(_) => index.encode(),
	};
	key.extend(blake2_128(&encoded));
	key.extend(encoded);
	key
}

fn whitelisted_key() -> Vec<u8> {
	prefix_of("System", "Number")
}

fn storage_info() -> Vec<StorageInfo> {
	let system = |name: &str, size| StorageInfo {
		pallet_name: b"System".to_vec(),
		storage_name: name.as_bytes().to_vec(),
		prefix: prefix_of("System", name),
		max_values: Some(1),
		max_size: Some(size),
	};
	let mut info = vec![system("Number", 4), system("ParentHash", 32)];
	info.extend(ITEMS.iter().map(|item| StorageInfo {
		pallet_name: PALLET.as_bytes().to_vec(),
		storage_name: item.name.as_bytes().to_vec(),
		prefix: prefix_of(PALLET, item.name),
		max_values: item.max_values,
		max_size: item.max_size(),
	}));
	info
}

/// A read of `index` in `item`, which the benchmark setup writes with a value of `len` bytes, or
/// does not write at all for `None`.
#[derive(Clone, Copy, Debug)]
struct Read {
	item: usize,
	index: u64,
	len: Option<u32>,
}

/// A read of a key that the setup writes with the worst case value.
fn worst(item: usize, index: u64) -> Read {
	let len = ITEMS[item].value_max.expect("only used for bounded items; qed");
	Read { item, index, len: Some(len) }
}

struct Bench {
	name: &'static str,
	reads: fn(u32, u32) -> Vec<Read>,
	/// Whether the reads are not linear in the components, which no fitted formula can bound.
	nonlinear: bool,
}

const BENCHES: [Bench; 7] = [
	// Only reads from fully used maps, so there is no slack from other storage items.
	Bench {
		name: "tight",
		reads: |n, m| {
			let mut reads: Vec<_> = (0..n).map(|i| worst(LARGE, i.into())).collect();
			reads.extend((0..m).map(|j| worst(SMALL, j.into())));
			reads
		},
		nonlinear: false,
	},
	// Linear in both components, from maps with different `max_values`.
	Bench {
		name: "linear",
		reads: |n, m| {
			let mut reads = vec![worst(COUNTER, 0)];
			reads.extend((0..n).map(|i| worst(LARGE, i.into())));
			reads.extend((0..m).map(|j| worst(SMALL, j.into())));
			reads
		},
		nonlinear: false,
	},
	// A read above a threshold, a read of a key depending on `n`, and reads only at `n = N_MAX`.
	Bench {
		name: "conditional",
		reads: |n, m| {
			let mut reads = vec![worst(COUNTER, 0)];
			if n > N_MAX / 2 {
				reads.push(worst(CONFIG, 0));
			}
			reads.push(worst(MEDIUM, n.into()));
			if n == N_MAX {
				reads.extend((0..m).map(|j| worst(LARGE, j.into())));
			}
			reads
		},
		nonlinear: false,
	},
	// An unbounded value whose size depends on `n`, and repeated reads of the same keys.
	Bench {
		name: "blob",
		reads: |n, m| {
			let mut reads = vec![Read { item: BLOBS, index: 0, len: Some(10 + 50 * n) }];
			reads.extend((1..=m).map(|j| Read { item: BLOBS, index: j.into(), len: Some(32) }));
			reads.extend((0..3).map(|_| worst(COUNTER, 0)));
			reads.extend((0..n).map(|_| worst(LARGE, 0)));
			reads
		},
		nonlinear: false,
	},
	// `n * m` reads, which no linear formula describes exactly.
	Bench {
		name: "interaction",
		reads: |n, m| {
			(0..n)
				.flat_map(|i| (0..m).map(move |j| worst(MEDIUM, (i * M_MAX + j).into())))
				.collect()
		},
		nonlinear: false,
	},
	// Reads of keys that are not in the state.
	Bench {
		name: "absent",
		reads: |n, m| {
			let mut reads: Vec<_> =
				(0..n).map(|i| Read { item: UNLIMITED, index: i.into(), len: None }).collect();
			reads.extend((0..m).map(|j| worst(SMALL, j.into())));
			reads
		},
		nonlinear: false,
	},
	// `n^2 / 2` reads: a convex function of `n`, which a linear fit underestimates somewhere.
	Bench {
		name: "quadratic",
		reads: |n, m| {
			let mut reads: Vec<_> = (0..n * n / 2).map(|i| worst(LARGE, i.into())).collect();
			reads.extend((0..m).map(|j| worst(SMALL, j.into())));
			reads
		},
		nonlinear: true,
	},
];

/// The background of a state, besides the keys written by the benchmark setup.
#[derive(Clone, Debug, PartialEq)]
struct StateCfg {
	/// The seed of the background keys and all values.
	seed: u64,
	/// Per item in [`ITEMS`], the fill in per mille of `Item::background`, capped at the
	/// `max_values` including the keys written by the benchmark setup.
	fill: [u32; ITEMS.len()],
	/// The number of additional top-level storage items, in pallets of four items.
	fillers: u32,
	/// Whether values have random sizes up to their worst case, instead of the worst case.
	random_sizes: bool,
}

impl StateCfg {
	/// The state of the training samples: only the keys written by the benchmark setup, with
	/// worst case values.
	fn training() -> Self {
		Self { seed: 0, fill: [0; ITEMS.len()], fillers: 0, random_sizes: false }
	}

	/// The maximum number of additional top-level items with `additional_trie_layers`.
	fn max_fillers(layers: u8) -> u32 {
		16u32.pow(layers.into()) - SYSTEM_ITEMS - ITEMS.len() as u32
	}

	fn random(rng: &mut Pcg64, layers: u8) -> Self {
		let mut fill = [0; ITEMS.len()];
		for f in fill.iter_mut() {
			*f = match rng.gen_range(0..4) {
				0 => 0,
				1 => 1000,
				_ => rng.gen_range(0..=1000),
			};
		}
		let fillers = match rng.gen_range(0..3) {
			0 => Self::max_fillers(layers),
			_ => rng.gen_range(0..=Self::max_fillers(layers)),
		};
		Self { seed: rng.gen(), fill, fillers, random_sizes: rng.gen_bool(0.75) }
	}

	/// A measure of the size of this state, for minimizing failures.
	fn size(&self) -> u32 {
		self.fill.iter().sum::<u32>() + self.fillers + u32::from(self.random_sizes)
	}
}

fn random_value(rng: &mut Pcg64, len: u32) -> Vec<u8> {
	(0..len).map(|_| rng.gen()).collect()
}

/// Builds the state of `cfg` with the keys written by the setup of `reads`.
fn build_state(cfg: &StateCfg, reads: &[Read]) -> (MemoryDB<Blake2Hasher>, H256) {
	let mut rng = Pcg64::seed_from_u64(cfg.seed);
	let mut entries = BTreeMap::<Vec<u8>, Vec<u8>>::new();
	entries.insert(whitelisted_key(), random_value(&mut rng, 4));
	entries.insert(prefix_of("System", "ParentHash"), random_value(&mut rng, 32));

	let size =
		|rng: &mut Pcg64, max: u32| if cfg.random_sizes { rng.gen_range(1..=max) } else { max };
	for read in reads {
		if let Some(len) = read.len {
			let key = item_key(read.item, read.index);
			if !entries.contains_key(&key) {
				let len = size(&mut rng, len);
				entries.insert(key, random_value(&mut rng, len));
			}
		}
	}

	for (i, item) in ITEMS.iter().enumerate() {
		let target = u64::from(item.background) * u64::from(cfg.fill[i]) / 1000;
		// Values of unbounded items are below this size in the background.
		let value_max = item.value_max.unwrap_or(256);
		match item.key_len {
			None => {
				let key = item_key(i, 0);
				if target > 0 && !entries.contains_key(&key) {
					let len = size(&mut rng, value_max);
					entries.insert(key, random_value(&mut rng, len));
				}
			},
			Some(_) => {
				let prefix = prefix_of(PALLET, item.name);
				let present = entries.keys().filter(|k| k.starts_with(&prefix)).count() as u64;
				let limit = item.max_values.map_or(u64::MAX, u64::from);
				let mut missing = target.min(limit.saturating_sub(present));
				while missing > 0 {
					let index = rng.gen_range(BACKGROUND_INDEX..u64::from(u32::MAX));
					let key = item_key(i, index);
					if !entries.contains_key(&key) {
						let len = size(&mut rng, value_max);
						entries.insert(key, random_value(&mut rng, len));
						missing -= 1;
					}
				}
			},
		}
	}

	for filler in 0..cfg.fillers {
		let key = prefix_of(&format!("Filler{}", filler / 4), &format!("Item{}", filler % 4));
		let len = rng.gen_range(1..=64);
		entries.insert(key, random_value(&mut rng, len));
	}

	let mut db = MemoryDB::<Blake2Hasher>::default();
	let mut root = H256::default();
	{
		let mut trie = TrieDBMutBuilder::<Layout>::new(&mut db, &mut root).build();
		for (key, value) in &entries {
			trie.insert(key, value).expect("in-memory trie insertion succeeds; qed");
		}
	}
	(db, root)
}

/// The compact encoded size of the nodes recorded so far, as in `BenchmarkingState::proof_size`.
fn compact_size(recorder: &Recorder<Blake2Hasher>, root: H256) -> u32 {
	let proof = recorder.to_storage_proof();
	if proof.is_empty() {
		return 0;
	}
	proof
		.encoded_compact_size::<Blake2Hasher>(root)
		.expect("all recorded nodes are from the trie of `root`; qed") as u32
}

/// The proof size of `reads`, without the nodes needed for the whitelisted key if `whitelist`.
fn measure(db: &MemoryDB<Blake2Hasher>, root: H256, whitelist: bool, reads: &[Read]) -> u32 {
	let recorder = Recorder::<Blake2Hasher>::default();
	let read = |keys: &mut dyn Iterator<Item = Vec<u8>>| {
		let mut trie_recorder = recorder.as_trie_recorder(root);
		let trie = TrieDBBuilder::<Layout>::new(db, &root)
			.with_recorder(&mut trie_recorder)
			.build();
		for key in keys {
			trie.get(&key).expect("all nodes are in the database; qed");
		}
	};
	if whitelist {
		read(&mut std::iter::once(whitelisted_key()));
	}
	let start = compact_size(&recorder, root);
	read(&mut reads.iter().map(|r| item_key(r.item, r.index)));
	compact_size(&recorder, root).saturating_sub(start)
}

/// A benchmark sample of `reads` at `(n, m)` with `proof_size`. Repeated reads of a key count
/// once, as in `BenchmarkingState::get_read_and_written_keys`.
fn sample(n: u32, m: u32, reads: &[Read], proof_size: u32) -> BenchmarkResult {
	let mut keys = Vec::<(Vec<u8>, u32, u32, bool)>::new();
	let mut seen = HashSet::new();
	for read in reads {
		let key = item_key(read.item, read.index);
		if !seen.insert(key.clone()) {
			continue;
		}
		let prefix = key[..32].to_vec();
		match keys.iter_mut().find(|(p, ..)| *p == prefix) {
			Some((_, reads, ..)) => *reads += 1,
			None => keys.push((prefix, 1, 0, false)),
		}
	}
	BenchmarkResult {
		components: vec![(BenchmarkParameter::n, n), (BenchmarkParameter::m, m)],
		extrinsic_time: 1_000 + 10 * u128::from(n + m),
		reads: keys.iter().map(|(_, r, ..)| *r).sum(),
		writes: keys.len() as u32,
		proof_size,
		keys,
		..Default::default()
	}
}

/// The components of the training samples, as `PalletCmd` sweeps them: each component over
/// `STEPS` values with the other one at its maximum.
fn training_points() -> Vec<(u32, u32)> {
	let steps = |max: u32| (0..STEPS).map(move |s| max * s / (STEPS - 1));
	steps(N_MAX)
		.map(|n| (n, M_MAX))
		.chain(steps(M_MAX).map(|m| (N_MAX, m)))
		.collect()
}

/// The proof size of `bench` at `(n, m)` on the training state.
fn training_sample(bench: &Bench, n: u32, m: u32, whitelist: bool) -> BenchmarkResult {
	let reads = (bench.reads)(n, m);
	let (db, root) = build_state(&StateCfg::training(), &reads);
	sample(n, m, &reads, measure(&db, root, whitelist, &reads))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum PovCfg {
	/// `MaxEncodedLen` by default, which falls back to `Measured` for `Blobs`.
	Mel,
	/// `Measured` by default.
	Measured,
	/// `MaxEncodedLen` by default, `Measured` for `Large` and `Small`.
	Mixed,
}

const POV_CFGS: [PovCfg; 3] = [PovCfg::Mel, PovCfg::Measured, PovCfg::Mixed];
const ANALYSES: [AnalysisChoice; 3] =
	[AnalysisChoice::MinSquares, AnalysisChoice::MedianSlopes, AnalysisChoice::Max];

impl PovCfg {
	fn modes(self) -> (HashMap<(String, String), PovEstimationMode>, PovEstimationMode) {
		let mut overrides = HashMap::new();
		let default = match self {
			PovCfg::Mel => PovEstimationMode::MaxEncodedLen,
			PovCfg::Measured => PovEstimationMode::Measured,
			PovCfg::Mixed => {
				for item in [LARGE, SMALL] {
					overrides.insert(
						(PALLET.to_string(), ITEMS[item].name.to_string()),
						PovEstimationMode::Measured,
					);
				}
				PovEstimationMode::MaxEncodedLen
			},
		};
		(overrides, default)
	}
}

/// A calculated proof size `base + sum(slope * component)`.
#[derive(Debug)]
struct Formula {
	base: u128,
	slopes: Vec<(String, u128)>,
}

impl Formula {
	fn eval(&self, n: u32, m: u32) -> u128 {
		self.slopes.iter().fold(self.base, |acc, (name, slope)| {
			let value = match name.as_str() {
				"n" => n,
				"m" => m,
				_ => panic!("unexpected component {name}"),
			};
			acc + slope * u128::from(value)
		})
	}
}

impl std::fmt::Display for Formula {
	fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
		write!(f, "{}", self.base)?;
		for (name, slope) in &self.slopes {
			write!(f, " + {slope}*{name}")?;
		}
		Ok(())
	}
}

/// Fits the calculated proof size on `results` with `map_results`.
fn fit(
	bench: &Bench,
	results: &[BenchmarkResult],
	pov: PovCfg,
	analysis: &AnalysisChoice,
	layers: u8,
) -> Formula {
	let (overrides, default) = pov.modes();
	let mut pov_modes = PovModesMap::new();
	pov_modes.insert((PALLET.to_string(), bench.name.to_string()), overrides);
	let batch = BenchmarkBatchSplitResults {
		pallet: PALLET.as_bytes().to_vec(),
		instance: b"instance".to_vec(),
		benchmark: bench.name.as_bytes().to_vec(),
		time_results: results.to_vec(),
		db_results: results.to_vec(),
	};
	let mapped = map_results(
		&[batch],
		&storage_info(),
		&Default::default(),
		pov_modes,
		default,
		analysis,
		analysis,
		MAP_SIZE,
		layers,
	)
	.expect("the samples are valid; qed");
	let data = &mapped[&(PALLET.to_string(), "instance".to_string())][0];
	Formula {
		base: data.base_calculated_proof_size,
		slopes: data
			.component_calculated_proof_size
			.iter()
			.map(|c| (c.name.clone(), c.slope))
			.collect(),
	}
}

/// The calculated proof size of the single `sample`, without any regression: the sum of the
/// `MaxEncodedLen` estimates plus the maximum of the recorded proof estimates.
fn pointwise(sample: BenchmarkResult, pov: PovCfg, layers: u8) -> u128 {
	let (overrides, default) = pov.modes();
	let mut samples = ProofSizeSamples::default();
	process_storage_results(
		&mut samples,
		&[sample],
		&storage_info(),
		&overrides,
		default,
		MAP_SIZE,
		layers,
	);
	let size = |results: &Vec<BenchmarkResult>| u128::from(results[0].proof_size);
	let recorded = samples.recorded.values().chain(samples.recorded_own.values()).map(size).max();
	samples.independent.values().map(size).sum::<u128>() + recorded.unwrap_or(0)
}

/// A held-out test case of a benchmark.
#[derive(Clone, Debug)]
struct Case {
	n: u32,
	m: u32,
	state: StateCfg,
}

impl Case {
	fn random(rng: &mut Pcg64, layers: u8) -> Self {
		let mut component = |max: u32| match rng.gen_range(0..4) {
			0 => 0,
			1 => max,
			_ => rng.gen_range(0..=max),
		};
		let (n, m) = (component(N_MAX), component(M_MAX));
		Self { n, m, state: StateCfg::random(rng, layers) }
	}

	fn actual(&self, bench: &Bench, whitelist: bool) -> u32 {
		let reads = (bench.reads)(self.n, self.m);
		let (db, root) = build_state(&self.state, &reads);
		measure(&db, root, whitelist, &reads)
	}

	/// Smaller cases that the minimization tries.
	fn shrink_candidates(&self) -> Vec<Case> {
		let mut candidates = Vec::new();
		let mut push = |f: &dyn Fn(&mut Case)| {
			let mut case = self.clone();
			f(&mut case);
			if case.n != self.n || case.m != self.m || case.state != self.state {
				candidates.push(case);
			}
		};
		push(&|c| c.n = 0);
		push(&|c| c.n /= 2);
		push(&|c| c.n = c.n.saturating_sub(1));
		push(&|c| c.m = 0);
		push(&|c| c.m /= 2);
		push(&|c| c.m = c.m.saturating_sub(1));
		push(&|c| c.state.fillers = 0);
		push(&|c| c.state.fillers /= 2);
		push(&|c| c.state.random_sizes = false);
		for i in 0..ITEMS.len() {
			push(&|c| c.state.fill[i] = 0);
			push(&|c| c.state.fill[i] /= 2);
		}
		candidates
	}
}

/// Where a violation comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Cause {
	/// The calculated proof size of the training state at the held-out components, without any
	/// regression, already is below the actual proof size: the trie assumptions or the
	/// accounting do not cover the difference between the states.
	Trie,
	/// The fit is below the calculated proof size of the held-out components.
	Regression,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Scenario {
	bench: usize,
	pov: PovCfg,
	analysis: usize,
	layers: u8,
	whitelist: bool,
}

impl std::fmt::Display for Scenario {
	fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
		write!(
			f,
			"{}/{:?}/{:?}/layers={}/whitelist={}",
			BENCHES[self.bench].name,
			self.pov,
			ANALYSES[self.analysis],
			self.layers,
			self.whitelist
		)
	}
}

#[derive(Debug)]
struct Violation {
	scenario: Scenario,
	case: Case,
	actual: u32,
	formula: u128,
	pointwise: u128,
	cause: Cause,
}

#[derive(Default)]
struct Stats {
	cases: usize,
	violations: usize,
	/// `formula / actual` for cases with a non-zero actual proof size.
	ratios: Vec<f64>,
}

struct Report {
	stats: BTreeMap<Scenario, Stats>,
	violations: Vec<Violation>,
}

/// The number of additional trie layers of the states and formulas: `1` covers 16 top-level
/// items, and `2` is the default of `--additional-trie-layers`.
const LAYERS: [u8; 2] = [1, 2];

/// Checks the invariant for every benchmark, PoV mode, analysis, number of additional trie layers
/// and with or without whitelisted key, on `cases_per_bench` random cases per benchmark and
/// number of layers.
fn run(seed: u64, cases_per_bench: usize) -> Report {
	let mut rng = Pcg64::seed_from_u64(seed);
	let mut report = Report { stats: BTreeMap::new(), violations: Vec::new() };
	for (b, bench) in BENCHES.iter().enumerate() {
		for whitelist in [false, true] {
			let training: Vec<_> = training_points()
				.into_iter()
				.map(|(n, m)| training_sample(bench, n, m, whitelist))
				.collect();
			for layers in LAYERS {
				let mut formulas = Vec::new();
				for pov in POV_CFGS {
					for (a, analysis) in ANALYSES.iter().enumerate() {
						let scenario = Scenario { bench: b, pov, analysis: a, layers, whitelist };
						formulas.push((scenario, fit(bench, &training, pov, analysis, layers)));
					}
				}
				let mut case_rng = Pcg64::seed_from_u64(rng.gen());
				for _ in 0..cases_per_bench {
					let case = Case::random(&mut case_rng, layers);
					let actual = case.actual(bench, whitelist);
					let train = training_sample(bench, case.n, case.m, whitelist);
					for (scenario, formula) in &formulas {
						let calculated = formula.eval(case.n, case.m);
						let stats = report.stats.entry(*scenario).or_default();
						stats.cases += 1;
						if actual > 0 {
							stats.ratios.push(calculated as f64 / f64::from(actual));
						}
						if u128::from(actual) > calculated {
							stats.violations += 1;
							let pointwise = pointwise(train.clone(), scenario.pov, layers);
							let cause = if u128::from(actual) > pointwise {
								Cause::Trie
							} else {
								Cause::Regression
							};
							report.violations.push(Violation {
								scenario: *scenario,
								case: case.clone(),
								actual,
								formula: calculated,
								pointwise,
								cause,
							});
						}
					}
				}
			}
		}
	}
	report
}

/// Re-fits the formula of `scenario` and minimizes `case` while it still violates the invariant.
fn minimize(scenario: &Scenario, case: &Case) -> (Case, u32, u128) {
	let bench = &BENCHES[scenario.bench];
	let training: Vec<_> = training_points()
		.into_iter()
		.map(|(n, m)| training_sample(bench, n, m, scenario.whitelist))
		.collect();
	let formula =
		fit(bench, &training, scenario.pov, &ANALYSES[scenario.analysis], scenario.layers);
	let violation = |case: &Case| {
		let actual = case.actual(bench, scenario.whitelist);
		let calculated = formula.eval(case.n, case.m);
		(u128::from(actual) > calculated).then_some((actual, calculated))
	};
	let mut best = case.clone();
	let (mut actual, mut calculated) = violation(&best).expect("minimizing a violation; qed");
	'outer: loop {
		for candidate in best.shrink_candidates() {
			if let Some((a, c)) = violation(&candidate) {
				(best, actual, calculated) = (candidate, a, c);
				continue 'outer;
			}
		}
		break;
	}
	(best, actual, calculated)
}

fn print_report(report: &Report, minimize_per_group: bool) {
	println!(
		"{:<55} {:>6} {:>5} {:>8} {:>8} {:>8}",
		"scenario (bench/pov/analysis)", "cases", "viol", "min", "median", "max"
	);
	// Aggregate over the layers and the whitelist, which mostly shift the ratios.
	let mut grouped = BTreeMap::<(usize, PovCfg, usize), Stats>::new();
	for (scenario, stats) in &report.stats {
		let group = grouped.entry((scenario.bench, scenario.pov, scenario.analysis)).or_default();
		group.cases += stats.cases;
		group.violations += stats.violations;
		group.ratios.extend(&stats.ratios);
	}
	for ((bench, pov, analysis), stats) in &mut grouped {
		stats.ratios.sort_by(|a, b| a.total_cmp(b));
		let ratio = |q: f64| {
			let i = ((stats.ratios.len().max(1) - 1) as f64 * q).round() as usize;
			stats.ratios.get(i).copied().unwrap_or(f64::NAN)
		};
		println!(
			"{:<55} {:>6} {:>5} {:>8.3} {:>8.3} {:>8.3}",
			format!("{}/{:?}/{:?}", BENCHES[*bench].name, pov, ANALYSES[*analysis]),
			stats.cases,
			stats.violations,
			ratio(0.0),
			ratio(0.5),
			ratio(1.0),
		);
	}

	// The largest violation per benchmark, PoV mode, analysis and cause.
	let mut worst = BTreeMap::<_, &Violation>::new();
	for v in &report.violations {
		let key = (v.scenario.bench, v.scenario.pov, v.scenario.analysis, v.cause);
		let excess = |v: &Violation| u128::from(v.actual) - v.formula;
		if worst.get(&key).map_or(true, |w| excess(v) > excess(w)) {
			worst.insert(key, v);
		}
	}
	for v in worst.values() {
		println!(
			"VIOLATION {} cause={:?}: actual {} > formula {} (pointwise {}) at n={} m={} {:?}",
			v.scenario, v.cause, v.actual, v.formula, v.pointwise, v.case.n, v.case.m, v.case.state,
		);
		if minimize_per_group {
			let (case, actual, formula) = minimize(&v.scenario, &v.case);
			println!(
				"  minimized (size {}): actual {actual} > formula {formula} at n={} m={} {:?}",
				case.state.size(),
				case.n,
				case.m,
				case.state
			);
		}
	}
}

/// The violations that the invariant is expected to have, see the report of [`fuzz_quick`].
fn is_known(v: &Violation) -> bool {
	matches!(v.cause, Cause::Regression) &&
		(BENCHES[v.scenario.bench].nonlinear ||
			!matches!(ANALYSES[v.scenario.analysis], AnalysisChoice::Max))
}

#[test]
fn fuzz_quick() {
	let report = run(1, 4);
	print_report(&report, false);
	let unknown: Vec<_> = report.violations.iter().filter(|v| !is_known(v)).collect();
	assert!(unknown.is_empty(), "unexpected violations: {unknown:#?}");
}

/// Reports, per benchmark, PoV mode and number of layers, how often and by how much the actual
/// proof exceeds the pointwise accounting of the training sample at the same components, i.e. the
/// overhead model itself before any regression. The fitted formulas can hide such gaps by
/// over-estimating elsewhere, so [`run`] only classifies them for violations of the formula.
#[test]
#[ignore]
fn pointwise_gaps() {
	let mut gaps = BTreeMap::<(&str, PovCfg, u8), (usize, usize, u128)>::new();
	let mut rng = Pcg64::seed_from_u64(7);
	for bench in &BENCHES {
		for layers in LAYERS {
			for _ in 0..100 {
				let case = Case::random(&mut rng, layers);
				let actual = u128::from(case.actual(bench, false));
				let train = training_sample(bench, case.n, case.m, false);
				for pov in POV_CFGS {
					let bound = pointwise(train.clone(), pov, layers);
					let entry = gaps.entry((bench.name, pov, layers)).or_default();
					entry.0 += 1;
					if actual > bound {
						entry.1 += 1;
						entry.2 = entry.2.max(actual - bound);
					}
				}
			}
		}
	}
	println!("{:<40} {:>6} {:>8} {:>8}", "bench/pov/layers", "cases", "exceeded", "max gap");
	for ((bench, pov, layers), (cases, exceeded, gap)) in gaps {
		println!("{:<40} {cases:>6} {exceeded:>8} {gap:>8}", format!("{bench}/{pov:?}/{layers}"));
	}
}

#[test]
#[ignore]
fn fuzz_long() {
	for seed in [1, 2, 3, 4] {
		println!("seed {seed}");
		let report = run(seed, 50);
		print_report(&report, true);
	}
}

/// The tightest cases for the trie assumptions: single reads from completely filled maps and
/// top-level items, without whitelisted key and with worst case values.
#[test]
fn full_state_single_reads() {
	let bench = &BENCHES[0];
	for layers in LAYERS {
		let state = StateCfg {
			seed: 42,
			fill: [1000; ITEMS.len()],
			fillers: StateCfg::max_fillers(layers),
			random_sizes: false,
		};
		let training: Vec<_> = training_points()
			.into_iter()
			.map(|(n, m)| training_sample(bench, n, m, false))
			.collect();
		for pov in POV_CFGS {
			let formula = fit(bench, &training, pov, &AnalysisChoice::Max, layers);
			for (n, m) in [(1, 0), (0, 1), (2, 0), (1, 1)] {
				let case = Case { n, m, state: state.clone() };
				let actual = case.actual(bench, false);
				let calculated = formula.eval(n, m);
				println!(
					"layers={layers} {pov:?} n={n} m={m}: actual {actual}, formula {calculated} \
					({formula}), ratio {:.3}",
					calculated as f64 / f64::from(actual)
				);
				assert!(u128::from(actual) <= calculated);
			}
		}
	}
}

/// The smallest violation found by [`fuzz_long`], for a benchmark that reads `n^2 / 2` keys of
/// `Large` and `m` keys of `Small`, with `Measured` and `MedianSlopes`.
///
/// This is not a bug of the accounting, but regression smoothing of a non-linear benchmark: the
/// recorded proof is convex in `n`, so the median slope of `n` is larger than the slope near
/// `n = 0`, and the fitted base of the recorded proof saturates at zero. As all `Measured`
/// prefixes share the fit of the recorded proof, this also loses the trie overhead of the linear
/// `Small` reads at `n = 0`: the formula `536*m + 19759*n` yields 536 bytes, while the actual
/// proof has 573 bytes and the pointwise accounting of the training sample is 1597 bytes. With
/// `MaxEncodedLen`, the `Small` reads have their own fit and the invariant holds. `MinSquares`
/// and `Max` over-estimate this point by a factor of about 45.
#[test]
#[ignore]
fn nonlinear_measured_median_slopes_reproducer() {
	let bench = BENCHES.iter().find(|b| b.name == "quadratic").expect("defined above; qed");
	let training: Vec<_> = training_points()
		.into_iter()
		.map(|(n, m)| training_sample(bench, n, m, false))
		.collect();
	let state = StateCfg {
		seed: 15912600512918374642,
		fill: [1000, 0, 1000, 0, 0, 0, 0],
		fillers: 0,
		random_sizes: false,
	};
	let case = Case { n: 0, m: 1, state };
	let actual = case.actual(bench, false);
	let pointwise = pointwise(training_sample(bench, 0, 1, false), PovCfg::Measured, 2);
	for pov in POV_CFGS {
		for analysis in &ANALYSES {
			let formula = fit(bench, &training, pov, analysis, 2);
			println!(
				"{pov:?}/{analysis:?}: {formula} = {} at n=0 m=1, actual {actual}, \
				pointwise {pointwise}",
				formula.eval(0, 1)
			);
		}
	}
	let formula = fit(bench, &training, PovCfg::Measured, &AnalysisChoice::MedianSlopes, 2);
	assert!(u128::from(actual) <= formula.eval(0, 1), "actual {actual} > formula {formula}");
}

/// The number of child hashes that the overhead model `M1` allows for `k` distinct reads from a
/// map with `d = easy_log_16(max_values)` layers: with `n_0 = 1`, `n_i = min(16^i, k)` for
/// `0 < i < d` and `n_d = k`, the visited branch nodes of layer `i` contain at most
/// `16 n_i - n_{i + 1}` hashes of children that are not visited.
fn m1_hashes(d: u32, k: u64) -> u64 {
	let n = |i: u32| match i {
		0 => 1,
		i if i == d => k,
		i => 16u64.pow(i).min(k),
	};
	(0..d).map(|i| (16 * n(i)).saturating_sub(n(i + 1))).sum()
}

/// The decoded size breakdown of a compact proof.
#[derive(Clone, Copy, Debug, Default)]
struct ProofShape {
	/// The encoded size of the compact proof.
	size: u64,
	/// The number of trie nodes in the proof.
	nodes: u64,
	/// The number of child hashes, each encoded in 33 bytes.
	hashes: u64,
}

/// Decodes the nodes of `proof` with the codec of `L`, to count the included child hashes.
fn proof_shape<L: sp_trie::TrieLayout>(proof: &sp_trie::CompactProof) -> ProofShape {
	use trie_db::{
		node::{NodeHandlePlan, NodePlan},
		NodeCodec,
	};
	let mut shape = ProofShape { size: proof.encoded_size() as u64, ..Default::default() };
	for node in proof.iter_compact_encoded_nodes() {
		shape.nodes += 1;
		let plan = L::Codec::decode_plan(node).expect("nodes of a valid proof decode; qed");
		let children = match plan {
			NodePlan::Branch { children, .. } | NodePlan::NibbledBranch { children, .. } => {
				children
			},
			_ => continue,
		};
		shape.hashes +=
			children.iter().filter(|c| matches!(c, Some(NodeHandlePlan::Hash(_)))).count() as u64;
	}
	shape
}

/// Measures the compact proof of `k` distinct random reads from one map with `N` entries of 32
/// byte values, to validate the overhead model `M1` against the current one. The map is either
/// the whole trie (`bare`), or below a FRAME-like prefix next to 200 other top-level items
/// (`framed`). The map sizes are taken from `FUZZ_MAP_SIZES`, by default `4096,65536`, and the
/// number of random key sets per point from `FUZZ_SEEDS`, by default 5.
#[test]
#[ignore]
fn single_map_overhead_model() {
	const VALUE: usize = 32;
	// `Blake2_128Concat` of a `u32` key, and the value.
	const MEL: u64 = 16 + 4 + VALUE as u64;
	const FILLERS: u32 = 200;
	let sizes: Vec<u32> = std::env::var("FUZZ_MAP_SIZES")
		.map(|s| s.split(',').map(|x| x.parse().expect("comma separated numbers")).collect())
		.unwrap_or_else(|_| vec![4096, 65536]);
	let seeds: u64 = std::env::var("FUZZ_SEEDS").map_or(5, |s| s.parse().expect("a number"));
	for map_size in sizes {
		let d = easy_log_16(map_size);
		let mut results = BTreeMap::<(u64, bool), Vec<ProofShape>>::new();
		for framed in [false, true] {
			let start = std::time::Instant::now();
			let prefix = if framed { prefix_of("Map", "Values") } else { Vec::new() };
			let key = |i: u32| {
				let encoded = i.encode();
				[&prefix[..], &blake2_128(&encoded)[..], &encoded[..]].concat()
			};
			let mut rng = Pcg64::seed_from_u64(u64::from(map_size));
			let mut db = MemoryDB::<Blake2Hasher>::default();
			let mut root = H256::default();
			{
				let mut trie = TrieDBMutBuilder::<Layout>::new(&mut db, &mut root).build();
				for i in 0..map_size {
					let value = random_value(&mut rng, VALUE as u32);
					trie.insert(&key(i), &value).expect("in-memory insertion succeeds; qed");
				}
				if framed {
					for f in 0..FILLERS {
						let filler =
							prefix_of(&format!("Filler{}", f / 4), &format!("Item{}", f % 4));
						let len = rng.gen_range(1..=64);
						let value = random_value(&mut rng, len);
						trie.insert(&filler, &value).expect("in-memory insertion succeeds; qed");
					}
				}
			}
			println!("N={map_size} framed={framed}: built in {:?}", start.elapsed());
			for k in [1u64, 2, 4, 16, 64, 256, 512, 1000, 4096] {
				if k > u64::from(map_size) {
					continue;
				}
				for seed in 0..seeds {
					// The same keys with and without frame.
					let mut rng = Pcg64::seed_from_u64(seed * 1_000_003 + k);
					let indices = rand::seq::index::sample(&mut rng, map_size as usize, k as usize);
					let recorder = Recorder::<Blake2Hasher>::default();
					{
						let mut trie_recorder = recorder.as_trie_recorder(root);
						let trie = TrieDBBuilder::<Layout>::new(&db, &root)
							.with_recorder(&mut trie_recorder)
							.build();
						for i in indices.iter() {
							let value = trie.get(&key(i as u32)).expect("nodes are in the db; qed");
							assert!(value.is_some());
						}
					}
					let compact = recorder
						.to_storage_proof()
						.into_compact_proof::<Blake2Hasher>(root)
						.expect("all recorded nodes are from the trie of `root`; qed");
					results.entry((k, framed)).or_default().push(proof_shape::<Layout>(&compact));
				}
			}
		}

		println!(
			"N={map_size} d={d} MEL={MEL}: sizes as max/median over {seeds} seeds; \
			bounds include k*MEL; framed adds 990 (2 trie layers) to the bounds"
		);
		println!(
			"{:>5} | {:>13} {:>11} {:>8} | {:>9} {:>9} {:>4} | {:>13} {:>9} {:>4} | {:>13}",
			"k",
			"bare size",
			"hashes",
			"other/k",
			"current",
			"M1",
			"flag",
			"framed size",
			"M1+990",
			"flag",
			"framed-bare",
		);
		let max_median = |values: &mut Vec<u64>| {
			values.sort();
			(values[values.len() - 1], values[values.len() / 2])
		};
		for ((k, framed), shapes) in &results {
			if *framed {
				continue;
			}
			let framed_shapes = &results[&(*k, true)];
			let (size_max, size_med) = max_median(&mut shapes.iter().map(|s| s.size).collect());
			let (hash_max, hash_med) = max_median(&mut shapes.iter().map(|s| s.hashes).collect());
			let (other_max, _) = max_median(
				&mut shapes.iter().map(|s| (s.size - 33 * s.hashes).div_ceil(*k)).collect(),
			);
			let (fsize_max, fsize_med) =
				max_median(&mut framed_shapes.iter().map(|s| s.size).collect());
			let (diff_max, diff_min) = {
				let mut diffs: Vec<_> = shapes
					.iter()
					.zip(framed_shapes)
					.map(|(b, f)| f.size as i64 - b.size as i64)
					.collect();
				diffs.sort();
				(diffs[diffs.len() - 1], diffs[0])
			};
			let current = k * (495 * u64::from(d) + MEL);
			let m1 = 33 * m1_hashes(d, *k) + k * MEL;
			let flag = |actual: u64, bound: u64| if actual > bound { "OVER" } else { "" };
			println!(
				"{:>5} | {:>6}/{:<6} {:>5}/{:<5} {:>8} | {:>9} {:>9} {:>4} | {:>6}/{:<6} {:>9} {:>4} \
				| {:>6}..{:<6}",
				k,
				size_max,
				size_med,
				hash_max,
				hash_med,
				other_max,
				current,
				m1,
				flag(size_max, m1),
				fsize_max,
				fsize_med,
				m1 + 990,
				flag(fsize_max, m1 + 990),
				diff_min,
				diff_max,
			);
			println!(
				"      | M1 hashes {:>6}, bare nodes max {:>6}",
				m1_hashes(d, *k),
				shapes.iter().map(|s| s.nodes).max().unwrap_or(0)
			);
		}
	}
}
