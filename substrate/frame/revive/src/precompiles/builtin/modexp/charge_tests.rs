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

/// Returns the modexp benchmarks of the test runtime: modulus length in bytes, odd and even.
fn anchors() -> [(u32, fn(u32) -> Weight, fn(u32) -> Weight); 5] {
	type W = <Test as Config>::WeightInfo;
	[
		(32, W::modexp_odd_32, W::modexp_even_32),
		(128, W::modexp_odd_128, W::modexp_even_128),
		(256, W::modexp_odd_256, W::modexp_even_256),
		(512, W::modexp_odd_512, W::modexp_even_512),
		(1024, W::modexp_odd_1024, W::modexp_even_1024),
	]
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
	let even = modulus(64, true);

	let mut exponent = [0u8; 32];
	exponent[31] = 0x01;
	assert_eq!(charged(input(&[2], &exponent, &even)), weight(1, 64, true));
	assert_ne!(weight(1, 64, true), weight(256, 64, true));

	exponent[30] = 0x01;
	assert_eq!(charged(input(&[2], &exponent, &even)), weight(9, 64, true));

	assert_eq!(charged(input(&[2], &[0xff; 32], &even)), weight(256, 64, true));
}

#[test]
fn zero_exponent_is_charged_as_one_bit_or_limb() {
	let even = modulus(64, true);
	assert_eq!(weight(0, 64, true), weight(1, 64, true));
	assert_eq!(charged(input(&[2], &[0; 32], &even)), weight(1, 64, true));
	assert_eq!(charged(input(&[2], &[], &even)), weight(1, 64, true));

	let odd = modulus(64, false);
	assert_eq!(weight(0, 64, false), weight(32, 64, false));
	assert_eq!(charged(input(&[2], &[0; 32], &odd)), weight(32, 64, false));
	assert_eq!(charged(input(&[2], &[], &odd)), weight(32, 64, false));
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
	assert_eq!(charged, <Test as Config>::WeightInfo::modexp_odd_32(0));
	assert!(!charged.is_zero());
}

#[test]
fn parity_comes_from_the_modulus_value() {
	assert_eq!(charged(input(&[2], &[3], &modulus(64, true))), weight(2, 64, true));
	assert_eq!(charged(input(&[2], &[3], &modulus(64, false))), weight(2, 64, false));
	assert_ne!(weight(2, 64, true), weight(2, 64, false));
}

#[test]
fn zero_modulus_value_is_charged_as_even() {
	assert_eq!(charged(input(&[2], &[3], &[0; 64])), weight(2, 64, true));
}

/// Exponent bits at the top of the benchmarked range: 32 limbs for an odd modulus, 1024 bits for
/// an even one.
///
/// The benchmark intercepts of neighbouring moduli are close and a benchmark run can order them
/// either way, so the tests below assert the ordering across moduli, and the equality at the
/// benchmarked lengths that depends on it, only where the per-limb or per-bit term dominates.
const TOP_EXP_BITS: u32 = 1024;

#[test]
fn weight_is_the_benchmark_at_each_anchor() {
	for (mod_len, odd, even) in anchors() {
		assert_eq!(weight(TOP_EXP_BITS, mod_len, false), odd(31), "mod_len={mod_len}");
		assert_eq!(weight(TOP_EXP_BITS, mod_len, true), even(1023), "mod_len={mod_len}");
	}
}

#[test]
fn modulus_up_to_32_bytes_pays_the_32_byte_benchmark() {
	let (_, odd, even) = anchors()[0];
	for mod_len in 0..=32 {
		assert_eq!(weight(64, mod_len, false), odd(1), "mod_len={mod_len}");
		assert_eq!(weight(64, mod_len, true), even(63), "mod_len={mod_len}");
	}
	assert!(weight(TOP_EXP_BITS, 33, false).ref_time() > odd(31).ref_time());
	assert!(weight(TOP_EXP_BITS, 33, true).ref_time() > even(1023).ref_time());
}

#[test]
fn modulus_between_anchors_is_interpolated_in_limbs() {
	let [(_, odd_32, even_32), (_, odd_128, even_128), ..] = anchors();
	for (mod_is_even, w32, w128) in
		[(false, odd_32(31), odd_128(31)), (true, even_32(1023), even_128(1023))]
	{
		let ref_time = w32.ref_time() + (w128.ref_time() - w32.ref_time()) * (20 - 8) / (32 - 8);
		let proof_size =
			w32.proof_size() + (w128.proof_size() - w32.proof_size()) * (20 - 8) / (32 - 8);
		assert_eq!(
			weight(TOP_EXP_BITS, 80, mod_is_even),
			Weight::from_parts(ref_time, proof_size),
			"even={mod_is_even}",
		);
	}
}

#[test]
fn weight_lies_between_the_neighbouring_anchors() {
	let [_, (_, odd_128, even_128), (_, odd_256, even_256), ..] = anchors();
	for mod_len in 129..256 {
		let odd = weight(TOP_EXP_BITS, mod_len, false);
		assert!(odd.all_gte(odd_128(31)) && odd.all_lte(odd_256(31)), "mod_len={mod_len}");
		let even = weight(TOP_EXP_BITS, mod_len, true);
		assert!(even.all_gte(even_128(1023)) && even.all_lte(even_256(1023)), "mod_len={mod_len}");
	}
}

#[test]
fn weight_is_monotonic() {
	for mod_is_even in [false, true] {
		for exp_bits in [TOP_EXP_BITS, 8192] {
			let mut previous = Weight::zero();
			for mod_len in 0..=1024 {
				let current = weight(exp_bits, mod_len, mod_is_even);
				assert!(current.all_gte(previous), "mod_len={mod_len} even={mod_is_even}");
				previous = current;
			}
		}
		for mod_len in [0, 33, 100, 1024] {
			let mut previous = Weight::zero();
			for exp_bits in 0..=8192 {
				let current = weight(exp_bits, mod_len, mod_is_even);
				assert!(current.all_gte(previous), "exp_bits={exp_bits} mod_len={mod_len}");
				previous = current;
			}
		}
	}
}
