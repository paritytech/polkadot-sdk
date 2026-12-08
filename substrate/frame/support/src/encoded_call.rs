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

//! Access to the encoding of the call that is currently weighed or dispatched.
//!
//! Calls wrapping another call often need the encoding of the nested call, e.g. its length for
//! the weight. Encoding the nested call on every level of nesting makes the work quadratic in the
//! nesting depth. Instead, the encoding of the call that is currently processed is kept in a
//! stacked environment and wrappers slice the encoding of their nested call out of it with
//! [`with_nested_call`] and [`with_nested_call_encoded`].
//!
//! # FRAME integration
//!
//! The FRAME macros wrap `GetDispatchInfo::get_dispatch_info` and
//! `UnfilteredDispatchable::dispatch_bypass_filter` of each pallet `Call` enum in [`enter`]. It
//! makes the encoding registered by the parent call the current one. A call entered without a
//! registered encoding has no current encoding, so the encoding of a wrapper that doesn't use the
//! functions of this module never leaks to the calls it wraps.

use alloc::vec::Vec;
use codec::Encode;

/// Length of the pallet index and the call index at the start of an encoded runtime call.
pub const CALL_INDICES_LEN: usize = 2;

#[derive(Clone, Copy)]
enum Entry<'a> {
	/// Encoding of the call that is entered next.
	Pending(&'a [u8]),
	/// Encoding of the call that is currently processed, if known.
	Current(Option<&'a [u8]>),
}

trait GetEntry {
	fn get(&self) -> Entry<'_>;
}

impl GetEntry for Entry<'_> {
	fn get(&self) -> Entry<'_> {
		*self
	}
}

environmental::environmental!(ENCODED_CALL: trait GetEntry);

/// Runs `f` as the processing of a call, consuming the encoding registered for it.
#[doc(hidden)]
pub fn enter<R>(f: impl FnOnce() -> R) -> R {
	let mut f = Some(f);
	ENCODED_CALL::with(|entry| {
		let current = match entry.get() {
			Entry::Pending(encoded) => Some(encoded),
			Entry::Current(None) => return None,
			Entry::Current(Some(_)) => None,
		};
		let f = f.take()?;
		Some(ENCODED_CALL::using(&mut Entry::Current(current), f))
	})
	.flatten()
	.unwrap_or_else(|| f.take().expect("Only taken when the result is returned above; qed")())
}

/// Returns the encoding of the nested call that starts `prefix_len` bytes after the start of the
/// current call and ends `suffix_len` bytes before its end.
fn with_nested_slice<R>(
	prefix_len: usize,
	suffix_len: usize,
	f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
	ENCODED_CALL::with(|entry| {
		let Entry::Current(Some(encoded)) = entry.get() else { return None };
		let nested = encoded.get(prefix_len..encoded.len().checked_sub(suffix_len)?)?;
		Some(ENCODED_CALL::using(&mut Entry::Pending(nested), || f(nested)))
	})
	.flatten()
}

/// Runs `f` with `call`, registering its encoding for it if known.
///
/// `call` is nested in the call that is currently processed and encoded `prefix_len` bytes after
/// its start and `suffix_len` bytes before its end. This must be used for every nested call that
/// is weighed or dispatched by `f`, so that calls nested in `call` find their encoding without
/// encoding again.
pub fn with_nested_call<C: Encode, R>(
	call: C,
	prefix_len: usize,
	suffix_len: usize,
	f: impl FnOnce(C) -> R,
) -> R {
	let mut call_and_f = Some((call, f));
	with_nested_slice(prefix_len, suffix_len, |_| call_and_f.take().map(|(call, f)| f(call)))
		.flatten()
		.unwrap_or_else(|| {
			let (call, f) =
				call_and_f.take().expect("Only taken when the result is returned above; qed");
			f(call)
		})
}

/// Like [`with_nested_call`], but also provides the encoding of `call` to `f`.
///
/// If the encoding isn't known, `call` is encoded and registered for it.
pub fn with_nested_call_encoded<C: Encode, R>(
	call: C,
	prefix_len: usize,
	suffix_len: usize,
	f: impl FnOnce(C, &[u8]) -> R,
) -> R {
	let mut call_and_f = Some((call, f));
	with_nested_slice(prefix_len, suffix_len, |encoded| {
		call_and_f.take().map(|(call, f)| f(call, encoded))
	})
	.flatten()
	.unwrap_or_else(|| {
		let (call, f) =
			call_and_f.take().expect("Only taken when the result is returned above; qed");
		let encoded: Vec<u8> = call.encode();
		ENCODED_CALL::using(&mut Entry::Pending(&encoded), || f(call, &encoded))
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use codec::Output;
	use core::cell::Cell;

	thread_local! {
		static ENCODED: Cell<u32> = const { Cell::new(0) };
	}

	/// A call that wraps a nested call after a one byte prefix field, like a runtime call.
	enum Call {
		Leaf,
		Wrap(u8, alloc::boxed::Box<Call>),
	}

	impl Encode for Call {
		fn encode_to<O: Output + ?Sized>(&self, dest: &mut O) {
			ENCODED.with(|c| c.set(c.get() + 1));
			match self {
				Call::Leaf => dest.write(&[0, 0]),
				Call::Wrap(prefix, call) => {
					dest.write(&[1, 0, *prefix]);
					call.encode_to(dest);
				},
			}
		}
	}

	impl Call {
		/// The encoded lengths of all nested calls, like a weight function would compute them.
		fn nested_lengths(&self, lengths: &mut Vec<usize>) {
			enter(|| {
				if let Call::Wrap(_, call) = self {
					with_nested_call_encoded(call, CALL_INDICES_LEN + 1, 0, |call, encoded| {
						lengths.push(encoded.len());
						call.nested_lengths(lengths);
					})
				}
			})
		}
	}

	fn nest(depth: u8) -> Call {
		(0..depth).fold(Call::Leaf, |call, prefix| Call::Wrap(prefix, call.into()))
	}

	fn take_encoded() -> u32 {
		ENCODED.with(|c| c.take())
	}

	#[test]
	fn nested_calls_are_encoded_once() {
		let call = nest(10);
		let mut lengths = Vec::new();
		call.nested_lengths(&mut lengths);

		assert_eq!(take_encoded(), 10);
		assert_eq!(lengths, (0..10).rev().map(|depth| 2 + 3 * depth).collect::<Vec<_>>());
	}

	#[test]
	fn encoding_of_wrapper_not_using_this_module_is_not_leaked() {
		let call = nest(4);
		let mut lengths = Vec::new();
		enter(|| {
			let Call::Wrap(_, nested) = &call else { unreachable!() };
			with_nested_call_encoded(nested, CALL_INDICES_LEN + 1, 0, |nested, _| {
				enter(|| {
					// Weighs its nested call without registering its encoding.
					let Call::Wrap(_, nested) = nested.as_ref() else { unreachable!() };
					nested.nested_lengths(&mut lengths);
				})
			})
		});

		assert_eq!(lengths, vec![5, 2]);
	}

	#[test]
	fn with_nested_call_does_not_encode() {
		let call = nest(2);
		enter(|| {
			let Call::Wrap(_, nested) = &call else { unreachable!() };
			with_nested_call(nested, CALL_INDICES_LEN + 1, 0, |_| ());
		});

		assert_eq!(take_encoded(), 0);
	}
}
