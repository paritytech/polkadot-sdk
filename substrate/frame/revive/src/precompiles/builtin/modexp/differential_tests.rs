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

//! Tests that the precompile output matches `num_bigint::BigUint::modpow`.

use super::*;
use crate::{precompiles::tests::run_primitive, tests::Test};
use num_bigint::BigUint;
use num_traits::{One, Zero};
use proptest::{
	prelude::RngCore,
	test_runner::{RngAlgorithm, TestRng},
};

/// Modulus lengths in bytes that every edge case runs at.
const LENGTHS: [usize; 8] = [1, 8, 9, 31, 32, 33, 1023, 1024];

/// Returns the precompile input for `base`, `exponent` and `modulus`.
fn input(base: &[u8], exponent: &[u8], modulus: &[u8]) -> Vec<u8> {
	[base.len(), exponent.len(), modulus.len()]
		.into_iter()
		.flat_map(|len| U256::from(len).to_big_endian())
		.chain(base.iter().chain(exponent).chain(modulus).copied())
		.collect()
}

/// Returns the output computed with `num_bigint`.
///
/// An empty modulus returns empty output. Otherwise the output is `base ^ exponent % modulus`,
/// zero for a zero or one modulus, left-padded with zeros to the modulus length.
fn expected(base: &[u8], exponent: &[u8], modulus: &[u8]) -> Vec<u8> {
	if modulus.is_empty() {
		return Vec::new();
	}
	let modulus_value = BigUint::from_bytes_be(modulus);
	let result = if modulus_value <= BigUint::one() {
		BigUint::zero()
	} else {
		BigUint::from_bytes_be(base).modpow(&BigUint::from_bytes_be(exponent), &modulus_value)
	};
	let bytes = result.to_bytes_be();
	iter::repeat_n(0, modulus.len() - bytes.len()).chain(bytes).collect()
}

/// Asserts that the precompile returns the `num_bigint` output for these values.
fn assert_matches_num_bigint(base: &[u8], exponent: &[u8], modulus: &[u8]) {
	assert_eq!(
		run_primitive::<Modexp<Test>>(input(base, exponent, modulus)).unwrap(),
		expected(base, exponent, modulus),
		"base={base:02x?} exponent={exponent:02x?} modulus={modulus:02x?}",
	);
}

/// Returns `value` as `len` big-endian bytes.
fn to_bytes(value: &BigUint, len: usize) -> Vec<u8> {
	let bytes = value.to_bytes_be();
	iter::repeat_n(0, len - bytes.len()).chain(bytes).collect()
}

/// Returns `len` deterministic bytes with the first byte non-zero.
fn filled(rng: &mut TestRng, len: usize) -> Vec<u8> {
	let mut bytes = vec![0u8; len];
	rng.fill_bytes(&mut bytes);
	if let Some(first) = bytes.first_mut() {
		*first |= 0x80;
	}
	bytes
}

/// Returns a deterministic length between `low` and `high`, both included.
fn random_in(rng: &mut TestRng, low: usize, high: usize) -> usize {
	low + usize::try_from(rng.next_u32()).unwrap() % (high - low + 1)
}

/// Returns `words` as big-endian bytes, eight per word.
fn words_to_bytes(words: impl IntoIterator<Item = u64>) -> Vec<u8> {
	words.into_iter().flat_map(u64::to_be_bytes).collect()
}

/// Returns the moduli of `len` bytes that the edge cases run with.
///
/// Odd moduli, even moduli with a factor of 2, with a power-of-two factor of half the bits and of
/// all but two bits of the modulus, a power of two, a pseudo-random value, zero, one, and an odd
/// and an even value with a leading zero byte.
fn moduli(rng: &mut TestRng, len: usize) -> Vec<Vec<u8>> {
	let bits = 8 * len;
	let all_ones = |bits: usize| (BigUint::one() << bits) - 1u32;
	let mut moduli = vec![
		vec![0xff; len],
		to_bytes(&((BigUint::from(0xc0u32) << (bits - 8)) + 1u32), len),
		to_bytes(&(all_ones(bits - 1) << 1), len),
		to_bytes(&(all_ones(bits - bits / 2) << (bits / 2)), len),
		to_bytes(&(BigUint::from(3u32) << (bits - 2)), len),
		to_bytes(&(BigUint::one() << (bits - 1)), len),
		filled(rng, len),
		vec![0; len],
		to_bytes(&BigUint::one(), len),
	];
	for parity in [0, 1] {
		let mut with_leading_zero = filled(rng, len);
		with_leading_zero[0] = 0;
		if let Some(last) = with_leading_zero.last_mut() {
			*last = (*last & 0xfe) | parity;
		}
		moduli.push(with_leading_zero);
	}
	moduli
}

#[test]
fn edge_cases_match_num_bigint() {
	let mut rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
	for len in LENGTHS {
		let long_base = filled(&mut rng, (2 * len).min(1024));
		let mut base_with_leading_zeros = filled(&mut rng, len);
		base_with_leading_zeros[..len.div_ceil(2)].fill(0);
		let bases = [
			Vec::new(),
			vec![0; len],
			vec![2],
			filled(&mut rng, len),
			long_base,
			base_with_leading_zeros,
			vec![0xff; 1024],
		];
		let mut exponents = vec![
			Vec::new(),
			vec![0; 33],
			vec![0x01],
			vec![0x03],
			vec![0x00, 0x00, 0x00, 0x05],
			vec![0x01, 0x00, 0x01],
		];
		if len <= 33 {
			exponents.extend([vec![0xff; 64], filled(&mut rng, 1024), vec![0xff; 1024]]);
		}
		for modulus in moduli(&mut rng, len) {
			for base in &bases {
				for exponent in &exponents {
					assert_matches_num_bigint(base, exponent, &modulus);
				}
			}
		}
	}
	assert_matches_num_bigint(&[2], &[3], &[]);
	assert_matches_num_bigint(&[], &[], &[]);
}

#[test]
fn pseudo_random_inputs_match_num_bigint() {
	let mut rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
	for _ in 0..400 {
		let base_len = random_in(&mut rng, 0, 96);
		let exp_len = random_in(&mut rng, 0, 40);
		let mod_len = random_in(&mut rng, 0, 96);
		let mut values = [vec![0u8; base_len], vec![0u8; exp_len], vec![0u8; mod_len]];
		for value in &mut values {
			rng.fill_bytes(value);
			let leading_zeros = random_in(&mut rng, 0, 4).min(value.len());
			value[..leading_zeros].fill(0);
		}
		let [base, exponent, modulus] = values;
		assert_matches_num_bigint(&base, &exponent, &modulus);
	}
}

/// Tests the word patterns of the modexp benchmark inputs at every benchmarked length.
///
/// The families are an odd modulus, an even modulus that is twice an odd value, an even modulus
/// of all one bits but the last, and an even modulus of one odd word followed by a power-of-two
/// factor, each with a base of 128 words. The odd and twice-odd families make the base reduction
/// correct its quotient estimate at every step and add the modulus back at most steps up to 512
/// bytes. The all-ones family with the twice-odd base is the `modexp_32` input at 32 bytes. The
/// last family is the even benchmark input above 128 bytes.
#[test]
fn quotient_correcting_inputs_match_num_bigint() {
	for len in [32, 128, 256, 512, 1024] {
		let words = len / 8;
		let odd_base = words_to_bytes(
			[0xc000_0000_0000_0000, 0x3fff_ffff_ffff_fffe, 0x3fff_ffff_ffff_fffd]
				.into_iter()
				.chain(iter::repeat_n(0x3fff_ffff_ffff_ffff, words - 4))
				.chain([0x4000_0000_0000_0000])
				.chain(iter::repeat_n(0x3fff_ffff_ffff_fffe, 128 - words)),
		);
		let twice_odd_base = words_to_bytes(
			[0x6000_0000_0000_0000, 0x1fff_ffff_ffff_ffff, 0x1fff_ffff_ffff_fffe]
				.into_iter()
				.chain(iter::repeat_n(0x9fff_ffff_ffff_ffff, words - 4))
				.chain([0xa000_0000_0000_0000])
				.chain(iter::repeat_n(0x9fff_ffff_ffff_fffe, 128 - words)),
		);
		let power_of_two_base = words_to_bytes(
			[
				0xc000_0000_0000_0000,
				0x3fff_ffff_ffff_fffe,
				0x3fff_ffff_ffff_fffd,
				0x4000_0000_0000_0000,
			]
			.into_iter()
			.chain(iter::repeat_n(0x3fff_ffff_ffff_fffe, 124)),
		);
		let modulus_ending_in = |last: u8| {
			iter::once(0xc0)
				.chain(iter::repeat_n(0x00, 7))
				.chain(iter::repeat_n(0xff, 16))
				.chain(iter::repeat_n(0x00, len - 25))
				.chain([last])
				.collect::<Vec<u8>>()
		};
		let power_of_two_modulus = iter::repeat_n(0xff, 8)
			.chain(iter::repeat_n(0x00, len - 8))
			.collect::<Vec<u8>>();
		let all_ones_but_last = iter::repeat_n(0xff, len - 1).chain([0xfe]).collect::<Vec<u8>>();
		for (base, modulus) in [
			(odd_base, modulus_ending_in(0x01)),
			(twice_odd_base.clone(), modulus_ending_in(0x02)),
			(twice_odd_base, all_ones_but_last),
			(power_of_two_base, power_of_two_modulus),
		] {
			assert_eq!((base.len(), modulus.len()), (1024, len));
			for exponent in [vec![0x01], vec![0xff; 16]] {
				assert_matches_num_bigint(&base, &exponent, &modulus);
			}
		}
	}
}

/// Tests moduli of 13 to 112 words with a base at least 16 words longer.
#[test]
fn long_base_inputs_match_num_bigint() {
	let mut rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
	for _ in 0..16 {
		let mod_words = random_in(&mut rng, 13, 112);
		let base_words = random_in(&mut rng, mod_words + 16, 128);
		let exp_len = random_in(&mut rng, 1, 4);
		let modulus = filled(&mut rng, 8 * mod_words);
		let base = filled(&mut rng, 8 * base_words);
		let exponent = filled(&mut rng, exp_len);
		assert_matches_num_bigint(&base, &exponent, &modulus);
	}
}

/// Tests non-zero exponents of 9 to 64 bytes with moduli of 34 to 160 bytes.
#[test]
fn long_exponent_inputs_match_num_bigint() {
	let mut rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
	for _ in 0..16 {
		let (mod_len, base_len, exp_len) = (
			random_in(&mut rng, 34, 160),
			random_in(&mut rng, 1, 1024),
			random_in(&mut rng, 9, 64),
		);
		let modulus = filled(&mut rng, mod_len);
		let base = filled(&mut rng, base_len);
		let exponent = filled(&mut rng, exp_len);
		assert_matches_num_bigint(&base, &exponent, &modulus);
	}
}

/// Tests even moduli of 200 to 600 bytes whose power-of-two factor spans two to six words and
/// whose odd part spans the rest, with even and with odd bases.
#[test]
fn composite_even_moduli_match_num_bigint() {
	let mut rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
	for base_parity in [0u8, 1] {
		for _ in 0..8 {
			let len = random_in(&mut rng, 200, 600);
			let shift = random_in(&mut rng, 2 * 64, 6 * 64);
			let (base_len, exp_len) = (random_in(&mut rng, len, 1024), random_in(&mut rng, 2, 8));
			let odd_part =
				(BigUint::from_bytes_be(&filled(&mut rng, len)) >> shift) | BigUint::one();
			let modulus = to_bytes(&(odd_part << shift), len);
			let mut base = filled(&mut rng, base_len);
			if let Some(last) = base.last_mut() {
				*last = (*last & 0xfe) | base_parity;
			}
			let exponent = filled(&mut rng, exp_len);
			assert_matches_num_bigint(&base, &exponent, &modulus);
		}
	}
}
