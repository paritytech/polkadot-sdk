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

// Outputs benchmark results to Rust files that can be ingested by the runtime.

use std::{
	collections::{HashMap, HashSet},
	fs,
	path::PathBuf,
};

use anyhow::Context;
use inflector::Inflector;
use itertools::Itertools;
use serde::Serialize;

use crate::{
	pallet::{
		command::{PovEstimationMode, PovModesMap},
		types::{ComponentRange, ComponentRangeMap},
	},
	shared::UnderscoreHelper,
	PalletCmd,
};
use frame_benchmarking::{
	Analysis, AnalysisChoice, BenchmarkBatchSplitResults, BenchmarkResult, BenchmarkSelector,
};
use frame_support::traits::StorageInfo;
use sp_core::hexdisplay::HexDisplay;
use sp_runtime::traits::Zero;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TEMPLATE: &str = include_str!("./template.hbs");

// This is the final structure we will pass to the Handlebars template.
#[derive(Serialize, Default, Debug, Clone)]
struct TemplateData {
	args: Vec<String>,
	date: String,
	hostname: String,
	cpuname: String,
	version: String,
	pallet: String,
	instance: String,
	header: String,
	cmd: CmdData,
	benchmarks: Vec<BenchmarkData>,
}

// This was the final data we have about each benchmark.
#[derive(Serialize, Default, Debug, Clone, PartialEq)]
struct BenchmarkData {
	name: String,
	components: Vec<Component>,
	#[serde(serialize_with = "string_serialize")]
	base_weight: u128,
	#[serde(serialize_with = "string_serialize")]
	base_reads: u128,
	#[serde(serialize_with = "string_serialize")]
	base_writes: u128,
	#[serde(serialize_with = "string_serialize")]
	base_calculated_proof_size: u128,
	#[serde(serialize_with = "string_serialize")]
	base_recorded_proof_size: u128,
	component_weight: Vec<ComponentSlope>,
	component_reads: Vec<ComponentSlope>,
	component_writes: Vec<ComponentSlope>,
	component_calculated_proof_size: Vec<ComponentSlope>,
	component_recorded_proof_size: Vec<ComponentSlope>,
	component_ranges: Vec<ComponentRange>,
	comments: Vec<String>,
	#[serde(serialize_with = "string_serialize")]
	min_execution_time: u128,
}

// This forwards some specific metadata from the `PalletCmd`
#[derive(Serialize, Default, Debug, Clone)]
struct CmdData {
	steps: u32,
	repeat: u32,
	lowest_range_values: Vec<u32>,
	highest_range_values: Vec<u32>,
	wasm_execution: String,
	chain: String,
	db_cache: u32,
	analysis_choice: String,
	worst_case_map_values: u32,
	additional_trie_layers: u8,
}

// This encodes the component name and whether that component is used.
#[derive(Serialize, Debug, Clone, Eq, PartialEq)]
struct Component {
	name: String,
	is_used: bool,
}

// This encodes the slope of some benchmark related to a component.
#[derive(Serialize, Debug, Clone, Eq, PartialEq)]
struct ComponentSlope {
	name: String,
	#[serde(serialize_with = "string_serialize")]
	slope: u128,
	#[serde(serialize_with = "string_serialize")]
	error: u128,
}

/// The proof size samples of one benchmark, as collected by [`process_storage_results`].
///
/// The calculated proof size is the sum of the fitted `independent` contributions and
/// `layers_base`, plus the maximum of the fitted `recorded` ones. With `P` the recorded proof, `L`
/// the `MaxEncodedLen` estimates and `H` the trie overhead of `Measured` prefixes, this results in
/// `L` if all prefixes use `MaxEncodedLen`, in `P + H` if all use `Measured`, and in `P + H + L`
/// for mixed modes. The trie overhead counts trie nodes shared by several reads once, see
/// [`charge_accesses`].
#[derive(Default, Debug)]
pub(crate) struct ProofSizeSamples {
	/// Per `MaxEncodedLen` storage prefix, its worst case proof size including trie overhead.
	pub independent: HashMap<Vec<u8>, Vec<BenchmarkResult>>,
	/// The constant part of the overhead of the additional trie layers, in bytes. The trie layers
	/// above the read prefixes are shared by them; each prefix is charged its share per read
	/// prefix in its own samples.
	pub layers_base: u64,
	/// Per storage prefix that relies on the recorded proof size (`Measured`, or `Ignored` for
	/// some but not all keys), the samples in which it was accessed. Their proof size is the
	/// recorded proof size plus the trie overhead of all such prefixes accessed in the sample.
	///
	/// Fitting the recorded proof size together with the overhead keeps the fit of a single
	/// `Measured` prefix as before. Keeping the samples per prefix retains a recorded proof size
	/// that is only large in the samples where some prefix is accessed, which a fit over all
	/// samples could smooth away.
	///
	/// The recorded proof size covers all prefixes accessed in a sample, including those using
	/// `MaxEncodedLen`. With mixed modes, the actual size of `MaxEncodedLen` values is therefore
	/// counted both in the recorded proof and in their worst case. This over-estimates, but avoids
	/// missing the measured values when they are larger than the bounded ones.
	pub recorded: HashMap<Vec<u8>, Vec<BenchmarkResult>>,
	/// The same samples as in `recorded`, but with only the trie overhead of the prefix itself.
	/// Fits are not monotonic in their samples, so the fit of `recorded` can be lower than this
	/// one, e.g. when another prefix is only accessed for small components. Including both in the
	/// maximum keeps the result at least as large as the fit for each prefix alone.
	pub recorded_own: HashMap<Vec<u8>, Vec<BenchmarkResult>>,
}

/// Converts a proof size estimate to `u32`, capping it at `u32::MAX`. This only ever
/// over-estimates, and such a proof would be far beyond any block limit anyway. Adds a warning
/// comment once per `what`.
fn capped_proof_size(
	size: u64,
	what: impl FnOnce() -> String,
	warned: &mut HashSet<String>,
	comments: &mut Vec<String>,
) -> u32 {
	u32::try_from(size).unwrap_or_else(|_| {
		let what = what();
		if warned.insert(what.clone()) {
			comments.push(format!(
				"WARNING: the proof size estimate of {what} exceeds `u32::MAX` and was capped"
			));
		}
		u32::MAX
	})
}

/// A fitted proof size: a base and a slope per component.
#[derive(Default, Debug)]
struct ProofSizeFit {
	base: u128,
	slopes: Vec<ComponentSlope>,
}

impl ProofSizeFit {
	/// Combine the base, slopes and errors of `self` and `other` with `op`. A component missing on
	/// one side counts as zero there.
	fn combine(&mut self, other: ProofSizeFit, op: fn(u128, u128) -> u128) {
		self.base = op(self.base, other.base);
		for component in other.slopes {
			match self.slopes.iter_mut().find(|c| c.name == component.name) {
				Some(c) => {
					c.slope = op(c.slope, component.slope);
					c.error = op(c.error, component.error);
				},
				None => self.slopes.push(component),
			}
		}
	}
}

// Small helper to create an `io::Error` from a string.
fn io_error(s: &str) -> std::io::Error {
	use std::io::{Error, ErrorKind};
	Error::new(ErrorKind::Other, s)
}

// This function takes a list of `BenchmarkBatch` and organizes them by pallet into a `HashMap`.
// So this: `[(p1, b1), (p1, b2), (p2, b1), (p1, b3), (p2, b2)]`
// Becomes:
//
// ```
// p1 -> [b1, b2, b3]
// p2 -> [b1, b2]
// ```
fn map_results(
	batches: &[BenchmarkBatchSplitResults],
	storage_info: &[StorageInfo],
	component_ranges: &ComponentRangeMap,
	pov_modes: PovModesMap,
	default_pov_mode: PovEstimationMode,
	analysis_choice: &AnalysisChoice,
	pov_analysis_choice: &AnalysisChoice,
	worst_case_map_values: u32,
	additional_trie_layers: u8,
) -> Result<HashMap<(String, String), Vec<BenchmarkData>>, sc_cli::Error> {
	// Skip if batches is empty.
	if batches.is_empty() {
		return Err(io_error("empty batches").into());
	}

	let mut all_benchmarks = HashMap::<_, Vec<BenchmarkData>>::new();

	for batch in batches {
		// Skip if there are no results
		if batch.time_results.is_empty() {
			continue;
		}

		let pallet_name = String::from_utf8(batch.pallet.clone()).unwrap();
		let instance_name = String::from_utf8(batch.instance.clone()).unwrap();
		let benchmark_data = get_benchmark_data(
			batch,
			storage_info,
			&component_ranges,
			pov_modes.clone(),
			default_pov_mode,
			analysis_choice,
			pov_analysis_choice,
			worst_case_map_values,
			additional_trie_layers,
		)?;
		let pallet_benchmarks = all_benchmarks.entry((pallet_name, instance_name)).or_default();
		pallet_benchmarks.push(benchmark_data);
	}
	Ok(all_benchmarks)
}

// Get an iterator of errors.
fn extract_errors(errors: &Option<Vec<u128>>) -> impl Iterator<Item = u128> + '_ {
	errors
		.as_ref()
		.map(|e| e.as_slice())
		.unwrap_or(&[])
		.iter()
		.copied()
		.chain(std::iter::repeat(0))
}

// Removes the components that have a single value across `results`.
fn remove_constant_components(results: &mut [BenchmarkResult]) {
	let Some(first) = results.first() else { return };
	let varies = first
		.components
		.iter()
		.enumerate()
		.map(|(i, &(_, value))| results.iter().any(|result| result.components[i].1 != value))
		.collect::<Vec<_>>();
	for result in results.iter_mut() {
		let mut varies = varies.iter();
		result
			.components
			.retain(|_| *varies.next().expect("one flag per component; qed"));
	}
}

// Analyze and return the relevant results for a given benchmark.
fn get_benchmark_data(
	batch: &BenchmarkBatchSplitResults,
	storage_info: &[StorageInfo],
	// Per extrinsic component ranges.
	component_ranges: &ComponentRangeMap,
	pov_modes: PovModesMap,
	default_pov_mode: PovEstimationMode,
	analysis_choice: &AnalysisChoice,
	pov_analysis_choice: &AnalysisChoice,
	worst_case_map_values: u32,
	additional_trie_layers: u8,
) -> Result<BenchmarkData, sc_cli::Error> {
	// Analyze benchmarks to get the linear regression.
	let analysis_function = match analysis_choice {
		AnalysisChoice::MinSquares => Analysis::min_squares_iqr,
		AnalysisChoice::MedianSlopes => Analysis::median_slopes,
		AnalysisChoice::Max => Analysis::max,
	};
	let pov_analysis_function = match pov_analysis_choice {
		AnalysisChoice::MinSquares => Analysis::min_squares_iqr,
		AnalysisChoice::MedianSlopes => Analysis::median_slopes,
		AnalysisChoice::Max => Analysis::max,
	};
	let pallet = String::from_utf8(batch.pallet.clone()).unwrap();
	let benchmark = String::from_utf8(batch.benchmark.clone()).unwrap();

	let extrinsic_time = analysis_function(&batch.time_results, BenchmarkSelector::ExtrinsicTime)
		.context(format!("benchmark '{pallet}::{benchmark}'"))
		.map_err(|e| sc_cli::Error::Application(e.into()))?;
	let reads = analysis_function(&batch.db_results, BenchmarkSelector::Reads)
		.context(format!("benchmark '{pallet}::{benchmark}'"))
		.map_err(|e| sc_cli::Error::Application(e.into()))?;
	let writes = analysis_function(&batch.db_results, BenchmarkSelector::Writes)
		.context(format!("benchmark '{pallet}::{benchmark}'"))
		.map_err(|e| sc_cli::Error::Application(e.into()))?;
	let recorded_proof_size =
		pov_analysis_function(&batch.db_results, BenchmarkSelector::ProofSize)
			.context(format!("benchmark '{pallet}::{benchmark}'"))
			.map_err(|e| sc_cli::Error::Application(e.into()))?;

	// Analysis data may include components that are not used, this filters out anything whose value
	// is zero.
	let mut used_components = Vec::new();
	let mut used_extrinsic_time = Vec::new();
	let mut used_reads = Vec::new();
	let mut used_writes = Vec::new();
	let mut used_calculated_proof_size = Vec::<ComponentSlope>::new();
	let mut used_recorded_proof_size = Vec::<ComponentSlope>::new();

	extrinsic_time
		.slopes
		.into_iter()
		.zip(extrinsic_time.names.iter())
		.zip(extract_errors(&extrinsic_time.errors))
		.for_each(|((slope, name), error)| {
			if !slope.is_zero() {
				if !used_components.contains(&name) {
					used_components.push(name);
				}
				used_extrinsic_time.push(ComponentSlope { name: name.clone(), slope, error });
			}
		});
	reads
		.slopes
		.into_iter()
		.zip(reads.names.iter())
		.zip(extract_errors(&reads.errors))
		.for_each(|((slope, name), error)| {
			if !slope.is_zero() {
				if !used_components.contains(&name) {
					used_components.push(name);
				}
				used_reads.push(ComponentSlope { name: name.clone(), slope, error });
			}
		});
	writes
		.slopes
		.into_iter()
		.zip(writes.names.iter())
		.zip(extract_errors(&writes.errors))
		.for_each(|((slope, name), error)| {
			if !slope.is_zero() {
				if !used_components.contains(&name) {
					used_components.push(name);
				}
				used_writes.push(ComponentSlope { name: name.clone(), slope, error });
			}
		});
	recorded_proof_size
		.slopes
		.into_iter()
		.zip(recorded_proof_size.names.iter())
		.zip(extract_errors(&recorded_proof_size.errors))
		.for_each(|((slope, name), error)| {
			if !slope.is_zero() {
				// These are only for comments, so don't touch the `used_components`.
				used_recorded_proof_size.push(ComponentSlope { name: name.clone(), slope, error });
			}
		});
	used_recorded_proof_size.sort_by(|a, b| a.name.cmp(&b.name));

	// We add additional comments showing which storage items were touched, and collect the proof
	// size samples from which the calculated proof size is derived.
	let mut proof_samples = ProofSizeSamples::default();
	let pov_mode = pov_modes.get(&(pallet.clone(), benchmark.clone())).cloned().unwrap_or_default();
	let comments = process_storage_results(
		&mut proof_samples,
		&batch.db_results,
		storage_info,
		&pov_mode,
		default_pov_mode,
		worst_case_map_values,
		additional_trie_layers,
	);

	// The samples touching a storage prefix need not cover every component, e.g. a key touched
	// only at the component max. Components with a single value across them determine no slope.
	for results in proof_samples
		.independent
		.values_mut()
		.chain(proof_samples.recorded.values_mut())
		.chain(proof_samples.recorded_own.values_mut())
	{
		remove_constant_components(results);
	}

	let fit = |results: &Vec<BenchmarkResult>| -> Result<ProofSizeFit, sc_cli::Error> {
		let proof_size = analysis_function(results, BenchmarkSelector::ProofSize)
			.context(format!("benchmark '{pallet}::{benchmark}'"))
			.map_err(|e| sc_cli::Error::Application(e.into()))?;
		let slopes = proof_size
			.slopes
			.into_iter()
			.zip(proof_size.names.iter())
			.zip(extract_errors(&proof_size.errors))
			.map(|((slope, name), error)| ComponentSlope { name: name.clone(), slope, error })
			.collect();
		Ok(ProofSizeFit { base: proof_size.base, slopes })
	};

	// Each prefix's own contribution is fitted on the samples that touch it. These contributions
	// come from distinct storage prefixes, so they add up.
	let mut calculated_proof_size = ProofSizeFit::default();
	for results in proof_samples.independent.values() {
		calculated_proof_size.combine(fit(results)?, u128::saturating_add);
	}
	calculated_proof_size.base =
		calculated_proof_size.base.saturating_add(proof_samples.layers_base.into());
	// All samples in `recorded` and `recorded_own` describe the same recorded proof of the whole
	// benchmark, only restricted to the samples that touch the respective prefix. Adding them up
	// would count the recorded proof once per prefix, see
	// <https://github.com/paritytech/substrate/issues/13765>. So we take their maximum and count
	// it once.
	let mut recorded_proof_fit = ProofSizeFit::default();
	for results in proof_samples.recorded.values().chain(proof_samples.recorded_own.values()) {
		recorded_proof_fit.combine(fit(results)?, u128::max);
	}
	calculated_proof_size.combine(recorded_proof_fit, u128::saturating_add);

	let base_calculated_proof_size = calculated_proof_size.base;
	used_calculated_proof_size
		.extend(calculated_proof_size.slopes.into_iter().filter(|c| !c.slope.is_zero()));
	used_calculated_proof_size.sort_by(|a, b| a.name.cmp(&b.name));

	// This puts a marker on any component which is entirely unused in the weight formula.
	let components = batch.time_results[0]
		.components
		.iter()
		.map(|(name, _)| -> Component {
			let name_string = name.to_string();
			let is_used = used_components.contains(&&name_string) ||
				used_calculated_proof_size.iter().any(|c| c.name == name_string);
			Component { name: name_string, is_used }
		})
		.collect::<Vec<_>>();

	let component_ranges = component_ranges
		.get(&(pallet.clone(), benchmark.clone()))
		.map(|c| c.clone())
		.unwrap_or_default();

	Ok(BenchmarkData {
		name: benchmark,
		components,
		base_weight: extrinsic_time.base,
		base_reads: reads.base,
		base_writes: writes.base,
		base_calculated_proof_size,
		base_recorded_proof_size: recorded_proof_size.base,
		component_weight: used_extrinsic_time,
		component_reads: used_reads,
		component_writes: used_writes,
		component_calculated_proof_size: used_calculated_proof_size,
		component_recorded_proof_size: used_recorded_proof_size,
		component_ranges,
		comments,
		min_execution_time: extrinsic_time.minimum,
	})
}

/// Create weight file from benchmark data and Handlebars template.
pub(crate) fn write_results(
	batches: &[BenchmarkBatchSplitResults],
	storage_info: &[StorageInfo],
	component_ranges: &HashMap<(String, String), Vec<ComponentRange>>,
	pov_modes: PovModesMap,
	default_pov_mode: PovEstimationMode,
	path: &PathBuf,
	cmd: &PalletCmd,
) -> Result<(), sc_cli::Error> {
	// Use custom template if provided.
	let template: String = match &cmd.template {
		Some(template_file) => fs::read_to_string(template_file)?,
		None => TEMPLATE.to_string(),
	};

	// Use header if provided
	let header_text = match &cmd.header {
		Some(header_file) => {
			let text = fs::read_to_string(header_file)?;
			text
		},
		None => String::new(),
	};

	// Date string metadata
	let date = chrono::Utc::now().format("%Y-%m-%d").to_string();

	// Full CLI args passed to trigger the benchmark.
	let args = std::env::args().collect::<Vec<String>>();

	// Which analysis function should be used when outputting benchmarks
	let analysis_choice: AnalysisChoice =
		cmd.output_analysis.clone().try_into().map_err(io_error)?;
	let pov_analysis_choice: AnalysisChoice =
		cmd.output_pov_analysis.clone().try_into().map_err(io_error)?;

	if cmd.additional_trie_layers > 4 {
		println!(
			"WARNING: `additional_trie_layers` is unexpectedly large. It assumes {} storage items.",
			16f64.powi(cmd.additional_trie_layers as i32)
		)
	}

	// Capture individual args
	let cmd_data = CmdData {
		steps: cmd.steps,
		repeat: cmd.repeat,
		lowest_range_values: cmd.lowest_range_values.clone(),
		highest_range_values: cmd.highest_range_values.clone(),
		wasm_execution: cmd.wasm_method.to_string(),
		chain: format!("{:?}", cmd.shared_params.chain),
		db_cache: cmd.database_cache_size,
		analysis_choice: format!("{:?}", analysis_choice),
		worst_case_map_values: cmd.worst_case_map_values,
		additional_trie_layers: cmd.additional_trie_layers,
	};

	// New Handlebars instance with helpers.
	let mut handlebars = handlebars::Handlebars::new();
	handlebars.register_helper("underscore", Box::new(UnderscoreHelper));
	handlebars.register_helper("join", Box::new(JoinHelper));
	// Don't HTML escape any characters.
	handlebars.register_escape_fn(|s| -> String { s.to_string() });

	// Organize results by pallet into a JSON map
	let all_results = map_results(
		batches,
		storage_info,
		component_ranges,
		pov_modes,
		default_pov_mode,
		&analysis_choice,
		&pov_analysis_choice,
		cmd.worst_case_map_values,
		cmd.additional_trie_layers,
	)?;
	let mut created_files = Vec::new();

	for ((pallet, instance), results) in all_results.iter() {
		let mut file_path = path.clone();
		// If a user only specified a directory...
		if file_path.is_dir() {
			// Start with "path/to/pallet_name".
			let mut file_name = pallet.clone();
			// Check if there might be multiple instances benchmarked.
			if all_results.keys().any(|(p, i)| p == pallet && i != instance) {
				// Append "_instance_name".
				file_name = format!("{}_{}", file_name, instance.to_snake_case());
			}
			// "mod::pallet_name.rs" becomes "mod_pallet_name.rs".
			file_name = file_name.replace("::", "_");
			// Some old runtimes have a bug with the pallet and instance name containing a space
			file_name = file_name.replace(" ", "");
			file_path.push(file_name);
			file_path.set_extension("rs");
		}

		let hbs_data = TemplateData {
			args: args.clone(),
			date: date.clone(),
			hostname: cmd.hostinfo_params.hostname(),
			cpuname: cmd.hostinfo_params.cpuname(),
			version: VERSION.to_string(),
			pallet: pallet.to_string(),
			instance: instance.to_string(),
			header: header_text.clone(),
			cmd: cmd_data.clone(),
			benchmarks: results.clone(),
		};

		let mut output_file = fs::File::create(&file_path).map_err(|e| {
			format!("Could not write weight file to: {:?}. Error: {:?}", &file_path, e)
		})?;
		handlebars
			.render_template_to_write(&template, &hbs_data, &mut output_file)
			.map_err(|e| io_error(&e.to_string()))?;
		println!("Created file: {:?}", &file_path);
		created_files.push(file_path);
	}

	let overwritten_files = created_files.iter().duplicates().collect::<Vec<_>>();
	if !overwritten_files.is_empty() {
		let msg = format!(
			"Multiple results were written to the same file. This can happen when \
		there are multiple instances of a pallet deployed and `--output` forces the output of all \
		instances into the same file. Use `--unsafe-overwrite-results` to ignore this error. The \
		affected files are: {:?}",
			overwritten_files
		);

		if cmd.unsafe_overwrite_results {
			println!("{msg}");
		} else {
			return Err(msg.into());
		}
	}
	Ok(())
}

/// This function looks at the keys touched during the benchmark, and the storage info we collected
/// from the pallets, and creates comments with information about the storage keys touched during
/// each benchmark.
///
/// It fills `proof_samples` with the proof size samples per storage prefix, see
/// [`ProofSizeSamples`]. It returns informational comments for human consumption.
pub(crate) fn process_storage_results(
	proof_samples: &mut ProofSizeSamples,
	results: &[BenchmarkResult],
	storage_info: &[StorageInfo],
	pov_modes: &HashMap<(String, String), PovEstimationMode>,
	default_pov_mode: PovEstimationMode,
	worst_case_map_values: u32,
	additional_trie_layers: u8,
) -> Vec<String> {
	let mut comments = Vec::new();
	let mut storage_info_map = storage_info
		.iter()
		.map(|info| (info.prefix.clone(), info))
		.collect::<HashMap<_, _>>();

	// Special hack to show `Skipped Metadata`
	let skip_storage_info = StorageInfo {
		pallet_name: b"Skipped".to_vec(),
		storage_name: b"Metadata".to_vec(),
		prefix: b"Skipped Metadata".to_vec(),
		max_values: None,
		max_size: None,
	};
	storage_info_map.insert(skip_storage_info.prefix.clone(), &skip_storage_info);

	// Special hack to show `Benchmark Override`
	let benchmark_override = StorageInfo {
		pallet_name: b"Benchmark".to_vec(),
		storage_name: b"Override".to_vec(),
		prefix: b"Benchmark Override".to_vec(),
		max_values: None,
		max_size: None,
	};
	storage_info_map.insert(benchmark_override.prefix.clone(), &benchmark_override);

	// This tracks the keys we already identified, so we only generate a single comment.
	let mut identified_prefix = HashSet::<Vec<u8>>::new();
	let mut identified_key = HashSet::<Vec<u8>>::new();
	// The estimates that had to be capped.
	let mut capped = HashSet::<String>::new();

	// We don't warn about unused `pov_modes` keys: proactively setting a PoV mode for a storage
	// item not accessed by every benchmark is legitimate, and truly unknown keys are already
	// caught by `PalletCmd::check_pov_modes`.

	// The storage accesses to charge, see `charge_accesses`.
	let mut accesses = Vec::<Access>::new();

	// We have to iterate in reverse order to catch the largest values for read/write since the
	// components start low and then increase and only the first value is used.
	for (sample, result) in results.iter().enumerate().rev() {
		for (key, reads, writes, whitelisted) in &result.keys {
			// skip keys which are whitelisted
			if *whitelisted {
				continue;
			}

			let prefix_length = key.len().min(32);
			let prefix = key[0..prefix_length].to_vec();
			let is_key_identified = identified_key.contains(key);
			let is_prefix_identified = identified_prefix.contains(&prefix);

			let key_info = storage_info_map.get(&prefix);
			let pallet_name = match key_info {
				Some(k) => String::from_utf8(k.pallet_name.clone()).expect("encoded from string"),
				None => "".to_string(),
			};
			let storage_name = match key_info {
				Some(k) => String::from_utf8(k.storage_name.clone()).expect("encoded from string"),
				None => "".to_string(),
			};
			let max_size = key_info.and_then(|k| k.max_size);

			let override_pov_mode = match key_info {
				Some(_) => {
					// Is there an override for the storage key?
					pov_modes.get(&(pallet_name.clone(), storage_name.clone())).or(
						// .. or for the storage prefix?
						pov_modes.get(&(pallet_name.clone(), "ALL".to_string())).or(
							// .. or for the benchmark?
							pov_modes.get(&("ALL".to_string(), "ALL".to_string())),
						),
					)
				},
				None => None,
			};
			let is_all_ignored = pov_modes.get(&("ALL".to_string(), "ALL".to_string())) ==
				Some(&PovEstimationMode::Ignored);
			if is_all_ignored && override_pov_mode != Some(&PovEstimationMode::Ignored) {
				panic!("The syntax currently does not allow to exclude single keys from a top-level `Ignored` pov-mode.");
			}

			let mode_key = (override_pov_mode, max_size, default_pov_mode);
			let (used_pov_mode, charge) = match mode_key {
				// All is ignored by default and no override:
				(None, _, PovEstimationMode::Ignored)  => (PovEstimationMode::Ignored, None),
				// Some is ignored by override, maybe all:
				(Some(PovEstimationMode::Ignored), _, _) => {
					// The key adds no estimate of its own. If it is applied to all keys, then the
					// result is zero. Otherwise the recorded proof size, which contains the
					// measured size of this key, is still counted, with the additional trie layers.
					let charge = (!is_all_ignored).then_some(Charge::PartiallyIgnored);
					(PovEstimationMode::Ignored, charge)
				},
				(Some(PovEstimationMode::Measured), _, _)|
				(None, _, PovEstimationMode::Measured) |
				// Use best effort in this case since failing would be really annoying.
				(None, None, PovEstimationMode::MaxEncodedLen) => {
					(PovEstimationMode::Measured, Some(Charge::Measured))
				},
				(Some(PovEstimationMode::MaxEncodedLen), Some(max_size), _) |
				(None, Some(max_size), PovEstimationMode::MaxEncodedLen) => {
					(PovEstimationMode::MaxEncodedLen, Some(Charge::MaxEncodedLen(max_size)))
				},
				(Some(PovEstimationMode::MaxEncodedLen), None, _) => {
					panic!("Key does not have MEL bound but MEL PoV estimation mode was specified {:?}", &key);
				},
			};
			if let Some(charge) = charge {
				accesses.push(Access {
					sample,
					prefix: prefix.clone(),
					reads: *reads,
					depth: easy_log_16(
						key_info.and_then(|i| i.max_values).unwrap_or(worst_case_map_values),
					),
					known: key_info.is_some(),
					charge,
				});
			}

			match (is_key_identified, is_prefix_identified) {
				// We already did everything, move on...
				(true, true) => continue,
				(false, true) => {
					// track newly identified key
					identified_key.insert(key.clone());
				},
				(false, false) => {
					// track newly identified key and prefix
					identified_key.insert(key.clone());
					identified_prefix.insert(prefix.clone());
				},
				// Not possible. If the key is known, the prefix is too.
				(true, false) => unreachable!(),
			}

			// For any new prefix, we should write some comment about the number of reads and
			// writes.
			if !is_prefix_identified {
				match key_info {
					Some(_) => {
						let comment = format!(
							"Storage: `{}::{}` (r:{} w:{})",
							pallet_name, storage_name, reads, writes,
						);
						comments.push(comment)
					},
					None => {
						let comment = format!(
							"Storage: UNKNOWN KEY `0x{}` (r:{} w:{})",
							HexDisplay::from(key),
							reads,
							writes,
						);
						comments.push(comment)
					},
				}
			}

			// For any new key, we should add the PoV impact.
			if !is_key_identified {
				match key_info {
					Some(key_info) => {
						match worst_case_pov(
							key_info.max_values,
							key_info.max_size,
							!is_prefix_identified,
							worst_case_map_values,
						) {
							Some(new_pov) => {
								let comment = format!(
									"Proof: `{pallet_name}::{storage_name}` (`max_values`: {:?}, `max_size`: {:?}, added: {}, mode: `{:?}`)",
									key_info.max_values,
									key_info.max_size,
									new_pov,
									used_pov_mode,
								);
								comments.push(comment)
							},
							None => {
								let comment = format!(
									"Proof: `{}::{}` (`max_values`: {:?}, `max_size`: {:?}, mode: `{:?}`)",
									pallet_name, storage_name, key_info.max_values, key_info.max_size,
									used_pov_mode,
								);
								comments.push(comment);
							},
						}
					},
					None => {
						let comment = format!(
							"Proof: UNKNOWN KEY `0x{}` (r:{} w:{})",
							HexDisplay::from(key),
							reads,
							writes,
						);
						comments.push(comment)
					},
				}
			}
		}
	}

	charge_accesses(
		proof_samples,
		results,
		&accesses,
		additional_trie_layers,
		&mut capped,
		&mut comments,
	);

	comments
}

/// How a storage prefix accessed in a benchmark sample is charged.
enum Charge {
	/// Its worst case value size, the given `MaxEncodedLen`, per read, plus its trie overhead.
	MaxEncodedLen(u32),
	/// Its trie overhead, on top of the recorded proof size.
	Measured,
	/// Nothing of its own, but the recorded proof size, which contains its measured size, counts.
	PartiallyIgnored,
}

/// A storage prefix accessed in a benchmark sample.
struct Access {
	/// The index of the sample.
	sample: usize,
	prefix: Vec<u8>,
	/// The number of distinct keys read.
	reads: u32,
	/// The assumed number of trie levels below the prefix, see [`easy_log_16`].
	depth: u32,
	/// Whether the prefix is a known storage item. Unknown prefixes include keys of child tries,
	/// which the benchmarks report alongside the main trie keys, grouped by their first 32 bytes.
	known: bool,
	charge: Charge,
}

/// Fills `proof_samples` with the proof size samples of `accesses`, see [`ProofSizeSamples`].
///
/// The trie overhead is charged with lines bounding [`trie_proof_hashes`], see
/// [`shared_reads_line`]: per known prefix for its reads, selected by its largest number of reads
/// across all samples, and for the additional trie layers above the read prefixes, selected by the
/// largest number of read prefixes in a sample. Using the same line in all samples of a prefix
/// keeps its overhead linear in its reads, so that fitting it does not under-estimate. The overhead
/// stays in the samples of its prefix, so that a prefix accessed only in some samples is not
/// smoothed away by fitting over all samples. Unknown prefixes are charged per read, with their own
/// additional trie layers, as their keys need not share any trie nodes.
fn charge_accesses(
	proof_samples: &mut ProofSizeSamples,
	results: &[BenchmarkResult],
	accesses: &[Access],
	additional_trie_layers: u8,
	capped: &mut HashSet<String>,
	comments: &mut Vec<String>,
) {
	let mut max_reads = HashMap::<&[u8], u64>::new();
	let mut by_sample = vec![Vec::<&Access>::new(); results.len()];
	for access in accesses {
		let max = max_reads.entry(access.prefix.as_slice()).or_default();
		*max = (*max).max(access.reads.into());
		by_sample[access.sample].push(access);
	}
	let max_read_prefixes = by_sample
		.iter()
		.map(|accesses| accesses.iter().filter(|a| a.known && a.reads > 0).count() as u64)
		.max()
		.unwrap_or(0);

	// The additional trie layers above `p` read prefixes are bounded by `base + slope * p`. The
	// base is charged once, and the slope in the samples of every known prefix which is read in
	// any sample, so that a prefix accessed only in some samples keeps its share there.
	let layers = u32::from(additional_trie_layers);
	let (layers_base, layers_slope) = shared_reads_line(max_read_prefixes, layers);
	proof_samples.layers_base = HASH_BYTES.saturating_mul(layers_base);

	// The trie overhead of an access in bytes, including its share of the additional trie layers.
	let overhead = |access: &Access| -> u64 {
		let reads = u64::from(access.reads);
		if !access.known {
			let own_layers = if reads > 0 { 15 * u64::from(layers) } else { 0 };
			let hashes =
				(15 * u64::from(access.depth)).saturating_mul(reads).saturating_add(own_layers);
			return HASH_BYTES.saturating_mul(hashes);
		}
		// The prefix is charged in all its samples if it is read in any, so that the same lines
		// apply to all of them.
		let max = max_reads[access.prefix.as_slice()];
		if max == 0 {
			return 0;
		}
		let (base, slope) = match access.charge {
			Charge::PartiallyIgnored => (0, 0),
			Charge::MaxEncodedLen(_) | Charge::Measured => shared_reads_line(max, access.depth),
		};
		let hashes = base.saturating_add(slope.saturating_mul(reads)).saturating_add(layers_slope);
		HASH_BYTES.saturating_mul(hashes)
	};

	for (result, accesses) in results.iter().zip(&by_sample) {
		// The prefixes of this sample relying on the recorded proof size with their own trie
		// overhead, and the total trie overhead of all of them.
		let mut recorded_prefixes = Vec::<(&[u8], u64)>::new();
		let mut recorded_overhead = 0u64;

		for access in accesses {
			if let Charge::MaxEncodedLen(max_size) = access.charge {
				let size = u64::from(max_size)
					.saturating_mul(access.reads.into())
					.saturating_add(overhead(access));
				let proof_size = capped_proof_size(
					size,
					|| format!("`0x{}`", HexDisplay::from(&access.prefix)),
					capped,
					comments,
				);
				proof_samples
					.independent
					.entry(access.prefix.clone())
					.or_default()
					.push(proof_size_sample(result, proof_size));
				continue;
			}
			let overhead = overhead(access);
			match recorded_prefixes.iter_mut().find(|(p, _)| *p == access.prefix.as_slice()) {
				Some((_, own)) => *own = own.saturating_add(overhead),
				None => recorded_prefixes.push((&access.prefix, overhead)),
			}
			recorded_overhead = recorded_overhead.saturating_add(overhead);
		}

		let mut with_overhead = |overhead: u64| {
			let proof_size = capped_proof_size(
				u64::from(result.proof_size).saturating_add(overhead),
				|| "the recorded proof".into(),
				capped,
				comments,
			);
			proof_size_sample(result, proof_size)
		};
		for (prefix, own_overhead) in recorded_prefixes {
			let sample = with_overhead(recorded_overhead);
			proof_samples.recorded.entry(prefix.to_vec()).or_default().push(sample);
			let sample = with_overhead(own_overhead);
			proof_samples.recorded_own.entry(prefix.to_vec()).or_default().push(sample);
		}
	}
}

/// A sample with the components of `result` and the given proof size.
fn proof_size_sample(result: &BenchmarkResult, proof_size: u32) -> BenchmarkResult {
	BenchmarkResult { components: result.components.clone(), proof_size, ..Default::default() }
}

/// The bytes of a child hash in a compact proof: the hash and its compact length prefix.
const HASH_BYTES: u64 = 33;

/// The largest constant term, in child hashes, of the line chosen by [`shared_reads_line`].
///
/// A larger constant allows a smaller slope, see [`shared_reads_line`]. The constant is charged
/// whenever the prefix is read, so it is limited to keep the over-estimation of calls charged for
/// few reads small: 256 hashes are 8448 bytes, the cost of about 3.4 reads from a map of `16^5`
/// entries.
const MAX_SHARED_READS_BASE: u64 = 256;

/// The number of child hashes needed to prove `k` distinct keys of a trie with `depth` levels of
/// full branch nodes.
///
/// Level `i` holds at most `n_i = min(16^i, k)` of the visited branch nodes. Each of them includes
/// the hashes of its 16 children, except for the visited children, whose hashes are recomputed from
/// the proof. This gives `Σ_{i < depth} (16 n_i - n_{i+1})`, with `n_0 = 1` and `n_depth = k`. For
/// a single key, this is `15 * depth`.
fn trie_proof_hashes(k: u64, depth: u32) -> u64 {
	if k == 0 {
		return 0;
	}
	let nodes = |level: u32| if level == depth { k } else { 16u64.saturating_pow(level).min(k) };
	(0..depth)
		.map(|level| (16 * nodes(level)).saturating_sub(nodes(level + 1)))
		.fold(0, u64::saturating_add)
}

/// A line `(base, slope)`, in child hashes, with `base + slope * k >= trie_proof_hashes(k, depth)`
/// for all `k >= 1`.
///
/// [`trie_proof_hashes`] is concave and piecewise linear in `k`, with a segment between each two
/// consecutive powers of 16. So each segment, extended to a line, bounds it for all `k`. Segment
/// `j` is `16^(j+1) + (15 (depth - 1 - j) - 1) k`; the first one is exact for a single key. The
/// last segment decreases, so instead of it the maximum `15 * 16^(depth - 1)` of the bound, at
/// `16^(depth - 1)` keys, is used as a constant line. Of these lines with a base of at most
/// [`MAX_SHARED_READS_BASE`], this returns the one lowest at `max_k`.
fn shared_reads_line(max_k: u64, depth: u32) -> (u64, u64) {
	if max_k == 0 || depth == 0 {
		return (0, 0);
	}
	let segments = (0..depth.saturating_sub(1))
		.map(|j| (16u64.saturating_pow(j + 1), u64::from(15 * (depth - 1 - j) - 1)));
	let maximum = (15u64.saturating_mul(16u64.saturating_pow(depth - 1)), 0);
	let line = segments
		.chain(core::iter::once(maximum))
		.filter(|(base, _)| *base <= MAX_SHARED_READS_BASE)
		.min_by_key(|(base, slope)| (base.saturating_add(slope.saturating_mul(max_k)), *base))
		.unwrap_or(maximum);
	debug_assert!(
		line.0.saturating_add(line.1.saturating_mul(max_k)) >= trie_proof_hashes(max_k, depth),
		"the line bounds the trie proof at `max_k`; qed"
	);
	line
}

/// The PoV overhead when reading a key the first time out of a map with `max_values` entries.
fn single_read_pov_overhead(max_values: Option<u32>, worst_case_map_values: u32) -> u32 {
	let max_values = max_values.unwrap_or(worst_case_map_values);
	let depth: u32 = easy_log_16(max_values);
	// Normally we have 16 entries of 32 byte hashes per tree layer. In the new trie
	// layout the hashes are prefixed by their compact length, hence 33 instead. The proof
	// compaction can compress one node per layer since we send the value itself,
	// therefore we end up with a size of `15 * 33` per layer.
	depth * 15 * 33
}

/// Given the max values and max size of some storage item, calculate the worst
/// case PoV.
///
/// # Arguments
/// * `max_values`: The maximum number of values in the storage item. `None` for  unbounded items.
/// * `max_size`: The maximum size of the value in the storage. `None` for unbounded items.
fn worst_case_pov(
	max_values: Option<u32>,
	max_size: Option<u32>,
	is_new_prefix: bool,
	worst_case_map_values: u32,
) -> Option<u32> {
	if let Some(max_size) = max_size {
		let trie_size: u32 = if is_new_prefix {
			single_read_pov_overhead(max_values, worst_case_map_values)
		} else {
			0
		};

		Some(trie_size.saturating_add(max_size))
	} else {
		None
	}
}

/// A simple match statement which outputs the log 16 of some value.
fn easy_log_16(i: u32) -> u32 {
	#[allow(clippy::redundant_guards)]
	match i {
		i if i == 0 => 0,
		i if i <= 16 => 1,
		i if i <= 256 => 2,
		i if i <= 4_096 => 3,
		i if i <= 65_536 => 4,
		i if i <= 1_048_576 => 5,
		i if i <= 16_777_216 => 6,
		i if i <= 268_435_456 => 7,
		_ => 8,
	}
}

// A helper to join a string of vectors.
#[derive(Clone, Copy)]
struct JoinHelper;
impl handlebars::HelperDef for JoinHelper {
	fn call<'reg: 'rc, 'rc>(
		&self,
		h: &handlebars::Helper,
		_: &handlebars::Handlebars,
		_: &handlebars::Context,
		_rc: &mut handlebars::RenderContext,
		out: &mut dyn handlebars::Output,
	) -> handlebars::HelperResult {
		use handlebars::JsonRender;
		let param = h.param(0).unwrap();
		let value = param.value();
		let joined = if value.is_array() {
			value
				.as_array()
				.unwrap()
				.iter()
				.map(|v| v.render())
				.collect::<Vec<String>>()
				.join(" ")
		} else {
			value.render()
		};
		out.write(&joined)?;
		Ok(())
	}
}

// u128 does not serialize well into JSON for `handlebars`, so we represent it as a string.
fn string_serialize<S>(x: &u128, s: S) -> Result<S::Ok, S::Error>
where
	S: serde::Serializer,
{
	s.serialize_str(&x.to_string())
}

#[cfg(test)]
mod fuzz;

#[cfg(test)]
mod test {
	use super::*;
	use frame_benchmarking::{BenchmarkBatchSplitResults, BenchmarkParameter, BenchmarkResult};

	fn test_data(
		pallet: &[u8],
		benchmark: &[u8],
		param: BenchmarkParameter,
		base: u32,
		slope: u32,
	) -> BenchmarkBatchSplitResults {
		let mut results = Vec::new();
		for i in 0..5 {
			results.push(BenchmarkResult {
				components: vec![(param, i)],
				extrinsic_time: (base + slope * i).into(),
				storage_root_time: (base + slope * i).into(),
				reads: (base + slope * i).into(),
				repeat_reads: 0,
				writes: (base + slope * i).into(),
				repeat_writes: 0,
				proof_size: (i + 1) * 1024,
				// All R/W come from this key:
				keys: vec![(b"bounded".to_vec(), (base + slope * i), (base + slope * i), false)],
			})
		}

		return BenchmarkBatchSplitResults {
			pallet: [pallet.to_vec(), b"_pallet".to_vec()].concat(),
			instance: b"instance".to_vec(),
			benchmark: [benchmark.to_vec(), b"_benchmark".to_vec()].concat(),
			time_results: results.clone(),
			db_results: results,
		};
	}

	fn test_storage_info() -> Vec<StorageInfo> {
		vec![StorageInfo {
			pallet_name: b"bounded".to_vec(),
			storage_name: b"bounded".to_vec(),
			prefix: b"bounded".to_vec(),
			max_values: Some(1 << 20),
			max_size: Some(32),
		}]
	}

	fn test_pov_mode() -> PovModesMap {
		let mut map = PovModesMap::new();
		map.entry(("scheduler".into(), "first_benchmark".into()))
			.or_default()
			.insert(("scheduler".into(), "mel".into()), PovEstimationMode::MaxEncodedLen);
		map.entry(("scheduler".into(), "first_benchmark".into()))
			.or_default()
			.insert(("scheduler".into(), "measured".into()), PovEstimationMode::Measured);
		map
	}

	fn check_data(benchmark: &BenchmarkData, component: &str, base: u128, slope: u128) {
		assert_eq!(
			benchmark.components,
			vec![Component { name: component.to_string(), is_used: true },],
		);
		// Weights multiplied by 1,000
		assert_eq!(benchmark.base_weight, base * 1_000);
		assert_eq!(
			benchmark.component_weight,
			vec![ComponentSlope { name: component.to_string(), slope: slope * 1_000, error: 0 }]
		);
		// DB Reads/Writes are untouched
		assert_eq!(benchmark.base_reads, base);
		assert_eq!(
			benchmark.component_reads,
			vec![ComponentSlope { name: component.to_string(), slope, error: 0 }]
		);
		assert_eq!(benchmark.base_writes, base);
		assert_eq!(
			benchmark.component_writes,
			vec![ComponentSlope { name: component.to_string(), slope, error: 0 }]
		);
		// Measure PoV is correct
		assert_eq!(benchmark.base_recorded_proof_size, 1024);
		assert_eq!(
			benchmark.component_recorded_proof_size,
			vec![ComponentSlope { name: component.to_string(), slope: 1024, error: 0 }]
		);
	}

	/// We measure a linear proof size but select `pov_mode = MEL` with a present MEL bound for the
	/// type. This should result in the measured PoV being ignored and the MEL used instead.
	#[test]
	fn pov_mode_mel_constant_works() {
		let mut results = Vec::new();
		for i in 0..5 {
			results.push(BenchmarkResult {
				components: vec![(BenchmarkParameter::s, i)],
				extrinsic_time: 0,
				storage_root_time: 0,
				reads: 1,
				repeat_reads: 777,
				writes: 888,
				repeat_writes: 999,
				proof_size: i * 1024,
				keys: vec![(b"mel".to_vec(), 1, 1, false)],
			})
		}

		let data = BenchmarkBatchSplitResults {
			pallet: b"scheduler".to_vec(),
			instance: b"instance".to_vec(),
			benchmark: b"first_benchmark".to_vec(),
			time_results: results.clone(),
			db_results: results,
		};

		let storage_info = vec![StorageInfo {
			pallet_name: b"scheduler".to_vec(),
			storage_name: b"mel".to_vec(),
			prefix: b"mel".to_vec(),
			max_values: None,
			max_size: Some(1 << 22), // MEL of 4 MiB
		}];

		let mapped_results = map_results(
			&[data],
			&storage_info,
			&Default::default(),
			test_pov_mode(),
			PovEstimationMode::MaxEncodedLen,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();
		let result =
			mapped_results.get(&("scheduler".to_string(), "instance".to_string())).unwrap()[0]
				.clone();

		let base = result.base_calculated_proof_size;
		assert!(result.component_calculated_proof_size.is_empty(), "There is no slope");
		// It's a map with 5 layers overhead:
		assert_eq!(base, (1 << 22) + 15 * 33 * 5);
	}

	/// Record a small linear proof size but since MEL is selected and available it should be used
	/// instead.
	#[test]
	fn pov_mode_mel_linear_works() {
		let mut results = Vec::new();
		for i in 0..5 {
			results.push(BenchmarkResult {
				components: vec![(BenchmarkParameter::s, i)],
				extrinsic_time: 0,
				storage_root_time: 0,
				reads: 123,
				repeat_reads: 777,
				writes: 888,
				repeat_writes: 999,
				proof_size: i * 1024,
				keys: vec![("mel".as_bytes().to_vec(), i, 1, false)],
			})
		}

		let data = BenchmarkBatchSplitResults {
			pallet: b"scheduler".to_vec(),
			instance: b"instance".to_vec(),
			benchmark: b"first_benchmark".to_vec(),
			time_results: results.clone(),
			db_results: results,
		};

		let storage_info = vec![StorageInfo {
			pallet_name: b"scheduler".to_vec(),
			storage_name: b"mel".to_vec(),
			prefix: b"mel".to_vec(),
			max_values: None,
			max_size: Some(1 << 22), // MEL of 4 MiB
		}];

		let mapped_results = map_results(
			&[data],
			&storage_info,
			&Default::default(),
			test_pov_mode(),
			PovEstimationMode::MaxEncodedLen,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();
		let result =
			mapped_results.get(&("scheduler".to_string(), "instance".to_string())).unwrap()[0]
				.clone();

		let base = result.base_calculated_proof_size;
		assert_eq!(result.component_calculated_proof_size.len(), 1, "There is a slope");
		let slope = result.component_calculated_proof_size[0].clone().slope;
		// It's a map with 5 trie levels, read up to 4 times. The shared trie overhead is bounded by
		// `16 + 59 * reads` hashes of 33 bytes, also charged where it is not read.
		assert_eq!(base, 33 * 16);
		assert_eq!(slope, (1 << 22) + 33 * 59);
	}

	#[test]
	fn pov_mode_measured_const_works() {
		let mut results = Vec::new();
		for i in 0..5 {
			results.push(BenchmarkResult {
				components: vec![(BenchmarkParameter::s, i)],
				extrinsic_time: 0,
				storage_root_time: 0,
				reads: 123,
				repeat_reads: 777,
				writes: 888,
				repeat_writes: 999,
				proof_size: 1024,
				keys: vec![("measured".as_bytes().to_vec(), 1, 1, false)],
			})
		}

		let data = BenchmarkBatchSplitResults {
			pallet: b"scheduler".to_vec(),
			instance: b"instance".to_vec(),
			benchmark: b"first_benchmark".to_vec(),
			time_results: results.clone(),
			db_results: results,
		};

		let storage_info = vec![StorageInfo {
			pallet_name: b"scheduler".to_vec(),
			storage_name: b"measured".to_vec(),
			prefix: b"measured".to_vec(),
			max_values: None,
			max_size: Some(1 << 22), // MEL of 4 MiB
		}];

		let mapped_results = map_results(
			&[data],
			&storage_info,
			&Default::default(),
			test_pov_mode(),
			PovEstimationMode::MaxEncodedLen,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();
		let result =
			mapped_results.get(&("scheduler".to_string(), "instance".to_string())).unwrap()[0]
				.clone();

		let base = result.base_calculated_proof_size;
		assert!(result.component_calculated_proof_size.is_empty(), "There is no slope");
		// 5 Trie layers overhead because of the 1M max elements in that map:
		assert_eq!(base, 1024 + 15 * 33 * 5);
	}

	#[test]
	fn pov_mode_measured_linear_works() {
		let mut results = Vec::new();
		for i in 0..5 {
			results.push(BenchmarkResult {
				components: vec![(BenchmarkParameter::s, i)],
				extrinsic_time: 0,
				storage_root_time: 0,
				reads: 123,
				repeat_reads: 777,
				writes: 888,
				repeat_writes: 999,
				proof_size: i * 1024,
				keys: vec![("measured".as_bytes().to_vec(), i, 1, false)],
			})
		}

		let data = BenchmarkBatchSplitResults {
			pallet: b"scheduler".to_vec(),
			instance: b"instance".to_vec(),
			benchmark: b"first_benchmark".to_vec(),
			time_results: results.clone(),
			db_results: results,
		};

		let storage_info = vec![StorageInfo {
			pallet_name: b"scheduler".to_vec(),
			storage_name: b"measured".to_vec(),
			prefix: b"measured".to_vec(),
			max_values: None,
			max_size: Some(1 << 22), // MEL of 4 MiB
		}];

		let mapped_results = map_results(
			&[data],
			&storage_info,
			&Default::default(),
			test_pov_mode(),
			PovEstimationMode::MaxEncodedLen,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();
		let result =
			mapped_results.get(&("scheduler".to_string(), "instance".to_string())).unwrap()[0]
				.clone();

		let base = result.base_calculated_proof_size;
		assert_eq!(result.component_calculated_proof_size.len(), 1, "There is a slope");
		let slope = result.component_calculated_proof_size[0].clone().slope;
		// The recorded proof plus the shared trie overhead of a map with 5 trie levels, read up to
		// 4 times: `16 + 59 * reads` hashes of 33 bytes.
		assert_eq!(base, 33 * 16);
		assert_eq!(slope, 1024 + 33 * 59);
	}

	#[test]
	fn pov_mode_ignored_linear_works() {
		let mut results = Vec::new();
		for i in 0..5 {
			results.push(BenchmarkResult {
				components: vec![(BenchmarkParameter::s, i)],
				extrinsic_time: 0,
				storage_root_time: 0,
				reads: 123,
				repeat_reads: 777,
				writes: 888,
				repeat_writes: 999,
				proof_size: i * 1024,
				keys: vec![("ignored".as_bytes().to_vec(), i, 1, false)],
			})
		}

		let data = BenchmarkBatchSplitResults {
			pallet: b"scheduler".to_vec(),
			instance: b"instance".to_vec(),
			benchmark: b"first_benchmark".to_vec(),
			time_results: results.clone(),
			db_results: results,
		};

		let storage_info = vec![StorageInfo {
			pallet_name: b"scheduler".to_vec(),
			storage_name: b"ignored".to_vec(),
			prefix: b"ignored".to_vec(),
			max_values: None,
			max_size: Some(1 << 22), // MEL of 4 MiB
		}];

		let mapped_results = map_results(
			&[data],
			&storage_info,
			&Default::default(),
			test_pov_mode(),
			PovEstimationMode::Ignored,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();
		let result =
			mapped_results.get(&("scheduler".to_string(), "instance".to_string())).unwrap()[0]
				.clone();

		let base = result.base_calculated_proof_size;
		assert!(result.component_calculated_proof_size.is_empty(), "There is no slope");
		assert_eq!(base, 0);
	}

	/// Regression: keys touched only in some samples, so that a component has a single value
	/// across them, used to fail the per-prefix proof-size analysis.
	#[test]
	fn pov_partially_touched_prefixes_work() {
		use BenchmarkParameter::{n, s};
		let sample = |sv, nv, keys| BenchmarkResult {
			components: vec![(s, sv), (n, nv)],
			extrinsic_time: 0,
			storage_root_time: 0,
			reads: 0,
			repeat_reads: 0,
			writes: 0,
			repeat_writes: 0,
			proof_size: 0,
			keys,
		};
		// `s` swept at `n = 4`, then `n` swept at `s = 4`. The `per_n` key is read only in the
		// `n` sweep, `n + 1` times, and the `at_max` key only at `s = n = 4`.
		let mut results = (0..4).map(|i| sample(i, 4, vec![])).collect::<Vec<_>>();
		for i in 0..5 {
			let mut keys = vec![(b"per_n".to_vec(), i + 1, 0, false)];
			if i == 4 {
				keys.push((b"at_max".to_vec(), 1, 0, false));
			}
			results.push(sample(4, i, keys));
		}

		let data = BenchmarkBatchSplitResults {
			pallet: b"scheduler".to_vec(),
			instance: b"instance".to_vec(),
			benchmark: b"first_benchmark".to_vec(),
			time_results: results.clone(),
			db_results: results,
		};

		// Results are mapped with the median-slopes analysis.
		let mapped_results = map_results(
			&[data],
			&[],
			&Default::default(),
			Default::default(),
			PovEstimationMode::Measured,
			&AnalysisChoice::MedianSlopes,
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();
		let result =
			mapped_results.get(&("scheduler".to_string(), "instance".to_string())).unwrap()[0]
				.clone();

		// One read overhead per read and `n` for `per_n`. The single `at_max` sample becomes a
		// constant: the overhead of all six reads of that sample, from both prefixes.
		let overhead = single_read_pov_overhead(None, 1_000_000) as u128;
		assert_eq!(result.base_calculated_proof_size, 6 * overhead);
		assert_eq!(
			result.component_calculated_proof_size,
			vec![ComponentSlope { name: "n".to_string(), slope: overhead, error: 0 }]
		);
	}

	/// Helpers for the proof size accounting tests below. All of them run the real
	/// `map_results` on a `scheduler::first_benchmark`, with the same analysis choice for the
	/// time and proof size analysis.
	mod accounting {
		use super::*;
		use BenchmarkParameter::{m, n, s};

		/// The trie overhead of a single read from a map with at most 16 values.
		pub const OV16: u128 = 15 * 33;
		/// The trie overhead of a single read from a map with the default `--map-size`.
		pub const OV_DEFAULT: u128 = 5 * 15 * 33;

		pub const ALL_ANALYSES: [AnalysisChoice; 3] =
			[AnalysisChoice::MinSquares, AnalysisChoice::MedianSlopes, AnalysisChoice::Max];

		/// The analysis function of `choice`, as used by `map_results`.
		pub fn analysis_fn(
			choice: &AnalysisChoice,
		) -> fn(&Vec<BenchmarkResult>, BenchmarkSelector) -> Result<Analysis, anyhow::Error> {
			match choice {
				AnalysisChoice::MinSquares => Analysis::min_squares_iqr,
				AnalysisChoice::MedianSlopes => Analysis::median_slopes,
				AnalysisChoice::Max => Analysis::max,
			}
		}

		/// A sample with the given components, recorded proof size and `(prefix, reads)` keys.
		pub fn sample(
			components: &[(BenchmarkParameter, u32)],
			proof_size: u32,
			keys: &[(&[u8], u32)],
		) -> BenchmarkResult {
			BenchmarkResult {
				components: components.to_vec(),
				extrinsic_time: 1_000 +
					10 * components.iter().map(|(_, v)| *v as u128).sum::<u128>(),
				reads: keys.iter().map(|(_, r)| *r).sum(),
				writes: keys.len() as u32,
				proof_size,
				keys: keys.iter().map(|(k, r)| (k.to_vec(), *r, 0, false)).collect(),
				..Default::default()
			}
		}

		/// Samples over `s` in `0..5`, as produced by `f(s)`.
		pub fn sweep(f: impl Fn(u32) -> (u32, Vec<(&'static [u8], u32)>)) -> Vec<BenchmarkResult> {
			(0..5)
				.map(|v| {
					let (proof_size, keys) = f(v);
					sample(&[(s, v)], proof_size, &keys)
				})
				.collect()
		}

		pub fn info(name: &[u8], max_values: Option<u32>, max_size: Option<u32>) -> StorageInfo {
			StorageInfo {
				pallet_name: b"scheduler".to_vec(),
				storage_name: name.to_vec(),
				prefix: name.to_vec(),
				max_values,
				max_size,
			}
		}

		pub fn analyze(
			results: Vec<BenchmarkResult>,
			storage_info: &[StorageInfo],
			overrides: &[(&str, &str, PovEstimationMode)],
			default_pov_mode: PovEstimationMode,
			analysis: &AnalysisChoice,
			additional_trie_layers: u8,
		) -> BenchmarkData {
			let mut pov_modes = PovModesMap::new();
			for (pallet, storage, mode) in overrides {
				pov_modes
					.entry(("scheduler".into(), "first_benchmark".into()))
					.or_default()
					.insert((pallet.to_string(), storage.to_string()), *mode);
			}
			let data = BenchmarkBatchSplitResults {
				pallet: b"scheduler".to_vec(),
				instance: b"instance".to_vec(),
				benchmark: b"first_benchmark".to_vec(),
				time_results: results.clone(),
				db_results: results,
			};
			let mapped = map_results(
				&[data],
				storage_info,
				&Default::default(),
				pov_modes,
				default_pov_mode,
				analysis,
				analysis,
				1_000_000,
				additional_trie_layers,
			)
			.unwrap();
			mapped.get(&("scheduler".to_string(), "instance".to_string())).unwrap()[0].clone()
		}

		/// The calculated proof size as `(base, [(component, slope)])`.
		pub fn proof(data: &BenchmarkData) -> (u128, Vec<(String, u128)>) {
			(
				data.base_calculated_proof_size,
				data.component_calculated_proof_size
					.iter()
					.map(|c| (c.name.clone(), c.slope))
					.collect(),
			)
		}

		pub fn expect(base: u128, slopes: &[(&str, u128)]) -> (u128, Vec<(String, u128)>) {
			(base, slopes.iter().map(|(name, slope)| (name.to_string(), *slope)).collect())
		}

		/// Two components swept separately, each with the other one at its maximum.
		pub fn two_sweeps(
			f: impl Fn(u32, u32) -> (u32, Vec<(&'static [u8], u32)>),
		) -> Vec<BenchmarkResult> {
			let mut results = Vec::new();
			for v in 0..5 {
				let (proof_size, keys) = f(v, 4);
				results.push(sample(&[(n, v), (m, 4)], proof_size, &keys));
			}
			for v in 0..4 {
				let (proof_size, keys) = f(4, v);
				results.push(sample(&[(n, 4), (m, v)], proof_size, &keys));
			}
			results
		}
	}

	/// The worst cases of `MaxEncodedLen` prefixes add up, for both the base and the slopes. The
	/// previous maximum over prefixes kept only the largest one.
	#[test]
	fn pov_accounting_mel_prefixes_add_up() {
		use accounting::*;
		let storage_info = [info(b"small", None, Some(4096)), info(b"large", None, Some(8192))];
		for analysis in &ALL_ANALYSES {
			// One read from each prefix: 4096 + 2475 + 8192 + 2475 = 17238, not 10667.
			let data = analyze(
				sweep(|_| (0, vec![(b"small", 1), (b"large", 1)])),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			assert_eq!(proof(&data), expect(17238, &[]), "{analysis:?}");
			assert_eq!(17238, 4096 + 8192 + 2 * OV_DEFAULT);

			// `1 + s` reads from each prefix: the slopes add up as well. Further reads from the
			// same map share trie nodes and cost `59` instead of `75` hashes of 33 bytes each.
			let data = analyze(
				sweep(|v| (0, vec![(b"small", 1 + v), (b"large", 1 + v)])),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			assert_eq!(
				proof(&data),
				expect(17238, &[("s", 4096 + 8192 + 2 * 33 * 59)]),
				"{analysis:?}"
			);
		}
	}

	/// Five `Measured` prefixes count the recorded proof size once, including its slope, plus the
	/// trie overhead of every prefix. The single trie node of a map with 16 values covers all of
	/// its reads. Adding up the per-prefix results of the previous
	/// implementation would count the recorded proof five times, see
	/// <https://github.com/paritytech/substrate/issues/13765>.
	#[test]
	fn pov_accounting_measured_prefixes_count_recorded_proof_once() {
		use accounting::*;
		let prefixes: [&'static [u8]; 5] = [b"p1", b"p2", b"p3", b"p4", b"p5"];
		let storage_info = prefixes.map(|p| info(p, Some(16), Some(100)));
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| (1000 + 500 * v, prefixes.iter().map(|p| (*p, 1 + v)).collect())),
				&storage_info,
				&[],
				PovEstimationMode::Measured,
				analysis,
				0,
			);
			assert_eq!(proof(&data), expect(1000 + 5 * OV16, &[("s", 500)]), "{analysis:?}");
		}
	}

	/// A large measured payload with several bounded prefixes results in `P + H + L`. The previous
	/// maximum drops the bounded prefixes, and adding up the previous per-prefix results counts
	/// the payload twice.
	#[test]
	fn pov_accounting_mixed_modes() {
		use accounting::*;
		let storage_info = [
			info(b"payload1", Some(16), None),
			info(b"payload2", Some(16), None),
			info(b"a", Some(16), Some(100)),
			info(b"b", Some(16), Some(200)),
		];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| {
					(
						100_000 + 10_000 * v,
						vec![(b"payload1", 1), (b"payload2", 1), (b"a", 1), (b"b", v)],
					)
				}),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			// P = 100_000 + 10_000 * s, H = 2 * OV16, L = (OV16 + 100) + (OV16 + 200 * s): the
			// single trie node of `b` is charged once for all its reads.
			assert_eq!(
				proof(&data),
				expect(100_000 + 2 * OV16 + OV16 + 100 + OV16, &[("s", 10_000 + 200)]),
				"{analysis:?}"
			);
		}
	}

	/// A single `Measured` prefix is fitted together with the recorded proof, as before this
	/// accounting: fitting `P` and `H` separately and adding them can be lower, since the median
	/// and IQR based analyses are not additive. `H` includes the prefix's share of the additional
	/// trie layers.
	#[test]
	fn pov_accounting_single_measured_prefix_is_fitted_with_recorded_proof() {
		use accounting::*;
		let storage_info = [info(b"measured", None, None)];
		let reads = [0, 0, 0, 2, 2];
		let recorded = [1000, 1000, 1000, 1000, 2000];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| (recorded[v as usize], vec![(b"measured", reads[v as usize])])),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				2,
			);
			// The joint fit of `P + H`, with `H` the shared trie overhead of up to 2 reads from a
			// map with 5 trie levels, `16 + 59 * reads` hashes, plus the prefix's share of 2
			// additional trie layers, 14 hashes, charged in all samples. The layers' constant of 16
			// hashes is added once.
			let joint = sweep(|v| {
				let r = reads[v as usize];
				(recorded[v as usize] + 33 * (16 + 59 * r + 14), vec![])
			});
			let analysis_fn = match analysis {
				AnalysisChoice::MinSquares => Analysis::min_squares_iqr,
				AnalysisChoice::MedianSlopes => Analysis::median_slopes,
				AnalysisChoice::Max => Analysis::max,
			};
			let fit = analysis_fn(&joint, BenchmarkSelector::ProofSize).unwrap();
			let slopes =
				fit.slopes.iter().filter(|s| **s != 0).map(|s| ("s", *s)).collect::<Vec<_>>();
			assert_eq!(proof(&data), expect(fit.base + 33 * 16, &slopes), "{analysis:?}");
		}
	}

	/// The additional trie layers of a prefix read only in some samples are not smoothed away by
	/// fitting over all samples.
	#[test]
	fn pov_accounting_additional_trie_layers_of_conditional_prefix() {
		use accounting::*;
		let storage_info =
			[info(b"always", Some(16), Some(10)), info(b"rare", Some(16), Some(100))];
		for analysis in &ALL_ANALYSES {
			let only_rare = analyze(
				sweep(|v| (0, if v == 4 { vec![(b"rare", 1)] } else { vec![] })),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				2,
			);
			// At `s = 4`: 100 + OV16 and 2 layers for 1 prefix, `16 + 14` hashes.
			assert_eq!(proof(&only_rare), expect(100 + OV16 + 33 * 30, &[]), "{analysis:?}");

			let with_always = analyze(
				sweep(|v| {
					let mut keys: Vec<(&'static [u8], u32)> = vec![(b"always", 1)];
					if v == 4 {
						keys.push((b"rare", 1));
					}
					(0, keys)
				}),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				2,
			);
			// At `s = 4`: both estimates and 2 layers for 2 prefixes, `16 + 14 * 2` hashes.
			let expected = (10 + OV16) + (100 + OV16) + 33 * (16 + 14 * 2);
			assert_eq!(proof(&with_always), expect(expected, &[]), "{analysis:?}");
		}
	}

	/// The recorded proof is fitted with the overhead of each prefix alone too: the fit of the
	/// recorded proof plus the overhead of all `Measured` prefixes can be lower than the fit with
	/// the overhead of one prefix, since fits are not monotonic in their samples.
	#[test]
	fn pov_accounting_recorded_proof_includes_per_prefix_fits() {
		use accounting::*;
		let storage_info = [info(b"a", Some(16), None), info(b"b", Some(16), None)];
		// Recorded proof sizes over `s` in `0..5` and the values of `s` touching `a` and `b`.
		let cases: [([u32; 5], &[u32], &[u32]); 3] = [
			([1000, 1000, 1000, 1000, 4000], &[1, 3, 4], &[0, 1]),
			([1000, 1500, 2000, 2500, 5000], &[0, 1, 2, 3, 4], &[0, 1]),
			([1000, 1000, 1000, 2000, 3000], &[2, 4], &[0, 1, 2, 3]),
		];
		let mut joint_alone_is_lower = false;
		for (recorded, at_a, at_b) in cases {
			let keys = |v: u32| {
				let mut keys: Vec<(&'static [u8], u32)> = Vec::new();
				if at_a.contains(&v) {
					keys.push((b"a", 1));
				}
				if at_b.contains(&v) {
					keys.push((b"b", 1));
				}
				keys
			};
			for analysis in &ALL_ANALYSES {
				let data = analyze(
					sweep(|v| (recorded[v as usize], keys(v))),
					&storage_info,
					&[],
					PovEstimationMode::MaxEncodedLen,
					analysis,
					0,
				);
				let (base, slopes) = proof(&data);
				let slope = slopes.first().map_or(0, |(_, slope)| *slope);
				// Componentwise maximum over prefixes of the fit of `P + overhead` on the samples
				// touching it, with the overhead of only that prefix (`own`) or of all (`joint`).
				let fit_max = |overhead_of: &dyn Fn(u32) -> u32| {
					[at_a, at_b]
						.iter()
						.map(|at| {
							let samples = at
								.iter()
								.map(|v| {
									let proof_size = recorded[*v as usize] + overhead_of(*v);
									sample(&[(BenchmarkParameter::s, *v)], proof_size, &[])
								})
								.collect::<Vec<_>>();
							let fit = analysis_fn(analysis)(&samples, BenchmarkSelector::ProofSize)
								.unwrap();
							(fit.base, fit.slopes[0])
						})
						.fold((0, 0), |(b, s), (fb, fs)| (b.max(fb), s.max(fs)))
				};
				let own = fit_max(&|_| OV16 as u32);
				let joint = fit_max(&|v| OV16 as u32 * keys(v).len() as u32);
				assert!(base >= own.0 && slope >= own.1, "{analysis:?}: {base} + {slope} * s");
				assert_eq!((base, slope), (own.0.max(joint.0), own.1.max(joint.1)));
				joint_alone_is_lower |= joint.0 < own.0 || joint.1 < own.1;
			}
		}
		assert!(joint_alone_is_lower, "the cases cover a lower joint fit");
	}

	/// A `Measured` prefix touched only at the component maximum keeps the recorded proof of
	/// that sample, even though fitting the recorded proof over all samples would smooth it away.
	#[test]
	fn pov_accounting_conditional_measured_prefix() {
		use accounting::*;
		let storage_info = [info(b"always", Some(16), Some(10)), info(b"rare", Some(16), None)];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| match v {
					4 => (50_100, vec![(b"always", 1), (b"rare", 1)]),
					_ => (100, vec![(b"always", 1)]),
				}),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			// `always`: OV16 + 10, `rare`: OV16 and its recorded proof size of 50_100.
			assert_eq!(proof(&data), expect(OV16 + 10 + OV16 + 50_100, &[]), "{analysis:?}");
		}
		// In contrast, fitting the recorded proof over all samples loses the spike.
		let all = sweep(|v| (if v == 4 { 50_100 } else { 100 }, vec![]));
		let fit = Analysis::median_slopes(&all, BenchmarkSelector::ProofSize).unwrap();
		assert!(fit.base + fit.slopes[0] * 4 < 50_100);
	}

	/// The recorded proof is counted once even if the `Measured` prefixes relying on it are
	/// touched in different samples: the largest fit is used. Since only one of them is accessed
	/// per sample, their overheads do not add up either.
	#[test]
	fn pov_accounting_measured_prefixes_in_different_samples() {
		use accounting::*;
		let storage_info = [info(b"low", Some(16), None), info(b"high", Some(16), None)];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| match v {
					0..=2 => (1000 * v, vec![(b"low", 1)]),
					_ => (1000 * v, vec![(b"high", 1)]),
				}),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			let (base, slopes) = proof(&data);
			// Both fit `OV16 + 1000 * s`.
			assert_eq!(slopes, expect(0, &[("s", 1000)]).1, "{analysis:?}");
			assert_eq!(base, OV16, "{analysis:?}");
		}
	}

	/// A prefix observed only at the component maximum is a constant cost. The single trie node of
	/// a map with 16 values is charged once for all its reads, also where it is not read.
	#[test]
	fn pov_accounting_prefix_observed_once() {
		use accounting::*;
		let storage_info =
			[info(b"per_s", Some(16), Some(100)), info(b"at_max", Some(16), Some(1000))];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| match v {
					4 => (0, vec![(b"per_s", v), (b"at_max", 1)]),
					_ => (0, vec![(b"per_s", v)]),
				}),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			assert_eq!(proof(&data), expect(OV16 + 1000 + OV16, &[("s", 100)]), "{analysis:?}");
		}
	}

	/// The slopes of several prefixes add up per component, with multiple components. Each map of
	/// 16 values has a single trie node, charged once.
	#[test]
	fn pov_accounting_multiple_components() {
		use accounting::*;
		let storage_info = [
			info(b"a", Some(16), Some(100)),
			info(b"b", Some(16), Some(200)),
			info(b"c", Some(16), Some(50)),
		];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				two_sweeps(|n, m| (0, vec![(b"a", n), (b"b", m), (b"c", n)])),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			assert_eq!(
				proof(&data),
				expect(3 * OV16, &[("m", 200), ("n", 100 + 50)]),
				"{analysis:?}"
			);
			assert!(data.components.iter().all(|c| c.is_used));
		}
	}

	/// `reads` counts the distinct keys read per prefix. The benchmarking backend already counts
	/// repeated reads of the same key once (see `get_read_and_written_keys` in `sc-client-db`), so
	/// here one read is charged once and three distinct keys thrice, for both modes, sharing trie
	/// nodes. The recorded proof is still counted once.
	#[test]
	fn pov_accounting_distinct_keys_in_one_prefix() {
		use accounting::*;
		let storage_info = [info(b"mel", None, Some(100)), info(b"measured", None, None)];
		for (reads, analysis) in
			[1, 3].into_iter().flat_map(|r| ALL_ANALYSES.iter().map(move |a| (r, a)))
		{
			let data = analyze(
				sweep(|_| (700, vec![(b"mel", reads), (b"measured", reads)])),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			// Each map has 5 trie levels: `16 + 59 * reads` hashes, `75` for a single read.
			let reads = reads as u128;
			let overhead = 33 * (16 + 59 * reads);
			assert_eq!(
				proof(&data),
				expect(reads * 100 + overhead + 700 + overhead, &[]),
				"{analysis:?}"
			);
			if reads == 1 {
				assert_eq!(overhead, OV_DEFAULT);
			}
		}
	}

	/// A benchmark-wide `Ignored` results in zero, also with additional trie layers.
	#[test]
	fn pov_accounting_all_ignored_is_zero() {
		use accounting::*;
		let storage_info = [info(b"mel", Some(16), Some(100)), info(b"measured", Some(16), None)];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| (1000 + v, vec![(b"mel", 1 + v), (b"measured", 1)])),
				&storage_info,
				&[("ALL", "ALL", PovEstimationMode::Ignored)],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				3,
			);
			assert_eq!(proof(&data), expect(0, &[]), "{analysis:?}");
		}
	}

	/// With `Ignored` as default mode, only the overridden prefixes count. Prefixes without an
	/// override add neither an estimate nor the recorded proof.
	#[test]
	fn pov_accounting_default_ignored_with_overrides() {
		use accounting::*;
		let storage_info = [
			info(b"mel", Some(16), Some(100)),
			info(b"measured", Some(16), Some(100)),
			info(b"other", Some(16), Some(100)),
		];
		let results =
			|keys: Vec<(&'static [u8], u32)>| sweep(move |v| (1000 + 100 * v, keys.clone()));
		for analysis in &ALL_ANALYSES {
			// No override: nothing counts.
			let data = analyze(
				results(vec![(b"other", 1)]),
				&storage_info,
				&[],
				PovEstimationMode::Ignored,
				analysis,
				2,
			);
			assert_eq!(proof(&data), expect(0, &[]), "{analysis:?}");

			// A `MaxEncodedLen` override: only its estimate, with the trie layers.
			let data = analyze(
				results(vec![(b"mel", 1), (b"other", 1)]),
				&storage_info,
				&[("scheduler", "mel", PovEstimationMode::MaxEncodedLen)],
				PovEstimationMode::Ignored,
				analysis,
				2,
			);
			assert_eq!(proof(&data), expect(OV16 + 100 + 2 * OV16, &[]), "{analysis:?}");

			// Both overrides: `P + H + L`.
			let data = analyze(
				results(vec![(b"mel", 1), (b"measured", 1), (b"other", 1)]),
				&storage_info,
				&[
					("scheduler", "mel", PovEstimationMode::MaxEncodedLen),
					("scheduler", "measured", PovEstimationMode::Measured),
				],
				PovEstimationMode::Ignored,
				analysis,
				0,
			);
			assert_eq!(
				proof(&data),
				expect(1000 + OV16 + OV16 + 100, &[("s", 100)]),
				"{analysis:?}"
			);
		}
	}

	/// A prefix ignored by override adds no estimate of its own, but as before the recorded proof,
	/// which contains its measured size, still counts, and so do the additional trie layers.
	#[test]
	fn pov_accounting_partially_ignored() {
		use accounting::*;
		let storage_info = [info(b"mel", Some(16), Some(100)), info(b"ignored", Some(16), None)];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| (500 + 50 * v, vec![(b"mel", 1), (b"ignored", 1 + v)])),
				&storage_info,
				&[("scheduler", "ignored", PovEstimationMode::Ignored)],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				1,
			);
			// P, the `mel` estimate, and one additional layer, a single node shared by both
			// prefixes.
			let expected = expect(500 + (OV16 + 100) + OV16, &[("s", 50)]);
			assert_eq!(proof(&data), expected, "{analysis:?}");
		}
	}

	/// Whitelisted keys are skipped. Prefixes without a MEL bound or without storage info fall
	/// back to `Measured`, the latter with the default `--map-size` overhead.
	#[test]
	fn pov_accounting_whitelist_and_missing_metadata() {
		use accounting::*;
		let storage_info = [info(b"mel", Some(16), Some(100)), info(b"unbounded", Some(16), None)];
		for analysis in &ALL_ANALYSES {
			let mut results =
				sweep(|v| (2000 + v, vec![(b"mel", 1), (b"unbounded", 1), (b"unknown", 1)]));
			for result in results.iter_mut() {
				result.keys.push((b"whitelisted".to_vec(), 100, 100, true));
			}
			let data =
				analyze(results, &storage_info, &[], PovEstimationMode::MaxEncodedLen, analysis, 0);
			assert_eq!(
				proof(&data),
				expect(OV16 + 100 + 2000 + OV16 + OV_DEFAULT, &[("s", 1)]),
				"{analysis:?}"
			);
		}
	}

	/// Additional trie layers are shared by the prefixes read in a sample, independent of their
	/// number of reads, and not charged for prefixes that are only written.
	#[test]
	fn pov_accounting_additional_trie_layers_shared_by_read_prefixes() {
		use accounting::*;
		let storage_info = [
			info(b"a", Some(16), Some(100)),
			info(b"b", Some(16), Some(100)),
			info(b"written", Some(16), Some(100)),
		];
		let results = || sweep(|v| (0, vec![(b"a", 1 + v), (b"b", 1), (b"written", 0)]));
		for analysis in &ALL_ANALYSES {
			let without = analyze(
				results(),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			let with = analyze(
				results(),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				3,
			);
			assert_eq!(proof(&without), expect(2 * (OV16 + 100), &[("s", 100)]), "{analysis:?}");
			// 3 layers above 2 read prefixes: at most `16 + 29 * 2` hashes, instead of
			// `2 * 3 * 15` for two independent paths.
			assert_eq!(
				proof(&with),
				expect(2 * (OV16 + 100) + 33 * (16 + 29 * 2), &[("s", 100)]),
				"{analysis:?}"
			);
		}
	}

	/// Estimates that do not fit into a `u32` are capped instead of overflowing, and the capped
	/// contributions of several prefixes still add up, with the additional trie layers on top.
	#[test]
	fn pov_accounting_arithmetic_boundaries() {
		use accounting::*;
		let huge = u32::MAX - 10;
		let storage_info = [info(b"x", None, Some(huge)), info(b"y", None, Some(huge))];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|_| (u32::MAX, vec![(b"x", 3), (b"y", 1)])),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				u8::MAX,
			);
			// 255 layers above 2 prefixes: `16 + (15 * 254 - 1) * 2` hashes. Each prefix's share is
			// part of its capped estimate, the constant is added once.
			assert_eq!(proof(&data), expect(2 * u32::MAX as u128 + 33 * 16, &[]), "{analysis:?}");
			assert!(data.comments.iter().any(|c| c.contains("was capped")));
		}
	}

	/// The time, read, write and recorded proof size analysis does not depend on the proof size
	/// accounting.
	#[test]
	fn pov_accounting_leaves_other_analysis_unchanged() {
		use accounting::*;
		let storage_info = [info(b"mel", Some(16), Some(100)), info(b"measured", Some(16), None)];
		let results = sweep(|v| (300 + 7 * v, vec![(b"mel", 1 + 2 * v), (b"measured", 1)]));
		for analysis in &ALL_ANALYSES {
			let analysis_fn = match analysis {
				AnalysisChoice::MinSquares => Analysis::min_squares_iqr,
				AnalysisChoice::MedianSlopes => Analysis::median_slopes,
				AnalysisChoice::Max => Analysis::max,
			};
			let time = analysis_fn(&results, BenchmarkSelector::ExtrinsicTime).unwrap();
			let reads = analysis_fn(&results, BenchmarkSelector::Reads).unwrap();
			let writes = analysis_fn(&results, BenchmarkSelector::Writes).unwrap();
			// The recorded proof size uses the PoV analysis, the same choice here.
			let recorded = analysis_fn(&results, BenchmarkSelector::ProofSize).unwrap();
			let modes = [
				PovEstimationMode::MaxEncodedLen,
				PovEstimationMode::Measured,
				PovEstimationMode::Ignored,
			];
			for mode in modes {
				let data = analyze(results.clone(), &storage_info, &[], mode, analysis, 2);
				assert_eq!(data.base_weight, time.base);
				assert_eq!(
					data.component_weight.iter().map(|c| c.slope).collect::<Vec<_>>(),
					time.slopes
				);
				assert_eq!(data.base_reads, reads.base);
				assert_eq!(
					data.component_reads.iter().map(|c| c.slope).collect::<Vec<_>>(),
					reads.slopes
				);
				assert_eq!(data.base_writes, writes.base);
				assert_eq!(
					data.component_writes.iter().map(|c| c.slope).collect::<Vec<_>>(),
					writes.slopes.iter().copied().filter(|s| *s != 0).collect::<Vec<_>>()
				);
				assert_eq!(data.base_recorded_proof_size, recorded.base);
				assert_eq!(
					data.component_recorded_proof_size.iter().map(|c| c.slope).collect::<Vec<_>>(),
					recorded.slopes.iter().copied().filter(|s| *s != 0).collect::<Vec<_>>()
				);
			}
		}
	}

	/// The number of child hashes needed to prove `k` keys, for known values.
	#[test]
	fn trie_proof_hashes_works() {
		// A single read is the previous per-read overhead of 15 hashes per trie level.
		for depth in 0..=8 {
			assert_eq!(trie_proof_hashes(1, depth), u64::from(15 * depth));
		}
		assert_eq!(trie_proof_hashes(0, 5), 0);
		// Reads share the upper nodes: 134 hashes for 2 keys and 18944 for 512 keys, against 150
		// and 38400 for independent reads. Proofs of random keys in real tries with `2^20` entries
		// stayed within these bounds.
		assert_eq!(trie_proof_hashes(2, 5), 134);
		assert_eq!(trie_proof_hashes(512, 5), 18944);
		assert_eq!(trie_proof_hashes(1000, 5), 33096);
		// All 16 children of a single node are visited: nothing to include.
		assert_eq!(trie_proof_hashes(16, 1), 0);
	}

	/// The lines bound the proof for any number of reads, are exact for a single read and never
	/// exceed the previous per-read overhead at the largest number of reads.
	#[test]
	fn shared_reads_line_works() {
		assert_eq!(shared_reads_line(0, 5), (0, 0));
		assert_eq!(shared_reads_line(7, 0), (0, 0));
		assert_eq!(shared_reads_line(1, 5), (16, 59));
		assert_eq!(shared_reads_line(16, 5), (16, 59));
		assert_eq!(shared_reads_line(17, 5), (256, 44));
		// The constant is limited, so `4096 + 29 * k` is not used.
		assert_eq!(shared_reads_line(1000, 5), (256, 44));
		// A single node: its 15 hashes cover any number of reads.
		assert_eq!(shared_reads_line(1, 1), (15, 0));
		assert_eq!(shared_reads_line(9, 1), (15, 0));
		// Two levels: at most 240 hashes, however many keys.
		assert_eq!(shared_reads_line(2, 2), (16, 14));
		assert_eq!(shared_reads_line(17, 2), (240, 0));

		for depth in 1..=5u32 {
			for max_k in [1u64, 2, 15, 16, 17, 100, 255, 256, 257, 1000, 4096, 5000] {
				let (base, slope) = shared_reads_line(max_k, depth);
				assert!(base <= MAX_SHARED_READS_BASE);
				let line = |k: u64| base + slope * k;
				assert!(line(max_k) <= u64::from(15 * depth) * max_k, "{depth} {max_k}");
				let keys = 16u64.pow(depth).min(5000);
				for k in 1..=keys {
					assert!(line(k) >= trie_proof_hashes(k, depth), "{depth} {max_k} {k}");
				}
			}
			assert_eq!(
				shared_reads_line(1, depth).0 + shared_reads_line(1, depth).1,
				15 * depth as u64
			);
		}
	}

	/// Many reads from a large map share trie nodes. The overhead is charged with the lowest line
	/// for the largest number of reads, also in the samples with fewer reads.
	#[test]
	fn pov_accounting_bulk_reads_share_trie_nodes() {
		use accounting::*;
		let storage_info = [info(b"bulk", None, Some(100))];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|v| (0, vec![(b"bulk", 128 * v)])),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				0,
			);
			// Up to 512 reads from a map with 5 trie levels: `256 + 44 * reads` hashes, against
			// `75 * reads` independently.
			assert_eq!(
				proof(&data),
				expect(33 * 256, &[("s", 128 * (100 + 33 * 44))]),
				"{analysis:?}"
			);
		}
	}

	/// Keys of unknown prefixes, such as child trie keys, are charged per read with their own
	/// additional trie layers, while known prefixes share them.
	#[test]
	fn pov_accounting_unknown_prefixes_share_nothing() {
		use accounting::*;
		let storage_info = [info(b"a", Some(16), Some(100)), info(b"b", Some(16), Some(100))];
		for analysis in &ALL_ANALYSES {
			let data = analyze(
				sweep(|_| (1000, vec![(b"a", 1), (b"b", 1), (b"unknown1", 3), (b"unknown2", 1)])),
				&storage_info,
				&[],
				PovEstimationMode::MaxEncodedLen,
				analysis,
				2,
			);
			// `a`, `b`: OV16 + 100 each, sharing `16 + 14 * 2` hashes of additional trie layers.
			// The unknown prefixes rely on the recorded proof, with `OV_DEFAULT` per read and
			// `2 * 15` hashes of additional trie layers each.
			let known = 2 * (OV16 + 100) + 33 * (16 + 14 * 2);
			let unknown = 4 * OV_DEFAULT + 2 * 33 * 2 * 15;
			assert_eq!(proof(&data), expect(known + 1000 + unknown, &[]), "{analysis:?}");
		}
	}

	#[test]
	fn map_results_works() {
		let mapped_results = map_results(
			&[
				test_data(b"first", b"first", BenchmarkParameter::a, 10, 3),
				test_data(b"first", b"second", BenchmarkParameter::b, 9, 2),
				test_data(b"second", b"first", BenchmarkParameter::c, 3, 4),
				test_data(b"bounded", b"bounded", BenchmarkParameter::d, 4, 6),
			],
			&test_storage_info(),
			&Default::default(),
			Default::default(),
			PovEstimationMode::MaxEncodedLen,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();

		let first_benchmark = &mapped_results
			.get(&("first_pallet".to_string(), "instance".to_string()))
			.unwrap()[0];
		assert_eq!(first_benchmark.name, "first_benchmark");
		check_data(first_benchmark, "a", 10, 3);

		let second_benchmark = &mapped_results
			.get(&("first_pallet".to_string(), "instance".to_string()))
			.unwrap()[1];
		assert_eq!(second_benchmark.name, "second_benchmark");
		check_data(second_benchmark, "b", 9, 2);

		let second_pallet_benchmark = &mapped_results
			.get(&("second_pallet".to_string(), "instance".to_string()))
			.unwrap()[0];
		assert_eq!(second_pallet_benchmark.name, "first_benchmark");
		check_data(second_pallet_benchmark, "c", 3, 4);

		let bounded_pallet_benchmark = &mapped_results
			.get(&("bounded_pallet".to_string(), "instance".to_string()))
			.unwrap()[0];
		assert_eq!(bounded_pallet_benchmark.name, "bounded_benchmark");
		check_data(bounded_pallet_benchmark, "d", 4, 6);
		// `4 + 6 * d` reads, up to 28, of 32 bytes from a map with 5 trie levels. For 28 reads, the
		// lowest line bounding the shared trie overhead is `256 + 44 * reads` hashes of 33 bytes:
		// 33 * 256 + (32 + 33 * 44) * 4 = 14384, and (32 + 33 * 44) * 6 = 8904.
		assert_eq!(bounded_pallet_benchmark.base_calculated_proof_size, 14384);
		assert_eq!(
			bounded_pallet_benchmark.component_calculated_proof_size,
			vec![ComponentSlope { name: "d".into(), slope: 8904, error: 0 }]
		);
	}

	#[test]
	fn additional_trie_layers_work() {
		let mapped_results = map_results(
			&[test_data(b"first", b"first", BenchmarkParameter::a, 10, 3)],
			&test_storage_info(),
			&Default::default(),
			Default::default(),
			PovEstimationMode::MaxEncodedLen,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			2,
		)
		.unwrap();
		let with_layer = &mapped_results
			.get(&("first_pallet".to_string(), "instance".to_string()))
			.unwrap()[0];
		let mapped_results = map_results(
			&[test_data(b"first", b"first", BenchmarkParameter::a, 10, 3)],
			&test_storage_info(),
			&Default::default(),
			Default::default(),
			PovEstimationMode::MaxEncodedLen,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();
		let without_layer = &mapped_results
			.get(&("first_pallet".to_string(), "instance".to_string()))
			.unwrap()[0];

		assert_eq!(
			without_layer.base_calculated_proof_size + 2 * 15 * 33,
			with_layer.base_calculated_proof_size
		);
		// The additional trie layers ONLY affect the base weight, not the components.
		assert_eq!(
			without_layer.component_calculated_proof_size,
			with_layer.component_calculated_proof_size
		);
	}

	#[test]
	fn template_works() {
		let all_results = map_results(
			&[
				test_data(b"first", b"first", BenchmarkParameter::a, 10, 3),
				test_data(b"first", b"second", BenchmarkParameter::b, 9, 2),
				test_data(b"second", b"first", BenchmarkParameter::c, 3, 4),
			],
			&test_storage_info(),
			&Default::default(),
			Default::default(),
			PovEstimationMode::MaxEncodedLen,
			&AnalysisChoice::default(),
			&AnalysisChoice::MedianSlopes,
			1_000_000,
			0,
		)
		.unwrap();

		// New Handlebars instance with helpers.
		let mut handlebars = handlebars::Handlebars::new();
		handlebars.register_helper("underscore", Box::new(UnderscoreHelper));
		handlebars.register_helper("join", Box::new(JoinHelper));
		// Don't HTML escape any characters.
		handlebars.register_escape_fn(|s| -> String { s.to_string() });

		for ((_pallet, _instance), results) in all_results.iter() {
			let hbs_data = TemplateData { benchmarks: results.clone(), ..Default::default() };

			let output = handlebars.render_template(&TEMPLATE, &hbs_data);
			assert!(output.is_ok());
			println!("{:?}", output);
		}
	}

	#[test]
	fn easy_log_16_works() {
		assert_eq!(easy_log_16(0), 0);
		assert_eq!(easy_log_16(1), 1);
		assert_eq!(easy_log_16(16), 1);
		assert_eq!(easy_log_16(17), 2);
		assert_eq!(easy_log_16(16u32.pow(2)), 2);
		assert_eq!(easy_log_16(16u32.pow(2) + 1), 3);
		assert_eq!(easy_log_16(16u32.pow(3)), 3);
		assert_eq!(easy_log_16(16u32.pow(3) + 1), 4);
		assert_eq!(easy_log_16(16u32.pow(4)), 4);
		assert_eq!(easy_log_16(16u32.pow(4) + 1), 5);
		assert_eq!(easy_log_16(16u32.pow(5)), 5);
		assert_eq!(easy_log_16(16u32.pow(5) + 1), 6);
		assert_eq!(easy_log_16(16u32.pow(6)), 6);
		assert_eq!(easy_log_16(16u32.pow(6) + 1), 7);
		assert_eq!(easy_log_16(16u32.pow(7)), 7);
		assert_eq!(easy_log_16(16u32.pow(7) + 1), 8);
		assert_eq!(easy_log_16(u32::MAX), 8);
	}
}
