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
//! the weight. The call of an extrinsic is decoded from these bytes, so instead of encoding the
//! nested call again, the encoding of the call that is currently processed is kept in a stacked
//! environment and wrappers take the encoding of their nested calls out of it.
//!
//! # Recorded calls
//!
//! While the call of an extrinsic is decoded, the position and the length of every runtime call
//! decoded from it is recorded, see [`record_call`]. The same is recorded while a call is encoded
//! with [`EncodedCall::encode`], see [`record_encoded_call`].
//!
//! The calls nested in a call are the recorded calls directly inside its encoding, in the order
//! they are encoded. A wrapper doesn't say where its nested calls are encoded, only which of
//! them it processes: [`with_nested_call`] and [`with_nested_call_encoded`] for a call holding a
//! single runtime call, [`with_nth_nested_call`], [`for_each_nested_call`] and
//! [`try_for_each_nested_call`] for a call holding several. Nothing is registered for the nested
//! calls when the recorded calls don't match what the wrapper states, or when nothing is
//! recorded for the encoding.
//!
//! # FRAME integration
//!
//! The FRAME macros wrap `GetDispatchInfo::get_dispatch_info` and
//! `UnfilteredDispatchable::dispatch_bypass_filter` of each pallet `Call` enum in [`enter`]. It
//! makes the encoding registered by the parent call the current one. A call entered without a
//! registered encoding has no current encoding, so the encoding of a wrapper that doesn't use the
//! functions of this module never leaks to the calls it wraps.
//!
//! # Extrinsics
//!
//! [`CheckedExtrinsic`](crate::generic::CheckedExtrinsic) keeps the bytes its call was decoded
//! from and stages them while it is applied. The bytes are hidden from everything that runs
//! while the extrinsic is applied, such as its transaction extensions, and [`with_pending`]
//! registers them for the dispatch only.

use alloc::vec::Vec;
use codec::{Encode, Input};
use core::convert::Infallible;

/// Where a runtime call is encoded in the bytes of the outermost call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Boundary {
	start: u32,
	len: u32,
}

/// The encoding of a call that isn't nested in another one, like the call of an extrinsic.
///
/// Besides the bytes, it holds where the runtime calls nested in the call are encoded, if that
/// was recorded, see the [module documentation](self#recorded-calls).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedCall {
	bytes: Vec<u8>,
	/// The runtime calls encoded in `bytes`, sorted by their start. The first one is the call
	/// itself.
	boundaries: Option<Vec<Boundary>>,
}

impl EncodedCall {
	/// Decodes the call of an extrinsic from `input` with `decode`, keeping the bytes it reads
	/// and recording the runtime calls decoded from them.
	///
	/// `capacity` is the expected number of bytes. Nothing is recorded for an extrinsic that is
	/// itself decoded as part of the call of another extrinsic.
	pub(crate) fn decode_with<I: Input, T>(
		input: &mut I,
		capacity: usize,
		decode: impl FnOnce(&mut CallInput<'_, I>) -> Result<T, codec::Error>,
	) -> Result<(T, Self), codec::Error> {
		let (call, bytes, boundaries) = recording::decode_with(input, capacity, decode)?;
		Ok((call, Self { bytes, boundaries }))
	}

	/// Encodes `call`, recording the runtime calls nested in it.
	pub fn encode<C: Encode + ?Sized>(call: &C) -> Self {
		let (bytes, boundaries) = recording::encode(call);
		Self { bytes, boundaries }
	}

	/// The encoded call.
	pub fn bytes(&self) -> &[u8] {
		&self.bytes
	}
}

pub(crate) use recording::CallInput;
pub use recording::{record_call, record_encoded_call};

/// Recording of the runtime calls that a call is decoded from or encoded to.
///
/// A module of its own: a module holds a single `environmental`.
mod recording {
	use super::Boundary;
	use crate::SaturatedConversion;
	use alloc::vec::Vec;
	use codec::{Encode, Input, Output};

	#[derive(Default)]
	struct Recorder {
		/// Number of bytes read or written of the call that is decoded or encoded, saturating.
		position: u32,
		/// The runtime calls that read or wrote bytes of the call, sorted by their start.
		boundaries: Vec<Boundary>,
	}

	environmental::environmental!(RECORDER: Recorder);

	/// Reports `len` bytes of the call that is decoded or encoded to the recorder.
	fn advance(len: usize) {
		RECORDER::with(|recorder| {
			recorder.position = recorder.position.saturating_add(len.saturated_into())
		});
	}

	/// The input that the call of an extrinsic is decoded from.
	///
	/// Keeps the bytes that are read and reports them to the recorder of the runtime calls.
	pub struct CallInput<'a, I> {
		input: &'a mut I,
		bytes: Vec<u8>,
		/// Whether this input reports the bytes it reads to the recorder.
		///
		/// It does, except in one edge case: the extrinsic is decoded as part of the call of
		/// another extrinsic, e.g. as an argument of that call. The input of the outer call
		/// already reports the bytes, so reporting them here would count them twice.
		recording: bool,
	}

	impl<I: Input> Input for CallInput<'_, I> {
		fn remaining_len(&mut self) -> Result<Option<usize>, codec::Error> {
			self.input.remaining_len()
		}

		fn read(&mut self, into: &mut [u8]) -> Result<(), codec::Error> {
			self.input.read(into)?;

			self.bytes.extend_from_slice(into);
			if self.recording {
				advance(into.len());
			}
			Ok(())
		}

		fn descend_ref(&mut self) -> Result<(), codec::Error> {
			self.input.descend_ref()
		}

		fn ascend_ref(&mut self) {
			self.input.ascend_ref();
		}

		fn on_before_alloc_mem(&mut self, size: usize) -> Result<(), codec::Error> {
			self.input.on_before_alloc_mem(size)
		}
	}

	/// The output that a call is encoded to.
	///
	/// Keeps the bytes that are written and reports them to the recorder of the runtime calls.
	struct CallOutput {
		bytes: Vec<u8>,
	}

	impl Output for CallOutput {
		fn write(&mut self, bytes: &[u8]) {
			self.bytes.extend_from_slice(bytes);
			advance(bytes.len());
		}
	}

	/// Whether the runtime calls of a call that is decoded or encoded are being recorded.
	fn is_recording() -> bool {
		RECORDER::with(|_| ()).is_some()
	}

	/// The calls recorded for a call of `len` bytes.
	///
	/// They are only returned when the first one is all the bytes: a call type that doesn't
	/// record itself gets none.
	fn whole_call(recorder: Recorder, len: usize) -> Option<Vec<Boundary>> {
		let Recorder { position, boundaries } = recorder;
		// A saturated position differs from the number of bytes.
		let is_whole_call = position as usize == len &&
			boundaries.first() == Some(&Boundary { start: 0, len: position });
		is_whole_call.then_some(boundaries)
	}

	/// Runs `decode` on `input`, returning its result, the bytes it read and the runtime calls
	/// recorded in them.
	pub(super) fn decode_with<I: Input, T>(
		input: &mut I,
		capacity: usize,
		decode: impl FnOnce(&mut CallInput<'_, I>) -> Result<T, codec::Error>,
	) -> Result<(T, Vec<u8>, Option<Vec<Boundary>>), codec::Error> {
		// The extrinsic is decoded as part of the call of another extrinsic.
		let is_nested = is_recording();
		let mut input =
			CallInput { input, bytes: Vec::with_capacity(capacity), recording: !is_nested };
		if is_nested {
			let call = decode(&mut input)?;
			return Ok((call, input.bytes, None));
		}

		let mut recorder = Recorder::default();
		let call = RECORDER::using(&mut recorder, || decode(&mut input))?;
		let boundaries = whole_call(recorder, input.bytes.len());
		Ok((call, input.bytes, boundaries))
	}

	/// Encodes `call`, returning its encoding and the runtime calls recorded in it.
	///
	/// Nothing is recorded for a call that is encoded while another one is decoded or encoded.
	pub(super) fn encode<C: Encode + ?Sized>(call: &C) -> (Vec<u8>, Option<Vec<Boundary>>) {
		if is_recording() {
			return (call.encode(), None);
		}

		let mut output = CallOutput { bytes: Vec::with_capacity(call.size_hint()) };
		let mut recorder = Recorder::default();
		RECORDER::using(&mut recorder, || call.encode_to(&mut output));
		let boundaries = whole_call(recorder, output.bytes.len());
		(output.bytes, boundaries)
	}

	/// Memory that `input` is charged for each recorded runtime call: the boundary and as much
	/// again for the spare capacity of the vector holding the boundaries.
	pub(super) const RECORDED_CALL_MEMORY: usize = 2 * core::mem::size_of::<Boundary>();

	/// Starts the record of a runtime call at the current position, returning its slot.
	///
	/// `None` when nothing is being recorded.
	fn open_call() -> Option<usize> {
		RECORDER::with(|recorder| {
			recorder.boundaries.push(Boundary { start: recorder.position, len: 0 });
			recorder.boundaries.len() - 1
		})
	}

	/// Ends the record in `slot` at the current position.
	///
	/// A call that is not `complete` or that covers none of the bytes is dropped together with
	/// the calls nested in it: they are not encoded in the bytes.
	fn close_call(slot: usize, complete: bool) {
		RECORDER::with(|recorder| {
			let position = recorder.position;
			match recorder.boundaries.get_mut(slot) {
				Some(boundary) if complete && position > boundary.start => {
					boundary.len = position - boundary.start
				},
				_ => recorder.boundaries.truncate(slot),
			}
		});
	}

	/// Runs `f`, the decoding of a runtime call from `input`, recording where the call is
	/// encoded.
	///
	/// The memory used to record the call counts for the memory limit of `input`. Does nothing
	/// but running `f` when no extrinsic is decoded.
	#[doc(hidden)]
	pub fn record_call<I: Input, T>(
		input: &mut I,
		f: impl FnOnce(&mut I) -> Result<T, codec::Error>,
	) -> Result<T, codec::Error> {
		let Some(slot) = open_call() else { return f(input) };

		let result = input.on_before_alloc_mem(RECORDED_CALL_MEMORY).and_then(|()| f(input));
		close_call(slot, result.is_ok());
		result
	}

	/// Runs `f`, the encoding of a runtime call, recording where the call is encoded.
	///
	/// Does nothing but running `f` unless the call is encoded by
	/// [`EncodedCall::encode`](super::EncodedCall::encode).
	#[doc(hidden)]
	pub fn record_encoded_call<R>(f: impl FnOnce() -> R) -> R {
		let Some(slot) = open_call() else { return f() };

		let result = f();
		close_call(slot, true);
		result
	}
}

/// The encoding of a call and where it is among the recorded runtime calls.
#[derive(Clone, Copy)]
struct Located<'a> {
	encoded: &'a [u8],
	/// The runtime calls recorded for the outermost call, if any.
	boundaries: Option<&'a [Boundary]>,
	/// Index of this call in `boundaries`.
	index: usize,
}

impl<'a> Located<'a> {
	fn outermost(encoded: &'a EncodedCall) -> Self {
		Self { encoded: &encoded.bytes, boundaries: encoded.boundaries.as_deref(), index: 0 }
	}

	/// The recorded call with `index`, if it is encoded in this call.
	fn nested_at(&self, index: usize) -> Option<Self> {
		let boundaries = self.boundaries?;
		let own = boundaries.get(self.index)?;
		let nested = boundaries.get(index)?;
		if nested.start >= own.start.checked_add(own.len)? {
			return None;
		}
		let offset = nested.start.checked_sub(own.start)? as usize;
		Some(Self {
			encoded: self.encoded.get(offset..offset.checked_add(nested.len as usize)?)?,
			boundaries: Some(boundaries),
			index,
		})
	}

	/// The call nested in this call that follows `nested`, a call nested in this call.
	fn nested_after(&self, nested: &Self) -> Option<Self> {
		let boundaries = self.boundaries?;
		let end = {
			let boundary = boundaries.get(nested.index)?;
			boundary.start.checked_add(boundary.len)?
		};
		// The calls recorded after `nested` that start before its end are nested in it.
		let after = nested.index.checked_add(1)?;
		let skipped = boundaries.get(after..)?.partition_point(|boundary| boundary.start < end);
		self.nested_at(after.checked_add(skipped)?)
	}

	/// The calls nested in this call, not the ones nested in them, in the order of their
	/// encoding.
	fn nested(self) -> impl Iterator<Item = Located<'a>> + 'a {
		let first = self.index.checked_add(1).and_then(|index| self.nested_at(index));
		core::iter::successors(first, move |nested| self.nested_after(nested))
	}

	/// The calls nested in this call, if there are `count` of them.
	fn all_nested(self, count: usize) -> Option<impl Iterator<Item = Located<'a>> + 'a> {
		let found = self.nested().take(count.saturating_add(1)).count();
		(found == count).then(|| self.nested())
	}
}

#[derive(Clone, Copy)]
enum Entry<'a> {
	/// Encoding of the call that is entered next.
	Pending(Located<'a>),
	/// Encoding of the call that is currently processed, if known.
	Current(Option<Located<'a>>),
	/// Encoding of the call of the extrinsic that is applied, not registered for any call yet.
	Staged(&'a EncodedCall),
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
			Entry::Current(Some(_)) | Entry::Staged(_) => None,
		};
		let f = f.take()?;
		Some(ENCODED_CALL::using(&mut Entry::Current(current), f))
	})
	.flatten()
	.unwrap_or_else(|| f.take().expect("Only taken when the result is returned above; qed")())
}

/// Runs `f` with `encoded` registered as the encoding of the call that is entered next.
///
/// `encoded` must be the encoding of the call that `f` weighs or dispatches first. Without
/// `encoded`, `f` runs in the current environment.
#[doc(hidden)]
pub fn with_pending<R>(encoded: Option<&EncodedCall>, f: impl FnOnce() -> R) -> R {
	match encoded {
		Some(encoded) => ENCODED_CALL::using(&mut Entry::Pending(Located::outermost(encoded)), f),
		None => f(),
	}
}

/// Runs `f`, the application of an extrinsic, with `encoded`, the encoding of its call, staged.
///
/// The staged encoding is registered for no call until [`with_staged`] takes it.
pub(crate) fn stage<R>(encoded: Option<&EncodedCall>, f: impl FnOnce() -> R) -> R {
	match encoded {
		Some(encoded) => ENCODED_CALL::using(&mut Entry::Staged(encoded), f),
		None => f(),
	}
}

/// Runs `f` with the staged encoding of the call of the extrinsic that is applied, if any.
///
/// If an encoding is staged, `f` runs without any current encoding, so the encoding is never
/// registered for a call that `f` weighs or dispatches unless `f` passes it to
/// [`with_pending`]. Otherwise `f` gets `None` and runs in the current environment.
pub(crate) fn with_staged<R>(f: impl FnOnce(Option<&EncodedCall>) -> R) -> R {
	let mut f = Some(f);
	ENCODED_CALL::with(|entry| {
		let Entry::Staged(encoded) = entry.get() else { return None };
		let f = f.take()?;
		Some(ENCODED_CALL::using(&mut Entry::Current(None), || f(Some(encoded))))
	})
	.flatten()
	.unwrap_or_else(|| f.take().expect("Only taken when the result is returned above; qed")(None))
}

/// Runs `f` with the encoding of the call that `locate` finds nested in the current call,
/// registered for it.
///
/// Without it, `f` gets `None` and runs in the current environment.
fn with_located<R>(
	locate: impl FnOnce(Located) -> Option<Located>,
	f: impl FnOnce(Option<&[u8]>) -> R,
) -> R {
	let mut f = Some(f);
	ENCODED_CALL::with(|entry| {
		let Entry::Current(Some(current)) = entry.get() else { return None };
		let nested = locate(current)?;
		let f = f.take()?;
		Some(ENCODED_CALL::using(&mut Entry::Pending(nested), || f(Some(nested.encoded))))
	})
	.flatten()
	.unwrap_or_else(|| f.take().expect("Only taken when the result is returned above; qed")(None))
}

/// Runs `f` with `call`, registering its encoding for it if known.
///
/// `call` must be the only runtime call that the call that is currently processed holds: every
/// other argument of the current call must be of a type that never holds a runtime call. For a
/// call holding several runtime calls, use [`with_nth_nested_call`] or
/// [`try_for_each_nested_call`].
///
/// This must be used for every nested call that is weighed or dispatched by `f`, so that calls
/// nested in `call` find their encoding without encoding again.
pub fn with_nested_call<C, R>(call: C, f: impl FnOnce(C) -> R) -> R {
	with_nth_nested_call(call, 0, 1, f)
}

/// Like [`with_nested_call`], but also provides the encoding of `call` to `f`.
///
/// If the encoding isn't known, `call` is encoded and registered for it.
pub fn with_nested_call_encoded<C: Encode, R>(call: C, f: impl FnOnce(C, &[u8]) -> R) -> R {
	with_located(
		|current| current.all_nested(1)?.next(),
		|encoded| match encoded {
			Some(encoded) => f(call, encoded),
			None => {
				let encoded = EncodedCall::encode(&call);
				with_pending(Some(&encoded), || f(call, encoded.bytes()))
			},
		},
	)
}

/// Runs `f` with `call`, registering its encoding for it if known.
///
/// `call` is the one with `index` of the `count` runtime calls that the call that is currently
/// processed holds, counted in the order they are encoded. `count` must be the number of all of
/// them, whether they are weighed or dispatched or not.
///
/// Every use walks the calls before `call`: use [`try_for_each_nested_call`] for a call that
/// wraps a collection of calls.
pub fn with_nth_nested_call<C, R>(
	call: C,
	index: usize,
	count: usize,
	f: impl FnOnce(C) -> R,
) -> R {
	with_located(|current| current.all_nested(count)?.nth(index), |_| f(call))
}

/// Runs `f` with the index of each of `calls` and the call, until it fails, registering the
/// encoding of each call for it if known.
///
/// `calls` must be all the runtime calls that the call that is currently processed holds, in the
/// order they are encoded. This must be used for the nested calls that are weighed or dispatched
/// by `f`, so that calls nested in them find their encoding without encoding again.
pub fn try_for_each_nested_call<I, E>(
	calls: I,
	mut f: impl FnMut(usize, I::Item) -> Result<(), E>,
) -> Result<(), E>
where
	I: IntoIterator,
	I::IntoIter: ExactSizeIterator,
{
	let mut calls = calls.into_iter().enumerate();
	let count = calls.len();
	let registered = ENCODED_CALL::with(|entry| {
		let Entry::Current(Some(current)) = entry.get() else { return None };
		// Nothing is registered unless the recorded calls are exactly `calls`.
		let nested = current.all_nested(count)?;
		Some(calls.by_ref().zip(nested).try_for_each(|((index, call), nested)| {
			ENCODED_CALL::using(&mut Entry::Pending(nested), || f(index, call))
		}))
	})
	.flatten();

	match registered {
		Some(result) => result,
		None => calls.try_for_each(|(index, call)| f(index, call)),
	}
}

/// Like [`try_for_each_nested_call`], for an `f` that doesn't fail.
pub fn for_each_nested_call<I>(calls: I, mut f: impl FnMut(usize, I::Item))
where
	I: IntoIterator,
	I::IntoIter: ExactSizeIterator,
{
	let Ok(()) = try_for_each_nested_call(calls, |index, call| {
		f(index, call);
		Ok::<(), Infallible>(())
	});
}

#[cfg(test)]
mod tests {
	use super::*;
	use alloc::{boxed::Box, vec};
	use codec::{Compact, Decode, Output};
	use core::cell::Cell;

	thread_local! {
		static ENCODED: Cell<u32> = const { Cell::new(0) };
	}

	/// A call that wraps nested calls after its two indices, like a runtime call.
	#[derive(Debug, PartialEq)]
	enum Call {
		Leaf,
		/// A one byte field followed by a call.
		Wrap(u8, Box<Call>),
		/// Calls back to back after their number.
		Batch(Vec<Call>),
		/// Bytes that are decoded as a call on their own.
		Opaque(Vec<u8>),
	}

	impl Encode for Call {
		fn encode_to<O: Output + ?Sized>(&self, dest: &mut O) {
			ENCODED.with(|c| c.set(c.get() + 1));
			record_encoded_call(|| match self {
				Call::Leaf => dest.write(&[0, 0]),
				Call::Wrap(prefix, call) => {
					dest.write(&[1, 0, *prefix]);
					call.encode_to(dest);
				},
				Call::Batch(calls) => {
					dest.write(&[2, 0]);
					Compact(calls.len() as u32).encode_to(dest);
					calls.iter().for_each(|call| call.encode_to(dest));
				},
				Call::Opaque(bytes) => {
					dest.write(&[3, 0]);
					bytes.encode_to(dest);
				},
			})
		}
	}

	impl Decode for Call {
		fn decode<I: Input>(input: &mut I) -> Result<Self, codec::Error> {
			record_call(input, |input| {
				let variant = input.read_byte()?;
				input.read_byte()?;
				Ok(match variant {
					0 => Call::Leaf,
					1 => Call::Wrap(input.read_byte()?, Box::new(Call::decode(input)?)),
					2 => {
						let count = Compact::<u32>::decode(input)?.0;
						Call::Batch(
							(0..count).map(|_| Call::decode(input)).collect::<Result<_, _>>()?,
						)
					},
					3 => {
						let bytes = Vec::<u8>::decode(input)?;
						Call::decode(&mut &bytes[..])?;
						Call::Opaque(bytes)
					},
					_ => return Err("Unknown variant".into()),
				})
			})
		}
	}

	impl codec::DecodeWithMemTracking for Call {}

	/// Encodes `call` and decodes it like the call of an extrinsic.
	fn decoded(call: &Call) -> EncodedCall {
		let bytes = call.encode();
		let (decoded, encoded) =
			EncodedCall::decode_with(&mut &bytes[..], bytes.len(), |input| Call::decode(input))
				.unwrap();
		assert_eq!(&decoded, call);
		take_encoded();
		encoded
	}

	#[test]
	fn recorded_calls_count_for_the_memory_limit() {
		use codec::DecodeWithMemLimit;

		// Decoding the test call charges no memory itself.
		let bytes = batch().encode();
		let recorded_calls = 13;
		let used = recorded_calls * recording::RECORDED_CALL_MEMORY;
		assert!(Call::decode_with_mem_limit(&mut &bytes[..], 0).is_ok());

		let decode = |limit| {
			EncodedCall::decode_with(&mut &bytes[..], bytes.len(), |input| {
				Call::decode_with_mem_limit(input, limit)
			})
		};
		// Decoding fails when the memory used reaches the limit.
		assert!(decode(used + 1).is_ok());
		assert!(decode(used).is_err());
	}

	fn boundaries(encoded: &EncodedCall) -> Vec<(u32, u32)> {
		encoded
			.boundaries
			.as_ref()
			.expect("Calls are recorded")
			.iter()
			.map(|boundary| (boundary.start, boundary.len))
			.collect()
	}

	impl Call {
		/// The encoded lengths of all nested calls, like a weight function would compute them.
		fn nested_lengths(&self, lengths: &mut Vec<usize>) {
			enter(|| match self {
				Call::Wrap(_, call) => with_nested_call_encoded(call, |call, encoded| {
					lengths.push(encoded.len());
					call.nested_lengths(lengths);
				}),
				Call::Batch(calls) => {
					for_each_nested_call(calls, |_, call| call.nested_lengths(lengths))
				},
				Call::Leaf | Call::Opaque(_) => (),
			})
		}
	}

	fn nest(depth: u8) -> Call {
		(0..depth).fold(Call::Leaf, |call, prefix| Call::Wrap(prefix, call.into()))
	}

	fn take_encoded() -> u32 {
		ENCODED.with(|c| c.take())
	}

	/// A batch with single wrappers and batches nested in both orders.
	fn batch() -> Call {
		Call::Batch(vec![
			nest(2),
			Call::Leaf,
			Call::Batch(vec![nest(1)]),
			Call::Wrap(7, Call::Batch(vec![nest(1), Call::Leaf]).into()),
		])
	}

	#[test]
	fn encoding_of_wrapper_not_using_this_module_is_not_leaked() {
		let call = nest(4);
		let mut lengths = Vec::new();
		enter(|| {
			let Call::Wrap(_, nested) = &call else { unreachable!() };
			with_nested_call_encoded(nested, |nested, _| {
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
			with_nested_call(nested, |_| ());
		});

		assert_eq!(take_encoded(), 0);
	}

	#[test]
	fn staged_encoding_is_only_registered_by_with_pending() {
		let call = nest(3);
		let encoded = decoded(&call);

		let mut lengths = Vec::new();
		stage(Some(&encoded), || {
			// Calls processed while the encoding is staged don't see it.
			call.nested_lengths(&mut lengths);
			// The outermost wrapper encodes its nested call: two wrappers and a leaf.
			assert_eq!(take_encoded(), 3);

			with_staged(|staged| {
				assert_eq!(staged, Some(&encoded));
				// Neither do calls processed before the encoding is registered.
				lengths.clear();
				call.nested_lengths(&mut lengths);
				assert_eq!(take_encoded(), 3);

				// A nested application finds nothing staged.
				with_staged(|staged| assert_eq!(staged, None));

				lengths.clear();
				with_pending(staged, || call.nested_lengths(&mut lengths));
				assert_eq!(take_encoded(), 0);
			});
		});

		assert_eq!(lengths, vec![8, 5, 2]);
	}

	#[test]
	fn nothing_staged_runs_in_the_current_environment() {
		let call = nest(2);
		let encoded = decoded(&call);

		let mut lengths = Vec::new();
		with_pending(Some(&encoded), || {
			with_staged(|staged| {
				assert_eq!(staged, None);
				call.nested_lengths(&mut lengths);
			})
		});

		assert_eq!(take_encoded(), 0);
		assert_eq!(lengths, vec![5, 2]);
	}

	#[test]
	fn decoding_records_every_call() {
		let encoded = decoded(&batch());

		assert_eq!(
			boundaries(&encoded),
			vec![
				// The batch.
				(0, 34),
				// `nest(2)` and the calls nested in it.
				(3, 8),
				(6, 5),
				(9, 2),
				// The leaf.
				(11, 2),
				// The batch of `nest(1)`.
				(13, 8),
				(16, 5),
				(19, 2),
				// The wrapped batch of `nest(1)` and a leaf.
				(21, 13),
				(24, 10),
				(27, 5),
				(30, 2),
				(32, 2),
			],
		);
	}

	#[test]
	fn calls_nested_in_batches_are_not_encoded() {
		let call = batch();
		let encoded = decoded(&call);

		let mut lengths = Vec::new();
		with_pending(Some(&encoded), || call.nested_lengths(&mut lengths));

		assert_eq!(take_encoded(), 0);
		assert_eq!(lengths, vec![5, 2, 2, 10, 2]);
	}

	#[test]
	fn calls_nested_in_batches_are_encoded_without_recorded_calls() {
		let call = batch();
		let encoded = EncodedCall { bytes: call.encode(), boundaries: None };
		take_encoded();

		let mut lengths = Vec::new();
		with_pending(Some(&encoded), || call.nested_lengths(&mut lengths));

		assert!(take_encoded() > 0);
		assert_eq!(lengths, vec![5, 2, 2, 10, 2]);
	}

	/// Whether the call that is entered next has an encoding registered.
	fn is_registered() -> bool {
		fn current(current: Located) -> Option<Located> {
			Some(current)
		}

		enter(|| with_located(current, |encoded| encoded.is_some()))
	}

	/// Whether the calls of `batch`, whose encoding is `encoded`, get an encoding registered.
	fn registers(batch: &Call, encoded: &EncodedCall) -> bool {
		let Call::Batch(calls) = batch else { unreachable!() };
		let mut registered = Vec::new();
		with_pending(Some(encoded), || {
			enter(|| {
				for_each_nested_call(calls, |index, _| {
					assert_eq!(index, registered.len());
					registered.push(is_registered());
				})
			})
		});
		assert_eq!(registered.len(), calls.len());
		assert!(registered.iter().all(|is_registered| *is_registered == registered[0]));
		registered[0]
	}

	#[test]
	fn nothing_is_registered_for_a_different_number_of_calls() {
		let call = batch();
		let encoded = decoded(&call);
		assert!(registers(&call, &encoded));

		let Call::Batch(mut calls) = batch() else { unreachable!() };
		calls.pop();
		let fewer = Call::Batch(calls);
		assert!(!registers(&fewer, &encoded));
		let Call::Batch(mut calls) = fewer else { unreachable!() };
		calls.extend([Call::Leaf, Call::Leaf]);
		assert!(!registers(&Call::Batch(calls), &encoded));
	}

	/// Whether `with_nested_call` registers an encoding for a call nested in `call`.
	fn registers_only_nested(call: &Call) -> bool {
		let encoded = decoded(call);
		with_pending(Some(&encoded), || enter(|| with_nested_call((), |()| is_registered())))
	}

	#[test]
	fn only_a_single_nested_call_is_registered() {
		assert!(registers_only_nested(&nest(1)));
		// The nested call holds another one.
		assert!(registers_only_nested(&nest(2)));
		assert!(registers_only_nested(&Call::Batch(vec![nest(2)])));

		assert!(!registers_only_nested(&Call::Leaf));
		assert!(!registers_only_nested(&Call::Batch(vec![nest(2), Call::Leaf])));
	}

	#[test]
	fn encoding_records_the_calls_that_decoding_records() {
		for call in [Call::Leaf, nest(3), batch(), Call::Opaque(batch().encode())] {
			assert_eq!(EncodedCall::encode(&call), decoded(&call));
		}
	}

	#[test]
	fn call_encoded_while_another_one_is_encoded_records_nothing() {
		struct Encoding;
		impl Encode for Encoding {
			fn encode_to<O: Output + ?Sized>(&self, dest: &mut O) {
				let encoded = EncodedCall::encode(&nest(1));
				assert_eq!(encoded.boundaries, None);
				dest.write(encoded.bytes());
			}
		}

		let encoded = EncodedCall::encode(&Encoding);

		// The call is written to other bytes first.
		assert_eq!(encoded.boundaries, None);
		assert_eq!(encoded.bytes(), &nest(1).encode()[..]);
	}

	#[test]
	fn calls_nested_in_an_encoded_call_are_not_encoded_again() {
		let call = Call::Wrap(7, batch().into());
		let mut lengths = Vec::new();
		call.nested_lengths(&mut lengths);

		// The wrapper encodes the batch with all the calls nested in it.
		assert_eq!(take_encoded(), 13);
		assert_eq!(lengths, vec![34, 5, 2, 2, 10, 2]);
	}

	#[test]
	fn nth_nested_call_is_registered() {
		let call = Call::Batch(vec![nest(1), nest(2)]);
		let encoded = decoded(&call);
		let Call::Batch(calls) = &call else { unreachable!() };

		let mut lengths = Vec::new();
		with_pending(Some(&encoded), || {
			enter(|| {
				for (index, call) in calls.iter().enumerate() {
					with_nth_nested_call(call, index, 2, |call| call.nested_lengths(&mut lengths));
				}
			})
		});

		assert_eq!(take_encoded(), 0);
		assert_eq!(lengths, vec![2, 5, 2]);
	}

	#[test]
	fn call_decoded_from_other_bytes_is_not_recorded() {
		let call = Call::Batch(vec![Call::Opaque(batch().encode()), Call::Leaf]);
		let encoded = decoded(&call);

		assert_eq!(boundaries(&encoded), vec![(0, 42), (3, 37), (40, 2)]);
	}

	#[test]
	fn call_failing_to_decode_is_not_recorded() {
		// A wrapper whose call fails to decode, followed by a call.
		let mut bytes = vec![1, 0, 0, 9, 9];
		bytes.extend(nest(1).encode());
		// Both are decoded as parts of a call that goes on after the failure.
		let (_, encoded) = EncodedCall::decode_with(&mut &bytes[..], bytes.len(), |input| {
			record_call(input, |input| {
				assert!(Call::decode(input).is_err());
				Call::decode(input)
			})
		})
		.unwrap();

		assert_eq!(boundaries(&encoded), vec![(0, 10), (5, 5), (8, 2)]);
	}

	#[test]
	fn calls_of_an_extrinsic_nested_in_a_call_are_recorded_for_the_outer_one() {
		let call = nest(1);
		let bytes = call.encode();
		let ((_, inner), outer) = EncodedCall::decode_with(&mut &bytes[..], bytes.len(), |input| {
			EncodedCall::decode_with(input, 0, |input| Call::decode(input))
		})
		.unwrap();

		assert_eq!(inner.boundaries, None);
		assert_eq!(inner.bytes(), &bytes[..]);
		assert_eq!(boundaries(&outer), vec![(0, 5), (3, 2)]);
	}

	#[test]
	fn recorded_calls_not_starting_with_the_call_are_ignored() {
		let call = nest(1);
		let bytes = call.encode();
		let (_, encoded) = EncodedCall::decode_with(&mut &bytes[..], bytes.len(), |input| {
			// Only the nested call records itself.
			input.read(&mut [0; 3])?;
			Call::decode(input)
		})
		.unwrap();

		assert_eq!(encoded.boundaries, None);
	}
}
