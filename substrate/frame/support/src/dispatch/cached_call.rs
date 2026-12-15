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

//! A call that caches its dispatch info and the bytes it was decoded from.
//!
//! # Example
//!
//! The sections below explain this module with the following call of an extrinsic:
//!
//! ```text
//! batch([remark, as_derivative(remark)])
//! ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ top-level call
//!        ------  ---------------------
//!        |       |             ------ nested, but not direct: held by `as_derivative`
//!        |       direct nested call
//!        direct nested call
//! ```
//!
//! `utility::batch` takes its calls as `Vec<CachedCall<RuntimeCall>>` and
//! `utility::as_derivative` takes its call as `Box<CachedCall<RuntimeCall>>`, so each nested call
//! is held in a [`CachedCall`].
//!
//! # Terminology
//!
//! - The *top-level call* is the `RuntimeCall` that isn't inside another one, i.e. the call of the
//!   extrinsic: the batch. It is a [`CachedCall`] only in a runtime that opts in, see
//!   [Extrinsics](#extrinsics).
//! - The *nested calls* of a call are all the calls inside it, at any depth: the batch has three.
//! - The *direct nested calls* of a call are the nested calls it holds itself, not through another
//!   call: the batch has two, `as_derivative` has one.
//! - An *outermost* [`CachedCall`] is one that is not decoded inside another [`CachedCall`]. It
//!   owns a *buffer* with the bytes it was decoded from. Every [`CachedCall`] decoded inside it
//!   only keeps the *range* of its own bytes in that buffer: their start (inclusive) and end
//!   (exclusive) index.
//!
//! With `System` at pallet index 0, `Utility` at 1 and empty remarks, the batch is encoded in 13
//! bytes:
//!
//! ```text
//! index:  0  1  2  3  4  5  6  7  8  9 10 11 12
//! bytes: 01 00 08 00 00 00 01 01 00 00 00 00 00
//!        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ batch: 0..13
//!                 ^^^^^^^^ first remark: 3..6
//!                          ^^^^^^^^^^^^^^^^^^^^ as_derivative: 6..13
//!                                      ^^^^^^^^ second remark: 10..13
//! ```
//!
//! `01 00` is `Utility::batch`, followed by `08`, its number of calls as a compact. Each
//! `00 00 00` is `System::remark` with an empty remark. `01 01` is `Utility::as_derivative`,
//! followed by `00 00`, its `u16` index.
//!
//! # Why
//!
//! The weight of the batch is the sum of the weights of its direct nested calls, so weighing the
//! batch weighs `as_derivative`, which weighs the second remark. Dispatching the batch weighs its
//! calls again, and so does `as_derivative`. Some calls also need the encoding of their direct
//! nested calls: `multisig::as_multi` hashes it, and others weigh it by its length. Encoding
//! `as_derivative` encodes the second remark too. Without a cache, every level of nesting weighs
//! and encodes everything below it again, so the cost grows with the depth of the nesting times
//! the size of the calls.
//!
//! # Dispatch info
//!
//! A [`CachedCall`] computes the dispatch info of its call the first time it is asked for it, and
//! returns the stored one afterwards. In the example, each remark and `as_derivative` are weighed
//! once, however often the batch and `as_derivative` ask for their weight.
//!
//! # Bytes
//!
//! A decoded [`CachedCall`] keeps the bytes its call was decoded from, and encoding it writes
//! exactly these bytes. The outermost [`CachedCall`] copies the bytes it reads into its buffer
//! while its call is decoded, and every [`CachedCall`] decoded inside it notes where its call
//! starts and ends in that buffer. A call is kept in memory once, however deep it is nested.
//!
//! In a runtime that doesn't opt in, the batch is a plain `RuntimeCall`, so both of its direct
//! nested calls are outermost:
//!
//! - The first remark owns `00 00 00`, at `0..3`.
//! - `as_derivative` owns `01 01 00 00 00 00 00`, at `0..7`. The second remark keeps `4..7` of that
//!   buffer.
//!
//! In a runtime that opts in, the batch is the outermost [`CachedCall`] and owns all 13 bytes. The
//! first remark keeps `3..6`, `as_derivative` keeps `6..13` and the second remark keeps `10..13`.
//!
//! The bytes are the ones the call was decoded from, not those `Call::encode` would write. They
//! differ for a call whose decoding accepts more than one encoding of the same value, e.g. a
//! `BTreeSet` given unsorted. A [`CachedCall`] built with [`CachedCall::new`] has no bytes and
//! encodes its call.
//!
//! # Decoding through another input
//!
//! A [`CachedCall`] takes a range of the outer buffer only if it is decoded from the same input as
//! the outermost [`CachedCall`], which it tells by the address and the type of the input. `Box`,
//! `Vec`, `Option` and derived `Decode` implementations pass the input on, so in the example the
//! second remark is decoded from the input of `as_derivative`.
//!
//! A `Decode` implementation may also decode a nested call from an input of its own, e.g. from a
//! `Vec` it read first, like `WrapperOpaque`, or through a wrapper around the input. The
//! [`CachedCall`] decoded from it is then outermost and owns a buffer with the bytes it read from
//! that input. Its bytes are correct, and they are also in the buffer of the outer call.
//!
//! # Extrinsics
//!
//! A runtime can opt in to make the top-level call a [`CachedCall`] too, so that its dispatch info
//! is computed once and its nested calls share its buffer. Its extrinsic type is then
//! `UncheckedExtrinsic<Address, CachedCall<RuntimeCall>, Signature, TxExtension>`, and it gives
//! [`CachedCallValidator<Runtime>`](CachedCallValidator) to `frame_executive::Executive` as its
//! unsigned validator.
//!
//! Each transaction extension of the runtime has to be implemented for the top-level call. The
//! extensions of FRAME are implemented for any call that dispatches with the runtime's origin. A
//! [`CachedCall`] implements [`IsSubType`] and [`CheckIfFeeless`] as its call does, so an
//! extension that only matches on the call of a pallet needs nothing else. An extension that
//! passes the `RuntimeCall` on to something else borrows it from the top-level call through
//! [`Borrow`], which both `RuntimeCall` and [`CachedCall`] implement.
//!
//! # Building calls
//!
//! `#[pallet::call]` and `construct_runtime!` implement `From` for `CachedCall<RuntimeCall>` from
//! a pallet call and from a `RuntimeCall`, so with a concrete runtime the example is built
//! with `.into()`:
//!
//! ```ignore
//! let remark = || RuntimeCall::from(SystemCall::remark { remark: vec![] });
//! let as_derivative = UtilityCall::as_derivative { index: 0, call: Box::new(remark().into()) };
//! let as_derivative = RuntimeCall::from(as_derivative);
//! let call = UtilityCall::batch { calls: vec![remark().into(), as_derivative.into()] };
//! ```
//!
//! Code that is generic over the runtime uses [`CachedCall::new`]. A [`CachedCall`] derefs to its
//! call, and [`CachedCall::into_inner`] takes the call out.

use super::{CheckIfFeeless, DispatchInfo, DispatchResultWithPostInfo, GetDispatchInfo};
use crate::traits::{IsSubType, UnfilteredDispatchable};
use alloc::{boxed::Box, rc::Rc, sync::Arc, vec::Vec};
use codec::{
	Decode, DecodeWithMemTracking, Encode, EncodeLike, Error, Input, MaxEncodedLen, Output,
};
use core::{any::type_name, borrow::Borrow, cell::Cell, fmt, marker::PhantomData, ops::Deref};
use once_cell::race::OnceBox;
use scale_info::TypeInfo;
use sp_runtime::{
	traits::Dispatchable,
	transaction_validity::{TransactionSource, TransactionValidity, TransactionValidityError},
	DispatchResultWithInfo,
};
use sp_weights::Weight;

/// A call that is weighed at most once and is encoded as the bytes it was decoded from.
///
/// A dispatchable takes its direct nested calls as `CachedCall`s, e.g.
/// `Box<CachedCall<<T as Config>::RuntimeCall>>`. It can then ask for their weight and encoding as
/// often as it needs, without the cost growing with the depth of the nesting. See the
/// [module documentation](self) for an example.
///
/// `CachedCall<Call>` decodes and is described in the metadata exactly as `Call`. The call is
/// immutable while wrapped, and its dispatch info is the one computed when it was first asked for.
pub struct CachedCall<Call> {
	call: Call,
	/// The dispatch info of the call, once it has been asked for.
	info: OnceBox<DispatchInfo>,
	/// Where the bytes the call was decoded from are, if it was decoded.
	encoding: Option<Encoding>,
}

impl<Call> CachedCall<Call> {
	/// Wrap `call`. It is weighed when first asked for. It has no bytes, so it is encoded whenever
	/// it is encoded.
	pub fn new(call: Call) -> Self {
		Self { call, info: OnceBox::new(), encoding: None }
	}

	/// The wrapped call.
	pub fn into_inner(self) -> Call {
		self.call
	}

	/// The bytes the call was decoded from, if it was decoded.
	fn cached_call_encoding(&self) -> Option<&[u8]> {
		self.encoding.as_ref().and_then(Encoding::bytes)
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

impl<Call> Borrow<Call> for CachedCall<Call> {
	fn borrow(&self) -> &Call {
		&self.call
	}
}

impl<Call: IsSubType<T>, T> IsSubType<T> for CachedCall<Call> {
	fn is_sub_type(&self) -> Option<&T> {
		self.call.is_sub_type()
	}
}

impl<Call: CheckIfFeeless> CheckIfFeeless for CachedCall<Call> {
	type Origin = Call::Origin;

	fn is_feeless(&self, origin: &Self::Origin) -> bool {
		self.call.is_feeless(origin)
	}
}

impl<Call: Clone> Clone for CachedCall<Call> {
	fn clone(&self) -> Self {
		let info = OnceBox::new();
		if let Some(value) = self.info.get() {
			let _ = info.set(Box::new(*value));
		}
		Self { call: self.call.clone(), info, encoding: self.encoding.clone() }
	}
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

impl<Call: GetDispatchInfo> GetDispatchInfo for CachedCall<Call> {
	fn get_dispatch_info(&self) -> DispatchInfo {
		if let Some(info) = self.info.get() {
			return *info;
		}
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
		match &self.encoding {
			Some(encoding) => encoding.len(),
			None => self.call.size_hint(),
		}
	}

	fn encode_to<T: Output + ?Sized>(&self, dest: &mut T) {
		match self.cached_call_encoding() {
			Some(encoded) => dest.write(encoded),
			None => self.call.encode_to(dest),
		}
	}

	fn encode(&self) -> Vec<u8> {
		match self.cached_call_encoding() {
			Some(encoded) => encoded.to_vec(),
			None => self.call.encode(),
		}
	}

	fn using_encoded<R, F: FnOnce(&[u8]) -> R>(&self, f: F) -> R {
		match self.cached_call_encoding() {
			Some(encoded) => f(encoded),
			None => self.call.using_encoded(f),
		}
	}

	fn encoded_size(&self) -> usize {
		match self.cached_call_encoding() {
			Some(encoded) => encoded.len(),
			None => self.call.encoded_size(),
		}
	}
}

impl<Call: Encode> EncodeLike for CachedCall<Call> {}
impl<Call: Encode> EncodeLike<Call> for CachedCall<Call> {}

impl<Call: Decode> Decode for CachedCall<Call> {
	fn decode<I: Input>(input: &mut I) -> Result<Self, Error> {
		// Take a range of the outer buffer only when decoding from the input of the outermost
		// `CachedCall`; any other input may give bytes that are not in that buffer. See "Decoding
		// through another input" in the module documentation.
		let address = (input as *const I).cast::<()>();
		let shared = recording::with(|recording| {
			(recording.input == address && recording.input_type == type_name::<I>())
				.then(|| (recording.position.clone(), recording.buffer.clone()))
		})
		.flatten();

		// The bytes of this call are part of the outer buffer.
		if let Some((position, buffer)) = shared {
			let start = position.get();
			let call = Call::decode(input)?;
			let end = position.get();
			return Ok(Self::decoded(call, Encoding { buffer, start, end }));
		}

		let position = Rc::new(Cell::new(0));
		let buffer = Arc::new(OnceBox::new());
		let mut recording_input =
			RecordingInput { inner: input, bytes: Vec::new(), position: position.clone() };
		let mut recording = Recording {
			input: (&recording_input as *const RecordingInput).cast(),
			input_type: type_name::<RecordingInput>(),
			position,
			buffer: buffer.clone(),
		};
		let call = recording::using(&mut recording, || Call::decode(&mut recording_input))?;
		let end = recording_input.bytes.len();
		let _ = buffer.set(Box::new(recording_input.bytes));
		Ok(Self::decoded(call, Encoding { buffer, start: 0, end }))
	}

	fn skip<I: Input>(input: &mut I) -> Result<(), Error> {
		Call::skip(input)
	}

	fn encoded_fixed_size() -> Option<usize> {
		Call::encoded_fixed_size()
	}
}

impl<Call> CachedCall<Call> {
	fn decoded(call: Call, encoding: Encoding) -> Self {
		Self { call, info: OnceBox::new(), encoding: Some(encoding) }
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

/// Validates unsigned extrinsics whose top-level call is a [`CachedCall`], by passing the call it
/// wraps to `V`.
///
/// A runtime that opts in gives `CachedCallValidator<Runtime>` to `frame_executive::Executive` as
/// its unsigned validator, see [Extrinsics](self#extrinsics).
pub struct CachedCallValidator<V>(PhantomData<V>);

#[allow(deprecated)]
impl<V: sp_runtime::traits::ValidateUnsigned> sp_runtime::traits::ValidateUnsigned
	for CachedCallValidator<V>
{
	type Call = CachedCall<V::Call>;

	fn pre_dispatch(call: &Self::Call) -> Result<(), TransactionValidityError> {
		V::pre_dispatch(call)
	}

	fn validate_unsigned(source: TransactionSource, call: &Self::Call) -> TransactionValidity {
		V::validate_unsigned(source, call)
	}
}

/// The range of a call's bytes in the buffer of the outermost [`CachedCall`] it was decoded in.
#[derive(Clone)]
struct Encoding {
	/// Set once the call of the outermost [`CachedCall`] has been decoded.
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

/// The input the outermost [`CachedCall`] is being decoded from, while it copies the bytes it
/// reads into its buffer.
struct Recording {
	/// The address of the [`RecordingInput`], to tell it from other inputs.
	input: *const (),
	/// The type of the [`RecordingInput`], to tell it from another input at the same address.
	input_type: &'static str,
	/// The number of bytes read from the [`RecordingInput`] so far.
	position: Rc<Cell<usize>>,
	/// The buffer of the outermost [`CachedCall`].
	buffer: Arc<OnceBox<Vec<u8>>>,
}

environmental::environmental!(recording: Recording);

/// The input of the outermost [`CachedCall`]: reads from `inner` and keeps a copy of every byte
/// read.
///
/// The input is a trait object, so that a call decoded from a `RecordingInput` does not
/// instantiate the decoding for a `RecordingInput` of a `RecordingInput`, and so on.
struct RecordingInput<'a> {
	inner: &'a mut dyn Input,
	bytes: Vec<u8>,
	position: Rc<Cell<usize>>,
}

impl Input for RecordingInput<'_> {
	fn remaining_len(&mut self) -> Result<Option<usize>, Error> {
		self.inner.remaining_len()
	}

	fn read(&mut self, into: &mut [u8]) -> Result<(), Error> {
		self.inner.read(into)?;
		self.bytes.extend_from_slice(into);
		self.position.set(self.bytes.len());
		Ok(())
	}

	fn read_byte(&mut self) -> Result<u8, Error> {
		let byte = self.inner.read_byte()?;
		self.bytes.push(byte);
		self.position.set(self.bytes.len());
		Ok(byte)
	}

	fn descend_ref(&mut self) -> Result<(), Error> {
		self.inner.descend_ref()
	}

	fn ascend_ref(&mut self) {
		self.inner.ascend_ref()
	}

	fn on_before_alloc_mem(&mut self, size: usize) -> Result<(), Error> {
		self.inner.on_before_alloc_mem(size)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::dispatch::{DispatchClass, Pays};
	use alloc::{boxed::Box, collections::BTreeSet};
	use codec::{DecodeLimit, DecodeWithMemLimit};

	std::thread_local! {
		/// How often a [`Leaf`] was weighed on this thread.
		static WEIGHED: Cell<usize> = const { Cell::new(0) };
		/// How often a [`Leaf`] was encoded on this thread.
		static ENCODED: Cell<usize> = const { Cell::new(0) };
	}

	fn counters() -> (usize, usize) {
		(WEIGHED.with(Cell::get), ENCODED.with(Cell::get))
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
		/// Decodes its inner call from a `Vec` of its own.
		Opaque(Box<OpaqueCall>),
		/// Decodes elements in any order, and encodes them sorted.
		Set(BTreeSet<u8>),
		/// Decodes its inner call through an input at the same address as its own.
		Flipped(Box<FlippedCall>),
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
				Self::Flipped(inner) => inner.0.get_dispatch_info(),
				Self::Set(_) => DispatchInfo::default(),
			}
		}
	}

	impl IsSubType<Leaf> for Nested {
		fn is_sub_type(&self) -> Option<&Leaf> {
			match self {
				Self::Leaf(leaf) => Some(leaf),
				_ => None,
			}
		}
	}

	impl CheckIfFeeless for Nested {
		type Origin = u64;

		fn is_feeless(&self, origin: &u64) -> bool {
			matches!(self, Self::Leaf(Leaf(weight)) if weight == origin)
		}
	}

	#[derive(Clone, PartialEq, Eq, Debug, TypeInfo)]
	struct OpaqueCall(CachedCall<Nested>);

	impl Encode for OpaqueCall {
		fn encode_to<T: Output + ?Sized>(&self, dest: &mut T) {
			self.0.encode().encode_to(dest);
		}
	}

	impl Decode for OpaqueCall {
		fn decode<I: Input>(input: &mut I) -> Result<Self, Error> {
			let bytes = Vec::<u8>::decode(input)?;
			CachedCall::decode(&mut &bytes[..]).map(Self)
		}
	}

	impl DecodeWithMemTracking for OpaqueCall {}

	/// An input that flips every bit it reads from the input it wraps. It has the same address as
	/// that input, but another type.
	#[repr(transparent)]
	struct FlippingInput<I>(I);

	impl<I: Input> Input for FlippingInput<I> {
		fn remaining_len(&mut self) -> Result<Option<usize>, Error> {
			self.0.remaining_len()
		}

		fn read(&mut self, into: &mut [u8]) -> Result<(), Error> {
			self.0.read(into)?;
			into.iter_mut().for_each(|byte| *byte = !*byte);
			Ok(())
		}

		fn descend_ref(&mut self) -> Result<(), Error> {
			self.0.descend_ref()
		}

		fn ascend_ref(&mut self) {
			self.0.ascend_ref()
		}

		fn on_before_alloc_mem(&mut self, size: usize) -> Result<(), Error> {
			self.0.on_before_alloc_mem(size)
		}
	}

	/// A call written with every bit flipped. It holds a `Leaf`, so that decoding it doesn't wrap
	/// a `FlippingInput` in another one without end.
	#[derive(Clone, PartialEq, Eq, Debug, TypeInfo)]
	struct FlippedCall(CachedCall<Leaf>);

	impl Encode for FlippedCall {
		fn encode_to<T: Output + ?Sized>(&self, dest: &mut T) {
			let flipped: Vec<u8> = self.0.encode().iter().map(|byte| !byte).collect();
			dest.write(&flipped);
		}
	}

	impl Decode for FlippedCall {
		fn decode<I: Input>(input: &mut I) -> Result<Self, Error> {
			// SAFETY: `FlippingInput<I>` is `repr(transparent)` over `I`, so both have the same
			// layout, and the new reference borrows `input` for as long as it is used.
			let flipping = unsafe { &mut *(input as *mut I).cast::<FlippingInput<I>>() };
			CachedCall::decode(flipping).map(Self)
		}
	}

	impl DecodeWithMemTracking for FlippedCall {}

	fn nested(depth: usize) -> Nested {
		let mut call = Nested::Leaf(Leaf(7));
		for _ in 0..depth {
			call = Nested::Wrapper(Box::new(CachedCall::new(call)));
		}
		call
	}

	fn decode(call: &Nested) -> CachedCall<Nested> {
		CachedCall::decode(&mut &call.encode()[..]).expect("encoded by `Nested`; qed")
	}

	/// Every `CachedCall` in `call`, outermost first.
	fn wrappers(call: &Nested) -> Vec<&CachedCall<Nested>> {
		let mut found = Vec::new();
		let mut pending: Vec<&Nested> = alloc::vec![call];
		while let Some(call) = pending.pop() {
			match call {
				Nested::Leaf(_) | Nested::Set(_) => {},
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
				Nested::Flipped(_) => {},
			}
		}
		found
	}

	fn buffer(call: &CachedCall<Nested>) -> &Arc<OnceBox<Vec<u8>>> {
		&call.encoding.as_ref().expect("decoded; qed").buffer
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
		assert_eq!(counters().0, 1);
	}

	/// A call with an extension weight, which only an extrinsic has.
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
		assert_eq!(counters().0, 2);
	}

	#[test]
	fn decoded_calls_are_weighed_once_and_never_encoded_at_any_depth() {
		for depth in [1, 50] {
			let call = decode(&nested(depth));
			reset_counters();
			let info = call.get_dispatch_info();
			assert_eq!(counters(), (1, 0), "depth {depth}");
			// Each level asks its inner call again, as a call does when it dispatches it.
			for wrapper in wrappers(&call) {
				let _ = wrapper.get_dispatch_info();
				let _ = wrapper.encoded_size();
				let _ = wrapper.encode();
				wrapper.using_encoded(|_| ());
			}
			assert_eq!(call.get_dispatch_info(), info);
			let _ = call.encode();
			assert_eq!(counters(), (1, 0), "depth {depth}");
		}
	}

	#[test]
	fn nested_calls_share_the_buffer_of_the_outermost() {
		let original = nested(50);
		let call = decode(&original);
		let shared = buffer(&call);
		assert_eq!(shared.get(), Some(&original.encode()));
		for wrapper in wrappers(&call) {
			assert!(Arc::ptr_eq(buffer(wrapper), shared));
			assert_eq!(wrapper.cached_call_encoding(), Some(&wrapper.call.encode()[..]));
		}
	}

	#[test]
	fn calls_side_by_side_get_their_own_buffers() {
		let original =
			Nested::Batch(alloc::vec![CachedCall::new(nested(2)), CachedCall::new(nested(3))]);
		let call = Nested::decode(&mut &original.encode()[..]).unwrap();
		let Nested::Batch(calls) = &call else { unreachable!() };
		assert!(!Arc::ptr_eq(buffer(&calls[0]), buffer(&calls[1])));
		for inner in calls {
			assert_eq!(buffer(inner).get(), Some(&inner.call.encode()));
		}

		// A batch in a wrapper shares the buffer of the wrapper.
		let call = decode(&original);
		for wrapper in wrappers(&call) {
			assert!(Arc::ptr_eq(buffer(wrapper), buffer(&call)));
		}
	}

	#[test]
	fn a_call_decoded_from_another_input_gets_its_own_buffer() {
		let original = Nested::Wrapper(Box::new(CachedCall::new(Nested::Opaque(Box::new(
			OpaqueCall(CachedCall::new(nested(2))),
		)))));
		let call = decode(&original);
		assert_eq!(call.encode(), original.encode());

		let all = wrappers(&call);
		// The wrapper around `Opaque` shares the outer buffer.
		assert!(Arc::ptr_eq(buffer(all[0]), buffer(&call)));
		// The call inside `Opaque` was decoded from a `Vec` of its own.
		let Nested::Opaque(opaque) = &all[0].call else { unreachable!() };
		assert!(!Arc::ptr_eq(buffer(&opaque.0), buffer(&call)));
		assert_eq!(opaque.0.encode(), nested(2).encode());
		for wrapper in all {
			assert_eq!(wrapper.cached_call_encoding(), Some(&wrapper.call.encode()[..]));
		}
	}

	#[test]
	fn a_call_decoded_from_an_input_at_the_same_address_of_another_type_gets_its_own_buffer() {
		let original = Nested::Wrapper(Box::new(CachedCall::new(Nested::Flipped(Box::new(
			FlippedCall(CachedCall::new(Leaf(7))),
		)))));
		let call = decode(&original);
		assert_eq!(call.encode(), original.encode());

		let all = wrappers(&call);
		// The wrapper around `Flipped` shares the outer buffer, which holds the flipped bytes.
		assert!(Arc::ptr_eq(buffer(all[0]), buffer(&call)));
		// The call inside `Flipped` read the outer call's input through a `FlippingInput` at the
		// same address. Sharing the outer buffer would give it the flipped bytes.
		let Nested::Flipped(flipped) = &all[0].call else { unreachable!() };
		let flipped_buffer = &flipped.0.encoding.as_ref().expect("decoded; qed").buffer;
		assert!(!Arc::ptr_eq(flipped_buffer, buffer(&call)));
		assert_eq!(flipped.0.cached_call_encoding(), Some(&Leaf(7).encode()[..]));
		for wrapper in all {
			assert_eq!(wrapper.cached_call_encoding(), Some(&wrapper.call.encode()[..]));
		}
	}

	#[test]
	fn decoded_bytes_are_kept_as_they_are() {
		// `Wrapper(Set([2, 1]))`: the elements are not sorted.
		let unsorted = [1, 4, 0x08, 2, 1];
		let call = CachedCall::<Nested>::decode(&mut &unsorted[..]).unwrap();
		assert_eq!(call.encode(), unsorted);
		let Nested::Wrapper(inner) = &call.call else { unreachable!() };
		assert_eq!(inner.encode(), unsorted[1..]);
		// Encoding the decoded value instead sorts them.
		assert_eq!(inner.call.encode(), [4, 0x08, 1, 2]);
	}

	#[test]
	fn a_built_call_encodes_its_call() {
		let call = CachedCall::new(nested(2));
		assert!(call.encoding.is_none());
		let expected = nested(2).encode();
		reset_counters();
		assert_eq!(call.encode(), expected);
		assert_eq!(call.encode(), expected);
		// Its leaf is encoded every time.
		assert_eq!(counters().1, 2);

		let decoded = decode(&nested(2));
		let rebuilt = CachedCall::new(decoded.into_inner());
		assert!(rebuilt.encoding.is_none());
		assert_eq!(rebuilt.encode(), nested(2).encode());
	}

	#[test]
	fn a_failed_decode_records_nothing() {
		let mut encoded = nested(3).encode();
		encoded.truncate(encoded.len() - 1);
		assert!(CachedCall::<Nested>::decode(&mut &encoded[..]).is_err());
		assert!(recording::with(|_| ()).is_none());
	}

	#[test]
	fn clone_shares_the_bytes_and_equality_ignores_cached_values() {
		let decoded = decode(&nested(2));
		let untouched = decoded.clone();
		let info = decoded.get_dispatch_info();
		assert_eq!(decoded, untouched);
		assert_eq!(untouched.info.get(), None);

		let cloned = decoded.clone();
		assert_eq!(cloned.info.get(), Some(&info));
		assert!(Arc::ptr_eq(buffer(&cloned), buffer(&decoded)));
		assert_eq!(alloc::format!("{decoded:?}"), alloc::format!("{:?}", nested(2)));
	}

	#[test]
	fn is_sub_type_and_is_feeless_are_the_ones_of_the_call() {
		let leaf = CachedCall::new(Nested::Leaf(Leaf(7)));
		assert_eq!(IsSubType::<Leaf>::is_sub_type(&leaf), Some(&Leaf(7)));
		assert!(leaf.is_feeless(&7));
		assert!(!leaf.is_feeless(&8));

		let wrapper = CachedCall::new(nested(1));
		assert_eq!(IsSubType::<Leaf>::is_sub_type(&wrapper), None);
		assert!(!wrapper.is_feeless(&7));
	}

	#[test]
	fn encodes_and_decodes_as_the_call() {
		let call = nested(3);
		let built = CachedCall::new(call.clone());
		assert_eq!(built.size_hint(), call.size_hint());
		assert_eq!(built.encode(), call.encode());
		assert_eq!(built.encoded_size(), call.encoded_size());

		let decoded = decode(&call);
		assert_eq!(decoded, built);
		assert_eq!(decoded.size_hint(), call.encoded_size());
		assert_eq!(decoded.encoded_size(), call.encoded_size());
		let boxed = Box::new(decoded);
		assert_eq!(boxed.encoded_size(), call.encoded_size());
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
	fn decoding_respects_the_memory_limit_of_the_call() {
		let batch = Nested::Batch((0..20).map(|_| CachedCall::new(nested(1))).collect());
		let encoded = batch.encode();
		for limit in [0, 100, 1_000, 10_000, 100_000] {
			assert_eq!(
				Nested::decode_with_mem_limit(&mut &encoded[..], limit).is_ok(),
				CachedCall::<Nested>::decode_with_mem_limit(&mut &encoded[..], limit).is_ok(),
				"limit {limit}",
			);
		}
		assert!(CachedCall::<Nested>::decode_with_mem_limit(&mut &encoded[..], 100).is_err());
		assert!(CachedCall::<Nested>::decode_with_mem_limit(&mut &encoded[..], 100_000).is_ok());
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
