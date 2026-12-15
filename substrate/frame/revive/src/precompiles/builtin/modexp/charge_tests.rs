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
/// either way, so the tests below assert the ordering across moduli only where the per-bit term
/// dominates.
const TOP_EXP_BITS: u32 = 1024;

/// Exponent bits beyond the first at which the tests compare the charge with the benchmarks.
///
/// They cover both ends of the benchmarked range, byte boundaries and an exponent longer than
/// the benchmarks.
const EXPONENTS: [u32; 8] = [0, 1, 7, 8, 9, 500, TOP_EXP_BITS - 1, 4096];

/// Returns the modexp benchmarks of the test runtime for a modulus of the given parity.
///
/// Each entry is the modulus length in bytes, the `modexp_*` benchmark and the fixed part at that
/// length: the larger of `modexp_even_*` and `modexp_odd_*` when `mod_is_even`, `modexp_odd_*`
/// otherwise.
fn anchors(mod_is_even: bool) -> [(u32, fn(u32) -> Weight, fn() -> Weight); 5] {
	type W = <Test as Config>::WeightInfo;
	if mod_is_even {
		[
			(32, W::modexp_32, || W::modexp_even_32().max(W::modexp_odd_32())),
			(128, W::modexp_128, || W::modexp_even_128().max(W::modexp_odd_128())),
			(256, W::modexp_256, || W::modexp_even_256().max(W::modexp_odd_256())),
			(512, W::modexp_512, || W::modexp_even_512().max(W::modexp_odd_512())),
			(1024, W::modexp_1024, || W::modexp_even_1024().max(W::modexp_odd_1024())),
		]
	} else {
		[
			(32, W::modexp_32, W::modexp_odd_32),
			(128, W::modexp_128, W::modexp_odd_128),
			(256, W::modexp_256, W::modexp_odd_256),
			(512, W::modexp_512, W::modexp_odd_512),
			(1024, W::modexp_1024, W::modexp_odd_1024),
		]
	}
}

/// Returns the weight at a benchmarked length for `e` exponent bits beyond the first.
///
/// This is the `fixed` benchmark plus the `line` benchmark at `e` minus `line` at zero.
fn at_anchor(line: fn(u32) -> Weight, fixed: fn() -> Weight, e: u32) -> Weight {
	fixed().saturating_add(line(e).saturating_sub(line(0)))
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

/// Returns the part of [`weight`] above its value for a one-bit exponent.
fn per_bit(exp_bits: u32, mod_len: u32, mod_is_even: bool) -> Weight {
	weight(exp_bits, mod_len, mod_is_even).saturating_sub(weight(1, mod_len, mod_is_even))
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
	for (mod_len, ..) in anchors(false) {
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
fn one_bit_exponent_is_charged_the_fixed_benchmark() {
	for mod_is_even in [false, true] {
		for (mod_len, _, fixed) in anchors(mod_is_even) {
			let modulus = modulus(mod_len.try_into().unwrap(), mod_is_even);
			assert_eq!(weight(1, mod_len, mod_is_even), fixed(), "{mod_len} {mod_is_even}");
			assert_eq!(charged(input(&[2], &[0x01], &modulus)), fixed(), "{mod_len} {mod_is_even}");
		}
	}
}

#[test]
fn per_bit_part_is_the_line_benchmark_above_its_value_at_zero() {
	for mod_is_even in [false, true] {
		for (mod_len, line, _) in anchors(mod_is_even) {
			for e in EXPONENTS {
				assert_eq!(
					per_bit(e + 1, mod_len, mod_is_even),
					line(e).saturating_sub(line(0)),
					"mod_len={mod_len} even={mod_is_even} e={e}",
				);
			}
		}
	}
}

#[test]
fn weight_is_the_fixed_benchmark_plus_the_per_bit_part_at_each_anchor() {
	for mod_is_even in [false, true] {
		for (mod_len, line, fixed) in anchors(mod_is_even) {
			for e in EXPONENTS {
				assert_eq!(
					weight(e + 1, mod_len, mod_is_even),
					at_anchor(line, fixed, e),
					"mod_len={mod_len} even={mod_is_even} e={e}",
				);
			}
		}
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
fn parity_changes_only_the_fixed_part() {
	for mod_len in 0..=4096 {
		for exp_bits in [0, 2, 9, 64, TOP_EXP_BITS, 8192] {
			assert_eq!(
				per_bit(exp_bits, mod_len, true),
				per_bit(exp_bits, mod_len, false),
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
	for mod_is_even in [false, true] {
		let (_, line, fixed) = anchors(mod_is_even)[0];
		for mod_len in 0..=32 {
			for e in [0, 1, TOP_EXP_BITS - 1] {
				assert_eq!(
					weight(e + 1, mod_len, mod_is_even),
					at_anchor(line, fixed, e),
					"mod_len={mod_len} even={mod_is_even} e={e}",
				);
			}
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

/// Tests the exact interpolation at one length strictly inside each interval between anchors.
///
/// The expected fixed part interpolates the per-anchor fixed value, which for an even modulus is
/// already the larger of the two benchmarks. Taking the larger value after interpolating gives a
/// different weight in an interval where the order of the two benchmarks flips.
#[test]
fn modulus_between_anchors_is_interpolated_in_words() {
	for mod_is_even in [false, true] {
		for (window, mod_len) in anchors(mod_is_even).windows(2).zip([77u32, 200, 400, 800]) {
			let ((lo_len, lo_line, lo_fixed), (hi_len, hi_line, hi_fixed)) = (window[0], window[1]);
			let (lo, hi, at) =
				(u64::from(lo_len / 8), u64::from(hi_len / 8), u64::from(mod_len.div_ceil(8)));
			assert!(lo < at && at < hi, "mod_len={mod_len}");
			let lerp = |lo_weight: Weight, hi_weight: Weight| {
				let span = hi_weight.saturating_sub(lo_weight);
				lo_weight.saturating_add(Weight::from_parts(
					span.ref_time() * (at - lo) / (hi - lo),
					span.proof_size() * (at - lo) / (hi - lo),
				))
			};
			for e in [0, 8, TOP_EXP_BITS - 1] {
				let per_bit =
					lerp(lo_line(e), hi_line(e)).saturating_sub(lerp(lo_line(0), hi_line(0)));
				assert_eq!(
					weight(e + 1, mod_len, mod_is_even),
					lerp(lo_fixed(), hi_fixed()).saturating_add(per_bit),
					"mod_len={mod_len} even={mod_is_even} e={e}",
				);
			}
		}
	}
}

#[test]
fn weight_lies_between_the_neighbouring_anchors() {
	let e = TOP_EXP_BITS - 1;
	for mod_is_even in [false, true] {
		let [_, (_, line_128, fixed_128), (_, line_256, fixed_256), ..] = anchors(mod_is_even);
		for mod_len in 129..256 {
			let charge = weight(TOP_EXP_BITS, mod_len, mod_is_even);
			assert!(
				charge.all_gte(at_anchor(line_128, fixed_128, e)) &&
					charge.all_lte(at_anchor(line_256, fixed_256, e)),
				"mod_len={mod_len} even={mod_is_even}",
			);
		}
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
	for mod_is_even in [false, true] {
		let (_, line, fixed) = anchors(mod_is_even)[4];
		for (mod_len, factor) in [(1025, 2u64), (2048, 2), (2049, 3), (4096, 4)] {
			let scale = factor * factor;
			for e in [0, TOP_EXP_BITS - 1] {
				let per_bit =
					line(e).saturating_mul(scale).saturating_sub(line(0).saturating_mul(scale));
				assert_eq!(
					weight(e + 1, mod_len, mod_is_even),
					fixed().saturating_mul(scale).saturating_add(per_bit),
					"mod_len={mod_len} even={mod_is_even} e={e}",
				);
			}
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
	let (_, line, fixed) = anchors(false)[0];
	assert_eq!(charged, at_anchor(line, fixed, 31));
	assert!(!charged.is_zero());
}

/// Tests that the parity of the modulus value selects the fixed part of the charge.
///
/// The `assert_ne!` needs `modexp_even_1024` strictly above `modexp_odd_1024`. The weights
/// satisfy it because the even 1024-byte benchmark input also computes an inverse modulo a power
/// of two of nearly the full modulus length.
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
