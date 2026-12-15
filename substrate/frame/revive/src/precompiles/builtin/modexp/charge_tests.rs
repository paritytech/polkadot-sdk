// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Tests for the inputs and the weight of the modexp charge.

use super::*;
use crate::{
	call_builder::CallSetup,
	metering::Token,
	tests::{ExtBuilder, Test},
	weights::WeightInfo,
};
use frame_support::weights::Weight;
use num_traits::Zero;

/// Exponent bits at the top of the benchmarked range.
///
/// The fixed parts of neighbouring benchmarks are close and a benchmark run can order them
/// either way, so the tests below assert the ordering across moduli, and the equality at the
/// benchmarked lengths that depends on it, only where the per-bit term dominates.
const TOP_EXP_BITS: u32 = 1024;

/// Returns the modexp benchmarks of the test runtime.
///
/// Each entry is the modulus length in bytes, the `modexp_*` benchmark and the `modexp_even_*`
/// benchmark of that length.
fn anchors() -> [(u32, fn(u32) -> Weight, fn() -> Weight); 5] {
	type W = <Test as Config>::WeightInfo;
	[
		(32, W::modexp_32, W::modexp_even_32),
		(128, W::modexp_128, W::modexp_even_128),
		(256, W::modexp_256, W::modexp_even_256),
		(512, W::modexp_512, W::modexp_even_512),
		(1024, W::modexp_1024, W::modexp_even_1024),
	]
}

/// Returns the even-modulus weight at a benchmarked length for `e` exponent bits beyond the
/// first: the `modexp_*` weight plus the amount by which `modexp_even_*` exceeds it at a one-bit
/// exponent.
fn even_at_anchor(line: fn(u32) -> Weight, even: fn() -> Weight, e: u32) -> Weight {
	line(e).saturating_add(even().saturating_sub(line(0)))
}

/// Returns the precompile input for `base`, `exponent` and `modulus`.
fn input(base: &[u8], exponent: &[u8], modulus: &[u8]) -> Vec<u8> {
	[base.len(), exponent.len(), modulus.len()]
		.into_iter()
		.flat_map(|len| sp_core::U256::from(len).to_big_endian())
		.chain(base.iter().chain(exponent).chain(modulus).copied())
		.collect()
}

/// Returns a modulus of `len` bytes of `0xff`, with the last byte `0xfe` when `even`.
fn modulus(len: usize, even: bool) -> Vec<u8> {
	let mut modulus = vec![0xff; len];
	if let Some(last) = modulus.last_mut().filter(|_| even) {
		*last = 0xfe;
	}
	modulus
}

/// Returns the weight charged by calling the precompile with `input`.
fn charged(input: Vec<u8>) -> Weight {
	ExtBuilder::default().build().execute_with(|| {
		let mut call_setup = CallSetup::<Test>::default();
		let (mut ext, _) = call_setup.ext();

		let before = ext.frame_meter().weight_consumed();
		<Modexp<Test>>::call(&<Modexp<Test>>::MATCHER.base_address(), input, &mut ext).unwrap();
		ext.frame_meter().weight_consumed() - before
	})
}

/// Returns the weight of [`RuntimeCosts::Modexp`] with these inputs.
fn weight(exp_bits: u32, mod_len: u32, mod_is_even: bool) -> Weight {
	Token::<Test>::weight(&RuntimeCosts::Modexp { exp_bits, mod_len, mod_is_even })
}

#[test]
fn exponent_bits_are_the_bit_length_of_the_value() {
	for even in [false, true] {
		let modulus = modulus(64, even);

		let mut exponent = [0u8; 32];
		exponent[31] = 0x01;
		assert_eq!(charged(input(&[2], &exponent, &modulus)), weight(1, 64, even));
		assert_ne!(weight(1, 64, even), weight(256, 64, even));

		exponent[30] = 0x01;
		assert_eq!(charged(input(&[2], &exponent, &modulus)), weight(9, 64, even));

		assert_eq!(charged(input(&[2], &[0xff; 32], &modulus)), weight(256, 64, even));
	}
}

#[test]
fn zero_exponent_is_charged_as_one_bit() {
	for even in [false, true] {
		let modulus = modulus(64, even);
		assert_eq!(weight(0, 64, even), weight(1, 64, even));
		assert_eq!(charged(input(&[2], &[0; 32], &modulus)), weight(1, 64, even));
		assert_eq!(charged(input(&[2], &[], &modulus)), weight(1, 64, even));
	}
}

#[test]
fn exponents_of_one_bit_length_charge_the_same() {
	for even in [false, true] {
		let modulus = modulus(64, even);
		for (low, high, exp_bits) in
			[([0x00, 0x80], [0x00, 0xff], 8), ([0x01, 0x00], [0x01, 0xff], 9)]
		{
			assert_eq!(charged(input(&[2], &low, &modulus)), weight(exp_bits, 64, even));
			assert_eq!(charged(input(&[2], &high, &modulus)), weight(exp_bits, 64, even));
		}
	}
}

#[test]
fn one_more_exponent_bit_charges_more() {
	for (mod_len, ..) in anchors() {
		for even in [false, true] {
			for exp_bits in [1, 8, 9, 1023, 1024, 8191] {
				assert!(
					weight(exp_bits + 1, mod_len, even).ref_time() >
						weight(exp_bits, mod_len, even).ref_time(),
					"exp_bits={exp_bits} mod_len={mod_len} even={even}",
				);
			}
		}
	}
}

#[test]
fn weight_is_the_benchmark_at_each_anchor() {
	for (mod_len, line, _) in anchors() {
		assert_eq!(weight(TOP_EXP_BITS, mod_len, false), line(TOP_EXP_BITS - 1), "{mod_len}");
	}
	let (_, line_32, _) = anchors()[0];
	for e in [0, 1, 7, 8, 500, 1023, 4096] {
		assert_eq!(weight(e + 1, 32, false), line_32(e), "e={e}");
	}
}

#[test]
fn even_modulus_adds_the_even_fixed_cost() {
	for (mod_len, line, even) in anchors() {
		for e in [0, TOP_EXP_BITS - 1] {
			assert_eq!(
				weight(e + 1, mod_len, true),
				even_at_anchor(line, even, e),
				"mod_len={mod_len} e={e}",
			);
		}
	}
	let (_, line_32, even_32) = anchors()[0];
	for e in [1, 7, 8, 500, 4096] {
		assert_eq!(weight(e + 1, 32, true), even_at_anchor(line_32, even_32, e), "e={e}");
	}
}

#[test]
fn even_modulus_never_charges_less_than_odd() {
	for mod_len in 0..=4096 {
		for exp_bits in [0, 1, 2, 64, TOP_EXP_BITS, 8192] {
			assert!(
				weight(exp_bits, mod_len, true).all_gte(weight(exp_bits, mod_len, false)),
				"exp_bits={exp_bits} mod_len={mod_len}",
			);
		}
	}
}

#[test]
fn modulus_lengths_inside_one_word_charge_the_same() {
	for mod_is_even in [false, true] {
		for word in 0..4096 / 8 {
			let word_start = word * 8;
			let whole = weight(TOP_EXP_BITS, word_start + 8, mod_is_even);
			for mod_len in word_start + 1..word_start + 8 {
				assert_eq!(
					weight(TOP_EXP_BITS, mod_len, mod_is_even),
					whole,
					"mod_len={mod_len} even={mod_is_even}",
				);
			}
		}
	}
}

#[test]
fn modulus_up_to_32_bytes_pays_the_32_byte_benchmark() {
	let (_, line, even) = anchors()[0];
	for mod_len in 0..=32 {
		for e in [0, 1, TOP_EXP_BITS - 1] {
			assert_eq!(weight(e + 1, mod_len, false), line(e), "mod_len={mod_len} e={e}");
			assert_eq!(
				weight(e + 1, mod_len, true),
				even_at_anchor(line, even, e),
				"mod_len={mod_len} e={e}",
			);
		}
	}
	for mod_is_even in [false, true] {
		assert!(
			weight(TOP_EXP_BITS, 33, mod_is_even).ref_time() >
				weight(TOP_EXP_BITS, 32, mod_is_even).ref_time(),
			"even={mod_is_even}",
		);
	}
}

#[test]
fn modulus_between_anchors_is_interpolated_in_words() {
	let [(_, line_32, even_32), (_, line_128, even_128), ..] = anchors();
	let (lo, hi, at) = (4u64, 16u64, u64::from(77u32.div_ceil(8)));
	let lerp = |w32: Weight, w128: Weight| {
		let span = w128.saturating_sub(w32);
		w32.saturating_add(Weight::from_parts(
			span.ref_time() * (at - lo) / (hi - lo),
			span.proof_size() * (at - lo) / (hi - lo),
		))
	};
	let e = TOP_EXP_BITS - 1;
	let odd = lerp(line_32(e), line_128(e));
	assert_eq!(weight(TOP_EXP_BITS, 77, false), odd);
	let even_fixed = lerp(even_32(), even_128()).saturating_sub(lerp(line_32(0), line_128(0)));
	assert_eq!(weight(TOP_EXP_BITS, 77, true), odd.saturating_add(even_fixed));
}

#[test]
fn weight_lies_between_the_neighbouring_anchors() {
	let [_, (_, line_128, even_128), (_, line_256, even_256), ..] = anchors();
	let e = TOP_EXP_BITS - 1;
	for mod_len in 129..256 {
		let odd = weight(TOP_EXP_BITS, mod_len, false);
		assert!(odd.all_gte(line_128(e)) && odd.all_lte(line_256(e)), "mod_len={mod_len}");
		let even = weight(TOP_EXP_BITS, mod_len, true);
		assert!(
			even.all_gte(even_at_anchor(line_128, even_128, e)) &&
				even.all_lte(even_at_anchor(line_256, even_256, e)),
			"mod_len={mod_len}",
		);
	}
}

#[test]
fn weight_is_monotonic() {
	for mod_is_even in [false, true] {
		for exp_bits in [TOP_EXP_BITS, 8192] {
			let mut previous = Weight::zero();
			for mod_len in 0..=4096 {
				let current = weight(exp_bits, mod_len, mod_is_even);
				assert!(current.all_gte(previous), "mod_len={mod_len} even={mod_is_even}");
				previous = current;
			}
		}
		for mod_len in [0, 33, 100, 1024, 2048] {
			let mut previous = Weight::zero();
			for exp_bits in 0..=8192 {
				let current = weight(exp_bits, mod_len, mod_is_even);
				assert!(current.all_gte(previous), "exp_bits={exp_bits} mod_len={mod_len}");
				previous = current;
			}
		}
	}
}

#[test]
fn modulus_above_1024_bytes_scales_the_1024_byte_benchmarks_quadratically() {
	let (_, line, even) = anchors()[4];
	for (mod_len, factor) in [(1025, 2u64), (2048, 2), (2049, 3), (4096, 4)] {
		let scale = factor * factor;
		for e in [0, TOP_EXP_BITS - 1] {
			let odd = line(e).saturating_mul(scale);
			assert_eq!(weight(e + 1, mod_len, false), odd, "mod_len={mod_len} e={e}");
			let even_fixed =
				even().saturating_mul(scale).saturating_sub(line(0).saturating_mul(scale));
			assert_eq!(
				weight(e + 1, mod_len, true),
				odd.saturating_add(even_fixed),
				"mod_len={mod_len} e={e}",
			);
		}
	}
}

#[test]
fn base_length_does_not_change_the_charge() {
	for even in [false, true] {
		let modulus = modulus(64, even);
		assert_eq!(
			charged(input(&[2], &[0xff; 4], &modulus)),
			charged(input(&[0xff; 1024], &[0xff; 4], &modulus)),
		);
	}
}

#[test]
fn empty_modulus_is_charged_as_odd() {
	let charged = charged(input(&[0xff; 32], &[0xff; 4], &[]));
	assert_eq!(charged, weight(32, 0, false));
	assert_eq!(charged, <Test as Config>::WeightInfo::modexp_32(31));
	assert!(!charged.is_zero());
}

#[test]
fn parity_comes_from_the_modulus_value() {
	assert_eq!(charged(input(&[2], &[3], &modulus(1024, true))), weight(2, 1024, true));
	assert_eq!(charged(input(&[2], &[3], &modulus(1024, false))), weight(2, 1024, false));
	assert_ne!(weight(2, 1024, true), weight(2, 1024, false));
}

#[test]
fn zero_modulus_value_is_charged_as_even() {
	assert_eq!(charged(input(&[2], &[3], &[0; 64])), weight(2, 64, true));
}
