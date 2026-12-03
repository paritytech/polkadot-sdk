// This file is part of Cumulus.
// SPDX-License-Identifier: Apache-2.0

//! The refine gas parachain transactions cost on JAM, measured offline and in memory.
//!
//! Builds two parachain blocks on the same parent the way the JAM collator builds them, one
//! without transactions and one full of signed `transfer_keep_alive`s, then runs
//! `jam_validate_block` on each PoV the way the Parachain Service's refine runs it and reports the
//! gas of the inner PVM next to the weight and PoV size the relay chain budgets the block with. See
//! the README for how to build the inputs.

mod block;
mod jam_state;
mod profile;
mod refine;

use clap::Parser;
use codec::Encode;
use frame_support::{dispatch::DispatchClass, weights::Weight};
use parachain_template_runtime::configs::RuntimeBlockWeights;
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(about)]
struct Cli {
	/// The parachain runtime: `parachain-template-runtime` built for PolkaVM with `--cfg jam`.
	#[arg(long)]
	runtime: PathBuf,
	/// Transactions in the measured block. Without it the block takes transfers until the runtime
	/// rejects one for exhausting the block's weight or length.
	#[arg(long)]
	transactions: Option<u32>,
	/// Attribute the refine gas instruction by instruction and write the result under this
	/// directory (per function, per call stack, per program counter).
	#[arg(long)]
	profile: Option<PathBuf>,
}

fn main() -> ExitCode {
	match run(Cli::parse()) {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			eprintln!("error: {error}");
			ExitCode::FAILURE
		},
	}
}

fn run(cli: Cli) -> Result<(), String> {
	// Block building runs the runtime through the node's executor. The interpreter needs no
	// userfaultfd. The refine run below uses its own polkavm and is not affected by these.
	for (key, value) in [("POLKAVM_BACKEND", "interpreter"), ("POLKAVM_ALLOW_INSECURE", "1")] {
		if std::env::var_os(key).is_none() {
			std::env::set_var(key, value);
		}
	}
	let read = |path: &PathBuf| {
		std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))
	};
	let runtime = read(&cli.runtime)?;
	let pvf = refine::Pvf::parse(&runtime)?;

	let mut chain = block::Chain::new(&runtime)?;
	// The measured blocks build on block 1, so neither of them pays for being the first block.
	let first = chain.build(Some(0))?;
	chain.import(first)?;
	let empty = chain.build(Some(0))?;
	let full = chain.build(cli.transactions)?;

	let empty_gas = measure(&pvf, &empty, cli.profile.as_deref().map(|_| "empty"))?;
	let full_gas = measure(&pvf, &full, cli.profile.as_deref().map(|_| "full"))?;
	if full.transactions > 0 {
		compare(&empty, empty_gas, &full, full_gas);
	}
	Ok(())
}

/// Clock of the Gray Paper's reference hardware in gas per nanosecond (4.7 GHz).
const GAS_PER_NANOSECOND: f64 = 4.7;
/// The Gray Paper's maximum work-package bundle size `W_B`.
const MAX_BUNDLE_SIZE: u64 = 13_904_950;

/// Print what one transaction costs on the relay chain (weight, PoV) and on JAM (refine gas,
/// bundle size), and how many fit into a block on each.
fn compare(empty: &block::BuiltBlock, empty_gas: i64, full: &block::BuiltBlock, full_gas: i64) {
	let n = u64::from(full.transactions);
	let gas = (full_gas - empty_gas) as u64 / n;
	let pov = (full.pov.len() - empty.pov.len()) as u64 / n;
	let (base, call, extensions) = block::transfer_weight();
	let benchmarked = base + call + extensions;
	let consumed = full.weight.saturating_sub(empty.weight);
	let consumed = Weight::from_parts(consumed.ref_time() / n, consumed.proof_size() / n);
	let normal = RuntimeBlockWeights::get()
		.get(DispatchClass::Normal)
		.max_total
		.expect("the template limits normal dispatches; qed");
	let max_pov = u64::from(cumulus_primitives_core::relay_chain::MAX_POV_SIZE);
	let percent = |part: u64, whole: u64| part as f64 * 100.0 / whole as f64;

	println!(
		"full block, normal class weight: ref time {} of {} ({:.1}%), proof size {} of {} bytes",
		nanos(full.weight.ref_time()),
		nanos(normal.ref_time()),
		percent(full.weight.ref_time(), normal.ref_time()),
		group(full.weight.proof_size() as i64),
		group(normal.proof_size() as i64),
	);
	println!(
		"full block refine: {} of the Gray Paper's {} gas ({:.1}%), {} on the reference hardware",
		group(full_gas),
		group(refine::GAS_LIMIT),
		percent(full_gas as u64, refine::GAS_LIMIT as u64),
		nanos((full_gas as f64 / GAS_PER_NANOSECOND * 1000.0) as u64),
	);
	println!(
		"per transaction, weight: benchmarked {} / {} bytes (base {}, call {}, extensions {}), after reclaim {} / {} bytes",
		nanos(benchmarked.ref_time()),
		group(benchmarked.proof_size() as i64),
		nanos(base.ref_time()),
		nanos(call.ref_time()),
		nanos(extensions.ref_time()),
		nanos(consumed.ref_time()),
		group(consumed.proof_size() as i64),
	);
	println!(
		"per transaction, refine: {} gas, {} on the reference hardware ({:.2}x the benchmarked ref time)",
		group(gas as i64),
		nanos((gas as f64 / GAS_PER_NANOSECOND * 1000.0) as u64),
		gas as f64 / GAS_PER_NANOSECOND * 1000.0 / benchmarked.ref_time() as f64,
	);
	println!("per transaction, PoV: {pov} bytes");
	println!(
		"transactions per block, relay chain: {} by ref time, {} by PoV ({} MiB)",
		group((normal.ref_time() / consumed.ref_time()) as i64),
		group(((max_pov - empty.pov.len() as u64) / pov) as i64),
		max_pov >> 20,
	);
	println!(
		"transactions per block, JAM: {} by refine gas, {} by bundle size ({} bytes)",
		group((refine::GAS_LIMIT - empty_gas) / gas as i64),
		group(((MAX_BUNDLE_SIZE - empty.pov.len() as u64) / pov) as i64),
		group(MAX_BUNDLE_SIZE as i64),
	);
}

/// A weight's ref time (picoseconds) as `12.345 ms`, `12.345 us` or `12 ns`.
fn nanos(picos: u64) -> String {
	match picos {
		p if p >= 1_000_000_000 => format!("{:.3} ms", p as f64 / 1e9),
		p if p >= 1_000_000 => format!("{:.3} us", p as f64 / 1e6),
		p => format!("{} ns", p / 1000),
	}
}

/// Refine `block` and check that the runtime validated it, returning the inner PVM's gas.
fn measure(
	pvf: &refine::Pvf,
	block: &block::BuiltBlock,
	profile: Option<&str>,
) -> Result<i64, String> {
	let what = format!("block #{} with {} transactions", block.number, block.transactions);
	let outcome = match profile {
		Some(label) => refine::run_profiled(pvf, &block.pov, &block.refine_context, label),
		None => refine::run(pvf, &block.pov, &block.refine_context),
	}
	.map_err(|error| format!("refine of {what} failed: {error}"))?;
	// The service stores a block's hash as its head and binds the parent through the hash of the
	// encoded parent hash.
	if outcome.head.as_deref() != Some(&block.hash.encode()[..]) {
		return Err(format!("refine of {what} declared head {:?}", outcome.head));
	}
	let parent_head_hash = parachain_service_core::blake2_256(&block.parent_hash.encode());
	if outcome.parent_head_hash != Some(parent_head_hash) {
		return Err(format!(
			"refine of {what} declared parent head hash {:?}",
			outcome.parent_head_hash
		));
	}
	println!(
		"{what}: {} gas (PoV {} bytes, {} host calls, {} upward messages)",
		group(outcome.gas),
		group(block.pov.len() as i64),
		outcome.host_calls,
		outcome.upward_messages,
	);
	Ok(outcome.gas)
}

/// `1234567` as `1,234,567`.
fn group(value: i64) -> String {
	let digits = value.unsigned_abs().to_string();
	let mut grouped = String::new();
	// A separator goes before every digit that has a multiple of three digits after it.
	let lead = digits.len() % 3;
	for (index, digit) in digits.chars().enumerate() {
		if index > 0 && index % 3 == lead {
			grouped.push(',');
		}
		grouped.push(digit);
	}
	if value < 0 {
		grouped.insert(0, '-');
	}
	grouped
}
