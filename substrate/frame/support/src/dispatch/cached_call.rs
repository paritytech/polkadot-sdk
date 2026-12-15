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

//! A call that remembers its dispatch info and its encoding.
//!
//! # Weight
//!
//! The weight of a call that holds other calls is the sum over everything nested in it.
//! [`CachedCall`] computes the dispatch info of its call once and returns the stored value
//! afterwards.
//!
//! # Encoding
//!
//! Some calls need the encoding of the call they hold, e.g. `multisig::as_multi` hashes it and
//! weighs it by its length. Encoding a call takes time proportional to its size, and every level
//! of nesting would encode everything below it again.
//!
//! The first time a [`CachedCall`] is weighed or encoded, it encodes its call into a new buffer.
//! Every [`CachedCall`] inside that call is reached by this encoding, and records where its own
//! encoding starts and ends in the buffer. All of them then share the one buffer: each holds a
//! reference to it and its range, not a copy of its bytes. A call of `n` bytes is kept in about
//! `n` bytes, however deep its calls are nested.
//!
//! A call is weighed before the calls nested in it, since weighing it is what weighs them. So the
//! outermost [`CachedCall`] builds the buffer, before any nested one is asked for its encoding.
//! Calls held side by side, like the calls of a batch, each build their own buffer of their own
//! bytes.
//!
//! The bytes are those of [`Encode::encode`], never those the call was decoded from. A
//! [`CachedCall`] that is decoded, built with [`CachedCall::new`] or taken apart with
//! [`CachedCall::into_inner`] has no encoding until it is asked for one. A clone shares the
//! encoding of the original.
//!
//! An `Encode` implementation may encode a [`CachedCall`] into an output of its own, e.g. a
//! temporary `Vec`, and write the result in another form. A [`CachedCall`] only records a range
//! when it is encoded directly into the buffer, so it never gets a range that holds other bytes.

use super::{DispatchInfo, DispatchResultWithPostInfo, GetDispatchInfo};
use crate::traits::UnfilteredDispatchable;
use alloc::{boxed::Box, rc::Rc, sync::Arc, vec::Vec};
use codec::{
	Decode, DecodeWithMemTracking, Encode, EncodeLike, Error, Input, MaxEncodedLen, Output,
};
use core::{cell::Cell, fmt, ops::Deref};
use once_cell::race::OnceBox;
use scale_info::TypeInfo;
use sp_runtime::{traits::Dispatchable, DispatchResultWithInfo};
use sp_weights::Weight;

/// A call that is weighed and encoded at most once.
///
/// A dispatchable that takes a call as an argument should take it as `CachedCall`, for example
/// `Box<CachedCall<<T as Config>::RuntimeCall>>`. The weight of the dispatchable can then use the
/// weight and the encoding of the inner call, and the dispatchable can ask for them again when
/// dispatching it, without the cost growing with how deep calls are nested. See the
/// [module documentation](self) for how the encoding is shared.
///
/// `CachedCall<Call>` encodes, decodes and is described in the metadata exactly as `Call`. The call
/// is immutable while wrapped, so the stored values stay those of the call. The dispatch info
/// reflects the state at the time it was first asked for.
///
/// The stored values are in `Sync` once-cells, since an extrinsic must be `Send + Sync`
/// ([`sp_runtime::traits::Member`]) and it holds its call.
pub struct CachedCall<Call> {
	call: Call,
	/// The dispatch info of the call, once it has been asked for.
	info: OnceBox<DispatchInfo>,
	encoding: OnceBox<Encoding>,
}

impl<Call> CachedCall<Call> {
	/// Wrap `call`. Nothing is computed until it is asked for.
	pub fn new(call: Call) -> Self {
		Self { call, info: OnceBox::new(), encoding: OnceBox::new() }
	}

	/// The wrapped call.
	pub fn into_inner(self) -> Call {
		self.call
	}

	/// The stored encoding, if the buffer it is in is complete.
	fn stored_encoding(&self) -> Option<&[u8]> {
		self.encoding.get().and_then(Encoding::bytes)
	}
}

impl<Call: Encode> CachedCall<Call> {
	/// The encoding of the call, encoding it into a new buffer if it has none.
	///
	/// `None` while another call is being encoded into a buffer, from which this call gets its
	/// range if it is part of that call.
	fn encoding(&self) -> Option<&[u8]> {
		if let Some(encoded) = self.stored_encoding() {
			return Some(encoded);
		}
		if recording::with(|_| ()).is_some() {
			return None;
		}
		self.record();
		self.stored_encoding()
	}

	/// Encode the call into a new buffer, recording the range of every `CachedCall` inside it.
	fn record(&self) {
		let position = Rc::new(Cell::new(0));
		let buffer = Arc::new(OnceBox::new());
		let mut output = RecordingOutput {
			bytes: Vec::with_capacity(self.call.size_hint()),
			position: position.clone(),
		};
		let mut recording = Recording {
			output: (&output as *const RecordingOutput).cast(),
			position,
			buffer: buffer.clone(),
		};
		recording::using(&mut recording, || self.call.encode_to(&mut output));
		let end = output.bytes.len();
		let _ = buffer.set(Box::new(output.bytes));
		let _ = self.encoding.set(Box::new(Encoding { buffer, start: 0, end }));
	}
}

impl<Call> From<Call> for CachedCall<Call> {
	fn from(call: Call) -> Self {
		Self::new(call)
	}
}

impl<Call> Deref for CachedCall<Call> {
	type Target = Call;

	fn deref(&self) -> &Call {
		&self.call
	}
}

impl<Call> AsRef<Call> for CachedCall<Call> {
	fn as_ref(&self) -> &Call {
		&self.call
	}
}

impl<Call: Clone> Clone for CachedCall<Call> {
	fn clone(&self) -> Self {
		Self {
			call: self.call.clone(),
			info: clone_once_box(&self.info),
			encoding: clone_once_box(&self.encoding),
		}
	}
}

/// A new cell holding a clone of the value in `cell`, if it holds one.
fn clone_once_box<T: Clone>(cell: &OnceBox<T>) -> OnceBox<T> {
	let cloned = OnceBox::new();
	if let Some(value) = cell.get() {
		let _ = cloned.set(Box::new(value.clone()));
	}
	cloned
}

impl<Call: PartialEq> PartialEq for CachedCall<Call> {
	fn eq(&self, other: &Self) -> bool {
		self.call == other.call
	}
}

impl<Call: Eq> Eq for CachedCall<Call> {}

impl<Call: fmt::Debug> fmt::Debug for CachedCall<Call> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.call.fmt(f)
	}
}

impl<Call: GetDispatchInfo + Encode> GetDispatchInfo for CachedCall<Call> {
	fn get_dispatch_info(&self) -> DispatchInfo {
		if let Some(info) = self.info.get() {
			return *info;
		}
		// Encoded before the nested calls are weighed, so that they find their range in this
		// call's buffer when their weight asks for their encoding.
		let _ = self.encoding();
		let info = self.call.get_dispatch_info();
		// An info with an extension weight is not stored: a call has none, only an extrinsic does.
		if info.extension_weight == Weight::zero() {
			let _ = self.info.set(Box::new(info));
		}
		info
	}
}

impl<Call: Dispatchable> Dispatchable for CachedCall<Call> {
	type RuntimeOrigin = Call::RuntimeOrigin;
	type Config = Call::Config;
	type Info = Call::Info;
	type PostInfo = Call::PostInfo;

	fn dispatch(self, origin: Self::RuntimeOrigin) -> DispatchResultWithInfo<Self::PostInfo> {
		self.call.dispatch(origin)
	}
}

impl<Call: UnfilteredDispatchable> UnfilteredDispatchable for CachedCall<Call> {
	type RuntimeOrigin = Call::RuntimeOrigin;

	fn dispatch_bypass_filter(self, origin: Self::RuntimeOrigin) -> DispatchResultWithPostInfo {
		self.call.dispatch_bypass_filter(origin)
	}
}

impl<Call: Encode> Encode for CachedCall<Call> {
	fn size_hint(&self) -> usize {
		match self.encoding.get() {
			Some(encoding) => encoding.len(),
			None => self.call.size_hint(),
		}
	}

	fn encode_to<T: Output + ?Sized>(&self, dest: &mut T) {
		if let Some(encoded) = self.stored_encoding() {
			return dest.write(encoded);
		}
		let dest_address = (dest as *const T).cast::<()>();
		let recorded = recording::with(|recording| {
			(recording.output == dest_address)
				.then(|| (recording.position.clone(), recording.buffer.clone()))
		});
		match recorded {
			// Encoded into the buffer being recorded: remember where.
			Some(Some((position, buffer))) => {
				let start = position.get();
				self.call.encode_to(dest);
				let end = position.get();
				let _ = self.encoding.set(Box::new(Encoding { buffer, start, end }));
			},
			// Encoded into another output while a buffer is recorded.
			Some(None) => self.call.encode_to(dest),
			None => match self.encoding() {
				Some(encoded) => dest.write(encoded),
				None => self.call.encode_to(dest),
			},
		}
	}

	fn encode(&self) -> Vec<u8> {
		match self.encoding() {
			Some(encoded) => encoded.to_vec(),
			None => self.call.encode(),
		}
	}

	fn using_encoded<R, F: FnOnce(&[u8]) -> R>(&self, f: F) -> R {
		match self.encoding() {
			Some(encoded) => f(encoded),
			None => self.call.using_encoded(f),
		}
	}

	fn encoded_size(&self) -> usize {
		if let Some(encoding) = self.encoding.get() {
			return encoding.len();
		}
		match self.encoding() {
			Some(encoded) => encoded.len(),
			None => self.call.encoded_size(),
		}
	}
}

impl<Call: Encode> EncodeLike for CachedCall<Call> {}
impl<Call: Encode> EncodeLike<Call> for CachedCall<Call> {}

impl<Call: Decode> Decode for CachedCall<Call> {
	fn decode<I: Input>(input: &mut I) -> Result<Self, Error> {
		Call::decode(input).map(Self::new)
	}

	fn skip<I: Input>(input: &mut I) -> Result<(), Error> {
		Call::skip(input)
	}

	fn encoded_fixed_size() -> Option<usize> {
		Call::encoded_fixed_size()
	}
}

impl<Call: DecodeWithMemTracking> DecodeWithMemTracking for CachedCall<Call> {}

impl<Call: MaxEncodedLen> MaxEncodedLen for CachedCall<Call> {
	fn max_encoded_len() -> usize {
		Call::max_encoded_len()
	}
}

impl<Call: TypeInfo + 'static> TypeInfo for CachedCall<Call> {
	type Identity = Call::Identity;

	fn type_info() -> scale_info::Type {
		Call::type_info()
	}
}

/// The range of a call's encoding in a buffer shared with the calls around it.
#[derive(Clone)]
struct Encoding {
	/// Set once the outermost call has been encoded into it.
	buffer: Arc<OnceBox<Vec<u8>>>,
	start: usize,
	end: usize,
}

impl Encoding {
	fn bytes(&self) -> Option<&[u8]> {
		self.buffer.get().and_then(|buffer| buffer.get(self.start..self.end))
	}

	fn len(&self) -> usize {
		self.end - self.start
	}
}

/// The buffer being encoded into by [`CachedCall::record`].
struct Recording {
	/// The address of the [`RecordingOutput`], to tell it from other outputs.
	output: *const (),
	/// The number of bytes written to the [`RecordingOutput`] so far.
	position: Rc<Cell<usize>>,
	buffer: Arc<OnceBox<Vec<u8>>>,
}

environmental::environmental!(recording: Recording);

/// Collects the encoding of a call and counts the bytes written to it.
struct RecordingOutput {
	bytes: Vec<u8>,
	position: Rc<Cell<usize>>,
}

impl Output for RecordingOutput {
	fn write(&mut self, bytes: &[u8]) {
		self.bytes.extend_from_slice(bytes);
		self.position.set(self.bytes.len());
	}

	fn push_byte(&mut self, byte: u8) {
		self.bytes.push(byte);
		self.position.set(self.bytes.len());
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::dispatch::{DispatchClass, Pays};
	use alloc::boxed::Box;
	use codec::DecodeLimit;

	std::thread_local! {
		/// How often a [`Leaf`] was weighed on this thread.
		static WEIGHED: Cell<usize> = const { Cell::new(0) };
		/// How often a [`Leaf`] was encoded on this thread.
		static ENCODED: Cell<usize> = const { Cell::new(0) };
	}

	fn weighed() -> usize {
		WEIGHED.with(|weighed| weighed.get())
	}

	fn encoded() -> usize {
		ENCODED.with(|encoded| encoded.get())
	}

	fn reset_counters() {
		WEIGHED.with(|weighed| weighed.set(0));
		ENCODED.with(|encoded| encoded.set(0));
	}

	/// A call without inner calls that counts how often it is weighed and encoded.
	#[derive(Clone, PartialEq, Eq, Debug, Decode, DecodeWithMemTracking, TypeInfo)]
	struct Leaf(u64);

	impl Encode for Leaf {
		fn size_hint(&self) -> usize {
			8
		}

		fn encode_to<T: Output + ?Sized>(&self, dest: &mut T) {
			ENCODED.with(|encoded| encoded.set(encoded.get() + 1));
			self.0.encode_to(dest)
		}
	}

	impl GetDispatchInfo for Leaf {
		fn get_dispatch_info(&self) -> DispatchInfo {
			WEIGHED.with(|weighed| weighed.set(weighed.get() + 1));
			DispatchInfo {
				call_weight: Weight::from_parts(self.0, self.0 + 1),
				extension_weight: Weight::zero(),
				class: DispatchClass::Operational,
				pays_fee: Pays::No,
			}
		}
	}

	/// A call that holds inner calls.
	#[derive(Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, TypeInfo)]
	enum Nested {
		Leaf(Leaf),
		/// Like `as_multi`: its weight includes the length of its inner call.
		Wrapper(Box<CachedCall<Nested>>),
		/// Like `batch`.
		Batch(Vec<CachedCall<Nested>>),
		/// Encodes its inner call into a `Vec` and writes that, length prefixed.
		Opaque(Box<OpaqueCall>),
	}

	impl GetDispatchInfo for Nested {
		fn get_dispatch_info(&self) -> DispatchInfo {
			match self {
				Self::Leaf(leaf) => leaf.get_dispatch_info(),
				Self::Wrapper(inner) => {
					let mut info = inner.get_dispatch_info();
					info.call_weight
						.saturating_accrue(Weight::from_parts(inner.encoded_size() as u64, 0));
					// Like a hash of the inner call, which takes its encoding.
					inner.using_encoded(|_| ());
					info
				},
				Self::Batch(calls) => {
					let mut info = DispatchInfo::default();
					for call in calls {
						info.call_weight.saturating_accrue(call.get_dispatch_info().call_weight);
					}
					info
				},
				Self::Opaque(inner) => inner.0.get_dispatch_info(),
			}
		}
	}

	#[derive(Clone, PartialEq, Eq, Debug, Decode, DecodeWithMemTracking, TypeInfo)]
	struct OpaqueCall(CachedCall<Nested>);

	impl Encode for OpaqueCall {
		fn encode_to<T: Output + ?Sized>(&self, dest: &mut T) {
			let mut inner = Vec::new();
			self.0.encode_to(&mut inner);
			// Not the encoding of the inner call, so that a range in the outer buffer would be
			// wrong.
			inner.reverse();
			inner.encode_to(dest);
		}
	}

	fn nested(depth: usize) -> Nested {
		let mut call = Nested::Leaf(Leaf(7));
		for _ in 0..depth {
			call = Nested::Wrapper(Box::new(call.into()));
		}
		call
	}

	/// Every `CachedCall` in `call`, outermost first.
	fn wrappers(call: &Nested) -> Vec<&CachedCall<Nested>> {
		let mut found = Vec::new();
		let mut pending: Vec<&Nested> = alloc::vec![call];
		while let Some(call) = pending.pop() {
			match call {
				Nested::Leaf(_) => {},
				Nested::Wrapper(inner) => {
					found.push(&**inner);
					pending.push(&inner.call);
				},
				Nested::Batch(calls) => {
					for inner in calls {
						found.push(inner);
						pending.push(&inner.call);
					}
				},
				Nested::Opaque(inner) => {
					found.push(&inner.0);
					pending.push(&inner.0.call);
				},
			}
		}
		found
	}

	fn assert_stored_encodings_are_canonical(call: &Nested) {
		for wrapper in wrappers(call) {
			if let Some(stored) = wrapper.stored_encoding() {
				assert_eq!(stored, &wrapper.call.encode()[..]);
			}
		}
	}

	fn buffer(wrapper: &CachedCall<Nested>) -> &Arc<OnceBox<Vec<u8>>> {
		&wrapper.encoding.get().expect("encoded; qed").buffer
	}

	#[test]
	fn dispatch_info_is_computed_once_and_matches_the_call() {
		reset_counters();
		let call = CachedCall::new(Leaf(5));
		let expected = DispatchInfo {
			call_weight: Weight::from_parts(5, 6),
			extension_weight: Weight::zero(),
			class: DispatchClass::Operational,
			pays_fee: Pays::No,
		};
		assert_eq!(call.get_dispatch_info(), expected);
		assert_eq!(call.get_dispatch_info(), expected);
		assert_eq!(weighed(), 1);
	}

	/// A call with an extension weight, which only an extrinsic has.
	#[derive(Encode)]
	struct WithExtensionWeight;

	impl GetDispatchInfo for WithExtensionWeight {
		fn get_dispatch_info(&self) -> DispatchInfo {
			WEIGHED.with(|weighed| weighed.set(weighed.get() + 1));
			DispatchInfo { extension_weight: Weight::from_parts(1, 0), ..Default::default() }
		}
	}

	#[test]
	fn dispatch_info_with_an_extension_weight_is_not_stored() {
		reset_counters();
		let call = CachedCall::new(WithExtensionWeight);
		let expected =
			DispatchInfo { extension_weight: Weight::from_parts(1, 0), ..Default::default() };
		assert_eq!(call.get_dispatch_info(), expected);
		assert!(call.info.get().is_none());
		assert_eq!(call.get_dispatch_info(), expected);
		assert_eq!(weighed(), 2);
	}

	#[test]
	fn nested_calls_are_weighed_and_encoded_once_at_any_depth() {
		for depth in [1, 50] {
			reset_counters();
			let call = CachedCall::new(nested(depth));
			let info = call.get_dispatch_info();
			// Each level asks its inner call again, as a call does when it dispatches it.
			for wrapper in wrappers(&call) {
				assert_eq!(wrapper.get_dispatch_info(), wrapper.call.get_dispatch_info());
				let _ = wrapper.encoded_size();
				wrapper.using_encoded(|_| ());
			}
			assert_eq!(call.get_dispatch_info(), info);
			// The calls above were computed again for the comparison, the stored ones only once.
			reset_counters();
			let _ = call.get_dispatch_info();
			let _ = call.encode();
			for wrapper in wrappers(&call) {
				let _ = wrapper.get_dispatch_info();
				let _ = wrapper.encode();
			}
			assert_eq!((weighed(), encoded()), (0, 0), "depth {depth}");
		}
	}

	#[test]
	fn nested_calls_share_one_buffer() {
		reset_counters();
		let call = CachedCall::new(nested(50));
		let _ = call.get_dispatch_info();
		// The leaf is encoded once for the whole call, and weighed once.
		assert_eq!((weighed(), encoded()), (1, 1));

		let shared = buffer(&call);
		assert_eq!(shared.get().map(Vec::len), Some(call.call.encoded_size()));
		for wrapper in wrappers(&call) {
			assert!(Arc::ptr_eq(buffer(wrapper), shared));
		}
		assert_eq!(call.stored_encoding(), Some(&call.call.encode()[..]));
		assert_stored_encodings_are_canonical(&call);
	}

	#[test]
	fn calls_side_by_side_get_their_own_buffers() {
		let call = Nested::Batch(alloc::vec![nested(2).into(), nested(3).into()]);
		let _ = call.get_dispatch_info();
		let Nested::Batch(calls) = &call else { unreachable!() };
		assert!(!Arc::ptr_eq(buffer(&calls[0]), buffer(&calls[1])));
		for inner in calls {
			assert_eq!(buffer(inner).get().map(Vec::len), Some(inner.call.encoded_size()));
		}
		assert_stored_encodings_are_canonical(&call);

		// A batch in a wrapper shares the buffer of the wrapper.
		let call = CachedCall::new(Nested::Batch(alloc::vec![nested(2).into(), nested(3).into()]));
		let _ = call.get_dispatch_info();
		for wrapper in wrappers(&call) {
			assert!(Arc::ptr_eq(buffer(wrapper), buffer(&call)));
		}
		assert_stored_encodings_are_canonical(&call);
	}

	#[test]
	fn a_call_encoded_before_the_one_around_it_keeps_correct_bytes() {
		let call = CachedCall::new(nested(3));
		let inner = wrappers(&call)[1];
		let _ = inner.encode();
		let _ = call.get_dispatch_info();
		assert!(!Arc::ptr_eq(buffer(inner), buffer(&call)));
		assert_eq!(call.encode(), call.call.encode());
		assert_stored_encodings_are_canonical(&call);
	}

	#[test]
	fn a_call_encoded_into_another_output_records_no_range() {
		let opaque = Nested::Opaque(Box::new(OpaqueCall(nested(2).into())));
		let call = CachedCall::new(Nested::Wrapper(Box::new(opaque.into())));
		let _ = call.get_dispatch_info();
		assert_eq!(call.encode(), call.call.encode());

		let all = wrappers(&call);
		// The wrapper around `Opaque` shares the outer buffer.
		assert!(Arc::ptr_eq(buffer(all[0]), buffer(&call)));
		// The call inside `Opaque` was encoded into a `Vec` of its own.
		let Nested::Opaque(opaque) = &all[0].call else { unreachable!() };
		if let Some(encoding) = opaque.0.encoding.get() {
			assert!(!Arc::ptr_eq(&encoding.buffer, buffer(&call)));
		}
		assert_stored_encodings_are_canonical(&call);
	}

	#[test]
	fn values_built_decoded_or_unwrapped_have_no_encoding() {
		let built = CachedCall::new(nested(2));
		assert!(built.encoding.get().is_none());

		let decoded = CachedCall::<Nested>::decode(&mut &nested(2).encode()[..]).unwrap();
		assert!(decoded.encoding.get().is_none());

		let _ = built.get_dispatch_info();
		assert!(built.encoding.get().is_some());
		let rewrapped = CachedCall::new(built.into_inner());
		assert!(rewrapped.encoding.get().is_none());
		// The nested calls keep their range in the buffer they were encoded into.
		assert_stored_encodings_are_canonical(&rewrapped);
		assert_eq!(rewrapped.encode(), rewrapped.call.encode());
	}

	#[test]
	fn clone_shares_the_encoding_and_equality_ignores_stored_values() {
		let weighed = CachedCall::new(nested(2));
		let untouched = weighed.clone();
		let info = weighed.get_dispatch_info();
		assert_eq!(weighed, untouched);

		let cloned = weighed.clone();
		assert_eq!(cloned.info.get(), Some(&info));
		assert!(Arc::ptr_eq(buffer(&cloned), buffer(&weighed)));
		assert_eq!(untouched.info.get(), None);
		assert!(untouched.encoding.get().is_none());
		assert_eq!(alloc::format!("{weighed:?}"), alloc::format!("{:?}", nested(2)));
	}

	#[test]
	fn encodes_and_decodes_as_the_call() {
		let call = nested(3);
		let weighed = CachedCall::new(call.clone());
		assert_eq!(weighed.size_hint(), call.size_hint());
		assert_eq!(weighed.encode(), call.encode());
		assert_eq!(weighed.size_hint(), call.encoded_size());
		assert_eq!(weighed.encoded_size(), call.encoded_size());
		let boxed = Box::new(weighed.clone());
		assert_eq!(boxed.encoded_size(), call.encoded_size());
		assert_eq!(CachedCall::<Nested>::decode(&mut &call.encode()[..]), Ok(weighed));
		assert_eq!(CachedCall::<Leaf>::encoded_fixed_size(), Leaf::encoded_fixed_size());
	}

	#[test]
	fn decoding_counts_no_nesting_level_for_the_wrapper() {
		// Three boxes, so three levels, with or without the wrapper around the outermost call.
		let encoded = nested(3).encode();
		assert!(Nested::decode_all_with_depth_limit(3, &mut &encoded[..]).is_ok());
		assert!(Nested::decode_all_with_depth_limit(2, &mut &encoded[..]).is_err());
		assert!(CachedCall::<Nested>::decode_all_with_depth_limit(3, &mut &encoded[..]).is_ok());
		assert!(CachedCall::<Nested>::decode_all_with_depth_limit(2, &mut &encoded[..]).is_err());
	}

	#[test]
	fn metadata_is_the_one_of_the_call() {
		assert_eq!(
			scale_info::meta_type::<CachedCall<Nested>>(),
			scale_info::meta_type::<Nested>()
		);
		assert_eq!(CachedCall::<Nested>::type_info(), Nested::type_info());
	}

	#[test]
	fn is_send_and_sync() {
		fn assert_send_sync<T: Send + Sync>() {}
		assert_send_sync::<CachedCall<Nested>>();
	}
}
