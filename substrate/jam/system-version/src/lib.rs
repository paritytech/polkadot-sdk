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

//! The system version of a JAM runtime.
//!
//! The system version names the consensus relevant features a runtime uses. Every feature is one
//! [`Bit`], and the runtime sets the bit of each feature it uses. The node has to know these
//! features before it executes the runtime, so it reads the system version from the runtime blob:
//!
//! - The runtime declares its system version with [`decl_system_version!`], for example
//!   `decl_system_version!(STATE_V1 | EXTRINSICS_ROOT_V1)`. The macro puts it into the
//!   [`SECTION_NAME`] custom section of the PolkaVM blob, as a SCALE encoded `BitVec<u8, Lsb0>`.
//! - The node reads the section with [`SystemVersion::decode`] and checks for a feature with
//!   [`SystemVersion::has`]. Bits the node does not know are ignored.
//!
//! # Bits
//!
//! - [`STATE_V1`]: the state trie uses `StateVersion::V1`, which stores values larger than 32 bytes
//!   by their hash instead of inline. Without the bit the state uses `StateVersion::V0`.
//! - [`EXTRINSICS_ROOT_V1`]: the extrinsics root of a block is calculated with `StateVersion::V1`.
//!   Without the bit it uses `StateVersion::V0`.

#![no_std]

#[cfg(not(substrate_runtime))]
extern crate alloc;

/// The name of the custom section holding the system version.
pub const SECTION_NAME: &str = "system_features";

/// A feature of the system version, see [the crate docs](crate#bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bit(u8);

/// The state uses `StateVersion::V1`.
pub const STATE_V1: Bit = Bit(0);
/// The extrinsics root uses `StateVersion::V1`.
pub const EXTRINSICS_ROOT_V1: Bit = Bit(1);

/// Encode `bits` as the contents of the [`SECTION_NAME`] section.
///
/// The contents are the SCALE encoding of a `BitVec<u8, Lsb0>` of 8 bits: the compact encoded
/// length `8`, followed by one byte with the bits.
#[doc(hidden)]
pub const fn encode(bits: &[Bit]) -> [u8; 2] {
	let mut byte = 0;
	let mut i = 0;
	while i < bits.len() {
		byte |= 1 << bits[i].0;
		i += 1;
	}
	[8 << 2, byte]
}

/// Declare the system version of the runtime as the given bits, separated by `|`.
///
/// ```ignore
/// jam_system_version::decl_system_version!(STATE_V1 | EXTRINSICS_ROOT_V1);
/// ```
///
/// Only a PolkaVM runtime build emits the [`SECTION_NAME`] section. The PolkaVM linker keeps an
/// ELF section named `.polkavm_custom.<name>` as the custom section `<name>` of the blob.
#[macro_export]
macro_rules! decl_system_version {
	($( $bit:ident )|*) => {
		const _: () = {
			#[cfg(all(substrate_runtime, target_arch = "riscv64"))]
			#[used]
			#[link_section = ".polkavm_custom.system_features"]
			static SYSTEM_VERSION: [u8; 2] = $crate::encode(&[$( $crate::$bit ),*]);
		};
	};
}

/// The system version a runtime declares, decoded by the node.
#[cfg(not(substrate_runtime))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemVersion(bitvec::vec::BitVec<u8, bitvec::order::Lsb0>);

#[cfg(not(substrate_runtime))]
impl SystemVersion {
	/// Decode the contents of the [`SECTION_NAME`] section.
	pub fn decode(section: &[u8]) -> Result<Self, codec::Error> {
		codec::Decode::decode(&mut &section[..]).map(Self)
	}

	/// Returns `true` if the runtime uses the feature of `bit`.
	pub fn has(&self, bit: Bit) -> bool {
		self.0.get(usize::from(bit.0)).is_some_and(|bit| *bit)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use bitvec::{order::Lsb0, vec::BitVec};
	use codec::Encode;

	#[test]
	fn encode_is_a_scale_encoded_bit_vec() {
		let mut bits = BitVec::<u8, Lsb0>::repeat(false, 8);
		bits.set(0, true);
		bits.set(1, true);

		assert_eq!(encode(&[STATE_V1, EXTRINSICS_ROOT_V1]).to_vec(), bits.encode());
	}

	#[test]
	fn decode_reads_the_declared_bits() {
		let version = SystemVersion::decode(&encode(&[STATE_V1])).unwrap();
		assert!(version.has(STATE_V1));
		assert!(!version.has(EXTRINSICS_ROOT_V1));

		let version = SystemVersion::decode(&encode(&[])).unwrap();
		assert!(!version.has(STATE_V1));
		assert!(!version.has(EXTRINSICS_ROOT_V1));
	}

	#[test]
	fn unknown_and_missing_bits_are_ignored() {
		let bits = BitVec::<u8, Lsb0>::from_iter([true, false, true]).encode();
		let version = SystemVersion::decode(&bits).unwrap();
		assert!(version.has(STATE_V1));
		assert!(!version.has(EXTRINSICS_ROOT_V1));

		let version = SystemVersion::decode(&BitVec::<u8, Lsb0>::new().encode()).unwrap();
		assert!(!version.has(STATE_V1));
	}

	#[test]
	fn decode_rejects_invalid_contents() {
		assert!(SystemVersion::decode(&[0xff]).is_err());
	}
}
