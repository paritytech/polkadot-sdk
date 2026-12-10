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

//! Decoding with a depth limit that is shared with nested decodes.
//!
//! Types like [`WrapperOpaque`](crate::traits::WrapperOpaque) start a new decode of an inner byte
//! vector while the outer value is still being decoded. With [`codec::DecodeLimit`] each of these
//! decodes gets its own depth limit, so the total nesting can exceed it. The functions in this
//! module track the depth that is still available, so a decode started while another one is
//! running only gets the depth left over by the outer decode.

use codec::{Decode, Error, Input};

const DEPTH_LIMIT_EXCEEDED: &str = "Depth limit exceeded while decoding";

environmental::environmental!(remaining_depth: u32);

/// Charges every nesting level against `remaining_depth`.
struct DepthLimitedInput<'a, I>(&'a mut I);

impl<I: Input> Input for DepthLimitedInput<'_, I> {
	fn remaining_len(&mut self) -> Result<Option<usize>, Error> {
		self.0.remaining_len()
	}

	fn read(&mut self, into: &mut [u8]) -> Result<(), Error> {
		self.0.read(into)
	}

	fn read_byte(&mut self) -> Result<u8, Error> {
		self.0.read_byte()
	}

	fn descend_ref(&mut self) -> Result<(), Error> {
		remaining_depth::with(|remaining| {
			*remaining = remaining.checked_sub(1)?;
			Some(())
		})
		.flatten()
		.ok_or(DEPTH_LIMIT_EXCEEDED)?;
		self.0.descend_ref()
	}

	fn ascend_ref(&mut self) {
		remaining_depth::with(|remaining| *remaining = remaining.saturating_add(1));
		self.0.ascend_ref()
	}

	fn on_before_alloc_mem(&mut self, size: usize) -> Result<(), Error> {
		self.0.on_before_alloc_mem(size)
	}
}

/// Decode `T` from `input` with at most `limit` nesting levels.
///
/// When called while another decode of this module is running, the depth still available to
/// that decode is the upper bound for `limit`.
pub fn decode_with_depth_limit<T: Decode, I: Input>(limit: u32, input: &mut I) -> Result<T, Error> {
	let mut remaining = remaining_depth::with(|remaining| limit.min(*remaining)).unwrap_or(limit);
	remaining_depth::using(&mut remaining, || T::decode(&mut DepthLimitedInput(input)))
}

/// Like [`decode_with_depth_limit`], but fails if `input` is not fully consumed.
pub fn decode_all_with_depth_limit<T: Decode>(limit: u32, input: &mut &[u8]) -> Result<T, Error> {
	let decoded = decode_with_depth_limit(limit, input)?;

	if input.is_empty() {
		Ok(decoded)
	} else {
		Err("Input buffer has still data left after decoding!".into())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::traits::WrapperOpaque;
	use alloc::boxed::Box;
	use codec::{DecodeLimit, Encode};

	#[derive(Encode, Decode)]
	enum Nested {
		Boxed(Box<Self>),
		Opaque(WrapperOpaque<Box<Self>>),
		Done,
	}

	fn boxed(depth: usize, inner: Nested) -> Nested {
		(0..depth).fold(inner, |nested, _| Nested::Boxed(Box::new(nested)))
	}

	#[test]
	fn limit_applies_to_top_level_decode() {
		let encoded = boxed(4, Nested::Done).encode();

		assert!(decode_all_with_depth_limit::<Nested>(4, &mut &encoded[..]).is_ok());
		assert!(decode_all_with_depth_limit::<Nested>(3, &mut &encoded[..]).is_err());
	}

	#[test]
	fn nested_decode_is_charged_against_outer_decode() {
		// Two outer levels, one for the `Box` in `WrapperOpaque` and three inner levels.
		let encoded =
			boxed(2, Nested::Opaque(WrapperOpaque(Box::new(boxed(3, Nested::Done))))).encode();

		assert!(decode_all_with_depth_limit::<Nested>(6, &mut &encoded[..]).is_ok());
		assert!(decode_all_with_depth_limit::<Nested>(5, &mut &encoded[..]).is_err());
		// With codec's `DecodeLimit` the content of `WrapperOpaque` starts with a fresh limit, so
		// only the two outer levels count.
		assert!(Nested::decode_all_with_depth_limit(2, &mut &encoded[..]).is_ok());
	}
}
