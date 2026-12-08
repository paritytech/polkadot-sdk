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

//! A call that remembers its dispatch info and its encoded length.

use super::{DispatchClass, DispatchInfo, DispatchResultWithPostInfo, GetDispatchInfo, Pays};
use crate::traits::UnfilteredDispatchable;
use alloc::vec::Vec;
use codec::{
	Decode, DecodeWithMemTracking, Encode, EncodeLike, Error, Input, MaxEncodedLen, Output,
};
use core::{
	fmt,
	ops::Deref,
	sync::atomic::{AtomicU64, Ordering},
};
use scale_info::TypeInfo;
use sp_runtime::{traits::Dispatchable, DispatchResultWithInfo};
use sp_weights::Weight;

/// A call that is weighed at most once.
///
/// The weight of a call that holds other calls is the sum over everything nested in it, so
/// computing it takes time proportional to the size of the call. `Weighed` computes the dispatch
/// info the first time [`GetDispatchInfo::get_dispatch_info`] is asked and returns the stored
/// value afterwards, and does the same for [`Encode::encoded_size`].
///
/// A dispatchable that takes a call as an argument should take it as `Weighed`, for example
/// `Box<Weighed<<T as Config>::RuntimeCall>>`. The weight of the dispatchable can then use the
/// weight of the inner call, and the dispatchable can ask for it again when dispatching the inner
/// call, without the cost growing with how deep calls are nested.
///
/// `Weighed<Call>` encodes, decodes and is described in the metadata exactly as `Call`. The call
/// is immutable while wrapped, so the stored values stay those of the call. They reflect the
/// state at the time they were first asked for.
pub struct Weighed<Call> {
	call: Call,
	stored: Stored,
}

impl<Call> Weighed<Call> {
	/// Wrap `call`. Nothing is computed until it is asked for.
	pub fn new(call: Call) -> Self {
		Self { call, stored: Stored::empty() }
	}

	/// The wrapped call.
	pub fn into_inner(self) -> Call {
		self.call
	}
}

impl<Call> From<Call> for Weighed<Call> {
	fn from(call: Call) -> Self {
		Self::new(call)
	}
}

impl<Call> Deref for Weighed<Call> {
	type Target = Call;

	fn deref(&self) -> &Call {
		&self.call
	}
}

impl<Call> AsRef<Call> for Weighed<Call> {
	fn as_ref(&self) -> &Call {
		&self.call
	}
}

impl<Call: Clone> Clone for Weighed<Call> {
	fn clone(&self) -> Self {
		Self { call: self.call.clone(), stored: self.stored.clone() }
	}
}

impl<Call: PartialEq> PartialEq for Weighed<Call> {
	fn eq(&self, other: &Self) -> bool {
		self.call == other.call
	}
}

impl<Call: Eq> Eq for Weighed<Call> {}

impl<Call: fmt::Debug> fmt::Debug for Weighed<Call> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.call.fmt(f)
	}
}

impl<Call: GetDispatchInfo> GetDispatchInfo for Weighed<Call> {
	fn get_dispatch_info(&self) -> DispatchInfo {
		if let Some(info) = self.stored.info() {
			return info;
		}
		let info = self.call.get_dispatch_info();
		self.stored.set_info(&info);
		info
	}
}

impl<Call: Dispatchable> Dispatchable for Weighed<Call> {
	type RuntimeOrigin = Call::RuntimeOrigin;
	type Config = Call::Config;
	type Info = Call::Info;
	type PostInfo = Call::PostInfo;

	fn dispatch(self, origin: Self::RuntimeOrigin) -> DispatchResultWithInfo<Self::PostInfo> {
		self.call.dispatch(origin)
	}
}

impl<Call: UnfilteredDispatchable> UnfilteredDispatchable for Weighed<Call> {
	type RuntimeOrigin = Call::RuntimeOrigin;

	fn dispatch_bypass_filter(self, origin: Self::RuntimeOrigin) -> DispatchResultWithPostInfo {
		self.call.dispatch_bypass_filter(origin)
	}
}

impl<Call: Encode> Encode for Weighed<Call> {
	fn size_hint(&self) -> usize {
		self.stored.encoded_size().unwrap_or_else(|| self.call.size_hint())
	}

	fn encode_to<T: Output + ?Sized>(&self, dest: &mut T) {
		self.call.encode_to(dest)
	}

	fn encode(&self) -> Vec<u8> {
		let encoded = self.call.encode();
		self.stored.set_encoded_size(encoded.len());
		encoded
	}

	fn using_encoded<R, F: FnOnce(&[u8]) -> R>(&self, f: F) -> R {
		self.call.using_encoded(|encoded| {
			self.stored.set_encoded_size(encoded.len());
			f(encoded)
		})
	}

	fn encoded_size(&self) -> usize {
		if let Some(encoded_size) = self.stored.encoded_size() {
			return encoded_size;
		}
		let encoded_size = self.call.encoded_size();
		self.stored.set_encoded_size(encoded_size);
		encoded_size
	}
}

impl<Call: Encode> EncodeLike for Weighed<Call> {}
impl<Call: Encode> EncodeLike<Call> for Weighed<Call> {}

impl<Call: Decode> Decode for Weighed<Call> {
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

impl<Call: DecodeWithMemTracking> DecodeWithMemTracking for Weighed<Call> {}

impl<Call: MaxEncodedLen> MaxEncodedLen for Weighed<Call> {
	fn max_encoded_len() -> usize {
		Call::max_encoded_len()
	}
}

impl<Call: TypeInfo + 'static> TypeInfo for Weighed<Call> {
	type Identity = Call::Identity;

	fn type_info() -> scale_info::Type {
		Call::type_info()
	}
}

/// The dispatch info and the encoded size of a call, each written at most once per distinct value.
///
/// Atomics make the call that holds them `Sync` without locking. Two threads that fill them at
/// the same time write the values of the same call.
struct Stored {
	call_ref_time: AtomicU64,
	call_proof_size: AtomicU64,
	/// Flags in the high bits and the encoded size plus one in the low 32 bits.
	state: AtomicU64,
}

impl Stored {
	/// The weight fields hold a value.
	const INFO_FILLED: u64 = 1 << 63;
	const PAYS_NO: u64 = 1 << 62;
	const CLASS_SHIFT: u32 = 60;
	const CLASS_MASK: u64 = 0b11;
	const ENCODED_SIZE_MASK: u64 = u32::MAX as u64;

	fn empty() -> Self {
		Self {
			call_ref_time: AtomicU64::new(0),
			call_proof_size: AtomicU64::new(0),
			state: AtomicU64::new(0),
		}
	}

	fn info(&self) -> Option<DispatchInfo> {
		let state = self.state.load(Ordering::Acquire);
		if state & Self::INFO_FILLED == 0 {
			return None;
		}
		let class = match (state >> Self::CLASS_SHIFT) & Self::CLASS_MASK {
			0 => DispatchClass::Normal,
			1 => DispatchClass::Operational,
			_ => DispatchClass::Mandatory,
		};
		let pays_fee = if state & Self::PAYS_NO == 0 { Pays::Yes } else { Pays::No };
		Some(DispatchInfo {
			call_weight: Weight::from_parts(
				self.call_ref_time.load(Ordering::Relaxed),
				self.call_proof_size.load(Ordering::Relaxed),
			),
			extension_weight: Weight::zero(),
			class,
			pays_fee,
		})
	}

	/// Store `info`. An info with an extension weight is not stored: a call has none, only an
	/// extrinsic does.
	fn set_info(&self, info: &DispatchInfo) {
		if info.extension_weight != Weight::zero() {
			return;
		}
		let class = match info.class {
			DispatchClass::Normal => 0,
			DispatchClass::Operational => 1,
			DispatchClass::Mandatory => 2,
		};
		let pays_no = match info.pays_fee {
			Pays::Yes => 0,
			Pays::No => Self::PAYS_NO,
		};
		self.call_ref_time.store(info.call_weight.ref_time(), Ordering::Relaxed);
		self.call_proof_size.store(info.call_weight.proof_size(), Ordering::Relaxed);
		self.add_to_state(Self::INFO_FILLED | pays_no | (class << Self::CLASS_SHIFT));
	}

	/// Set `bits` in the state.
	///
	/// A load and a store, not one atomic step: two threads that set different bits at the same
	/// time may lose one of the two, which is then computed again when it is next asked for.
	fn add_to_state(&self, bits: u64) {
		let state = self.state.load(Ordering::Relaxed);
		self.state.store(state | bits, Ordering::Release);
	}

	fn encoded_size(&self) -> Option<usize> {
		((self.state.load(Ordering::Relaxed) & Self::ENCODED_SIZE_MASK) as usize).checked_sub(1)
	}

	/// Store `encoded_size`. A size that does not fit is not stored.
	fn set_encoded_size(&self, encoded_size: usize) {
		let stored = u32::try_from(encoded_size).ok().and_then(|size| size.checked_add(1));
		if let Some(stored) = stored {
			self.add_to_state(stored as u64);
		}
	}
}

impl Clone for Stored {
	fn clone(&self) -> Self {
		// Loaded first: once it says that the weights are filled, they are.
		let state = self.state.load(Ordering::Acquire);
		Self {
			call_ref_time: AtomicU64::new(self.call_ref_time.load(Ordering::Relaxed)),
			call_proof_size: AtomicU64::new(self.call_proof_size.load(Ordering::Relaxed)),
			state: AtomicU64::new(state),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use alloc::boxed::Box;
	use codec::DecodeLimit;
	use core::cell::Cell;

	std::thread_local! {
		/// How often a [`Leaf`] was weighed on this thread.
		static WEIGHED: Cell<usize> = const { Cell::new(0) };
	}

	fn weighed() -> usize {
		WEIGHED.with(|weighed| weighed.get())
	}

	/// A call without inner calls that counts how often it is weighed.
	#[derive(Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, TypeInfo)]
	struct Leaf(u64);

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

	/// A call that holds one inner call.
	#[derive(Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, TypeInfo)]
	enum Nested {
		Leaf(Leaf),
		Wrapper(Box<Weighed<Nested>>),
	}

	impl GetDispatchInfo for Nested {
		fn get_dispatch_info(&self) -> DispatchInfo {
			match self {
				Self::Leaf(leaf) => leaf.get_dispatch_info(),
				Self::Wrapper(inner) => inner.get_dispatch_info(),
			}
		}
	}

	fn nested(depth: usize) -> Nested {
		let mut call = Nested::Leaf(Leaf(7));
		for _ in 0..depth {
			call = Nested::Wrapper(Box::new(call.into()));
		}
		call
	}

	#[test]
	fn dispatch_info_is_computed_once_and_matches_the_call() {
		let call = Weighed::new(Leaf(5));
		let expected = DispatchInfo {
			call_weight: Weight::from_parts(5, 6),
			extension_weight: Weight::zero(),
			class: DispatchClass::Operational,
			pays_fee: Pays::No,
		};
		assert_eq!(weighed(), 0);
		assert_eq!(call.get_dispatch_info(), expected);
		assert_eq!(call.get_dispatch_info(), expected);
		assert_eq!(weighed(), 1);
	}

	#[test]
	fn every_class_and_fee_payment_is_stored() {
		for class in DispatchClass::all() {
			for pays_fee in [Pays::Yes, Pays::No] {
				let info = DispatchInfo {
					call_weight: Weight::from_parts(u64::MAX, 1),
					extension_weight: Weight::zero(),
					class: *class,
					pays_fee,
				};
				let stored = Stored::empty();
				stored.set_info(&info);
				assert_eq!(stored.info(), Some(info));
				assert_eq!(stored.clone().info(), Some(info));
				assert_eq!(stored.encoded_size(), None);
			}
		}
	}

	#[test]
	fn dispatch_info_and_encoded_size_are_stored_independently() {
		let info = DispatchInfo {
			call_weight: Weight::from_parts(3, 4),
			extension_weight: Weight::zero(),
			class: DispatchClass::Mandatory,
			pays_fee: Pays::No,
		};
		for encoded_size in [0, 1, u32::MAX as usize - 1] {
			let stored = Stored::empty();
			stored.set_encoded_size(encoded_size);
			assert_eq!(stored.encoded_size(), Some(encoded_size));
			assert_eq!(stored.info(), None);
			stored.set_info(&info);
			assert_eq!(stored.encoded_size(), Some(encoded_size));
			assert_eq!(stored.info(), Some(info));
		}

		// A size that does not fit is not stored.
		let stored = Stored::empty();
		stored.set_encoded_size(u32::MAX as usize);
		assert_eq!(stored.encoded_size(), None);
	}

	#[test]
	fn dispatch_info_with_an_extension_weight_is_not_stored() {
		let stored = Stored::empty();
		stored.set_info(&DispatchInfo {
			extension_weight: Weight::from_parts(1, 0),
			..Default::default()
		});
		assert_eq!(stored.info(), None);
	}

	#[test]
	fn nested_calls_are_weighed_once_at_any_depth() {
		for depth in [1, 50] {
			WEIGHED.with(|weighed| weighed.set(0));
			let call = nested(depth);
			let _ = call.get_dispatch_info();
			// Each level asks its inner call again, as a call does when it dispatches it.
			let mut level = &call;
			while let Nested::Wrapper(inner) = level {
				let _ = inner.get_dispatch_info();
				level = inner;
			}
			assert_eq!(weighed(), 1, "depth {depth}");
		}
	}

	#[test]
	fn encodes_and_decodes_as_the_call() {
		let call = nested(3);
		let weighed = Weighed::new(call.clone());
		assert_eq!(weighed.encode(), call.encode());
		assert_eq!(weighed.size_hint(), call.encoded_size());
		assert_eq!(Weighed::<Nested>::decode(&mut &call.encode()[..]), Ok(weighed));
		assert_eq!(Weighed::<Leaf>::encoded_fixed_size(), Leaf::encoded_fixed_size());
	}

	#[test]
	fn decoding_counts_no_nesting_level_for_the_wrapper() {
		// Three boxes, so three levels, with or without the wrapper around the outermost call.
		let encoded = nested(3).encode();
		assert!(Nested::decode_all_with_depth_limit(3, &mut &encoded[..]).is_ok());
		assert!(Nested::decode_all_with_depth_limit(2, &mut &encoded[..]).is_err());
		assert!(Weighed::<Nested>::decode_all_with_depth_limit(3, &mut &encoded[..]).is_ok());
		assert!(Weighed::<Nested>::decode_all_with_depth_limit(2, &mut &encoded[..]).is_err());
	}

	#[test]
	fn encoded_size_is_stored_by_any_way_of_encoding() {
		let expected = nested(2).encoded_size();

		let weighed = Weighed::new(nested(2));
		assert_eq!(weighed.stored.encoded_size(), None);
		assert_eq!(weighed.encoded_size(), expected);
		assert_eq!(weighed.stored.encoded_size(), Some(expected));

		let weighed = Weighed::new(nested(2));
		let _ = weighed.encode();
		assert_eq!(weighed.stored.encoded_size(), Some(expected));

		let weighed = Weighed::new(nested(2));
		weighed.using_encoded(|_| ());
		assert_eq!(weighed.stored.encoded_size(), Some(expected));
	}

	#[test]
	fn metadata_is_the_one_of_the_call() {
		assert_eq!(scale_info::meta_type::<Weighed<Nested>>(), scale_info::meta_type::<Nested>());
		assert_eq!(Weighed::<Nested>::type_info(), Nested::type_info());
	}

	#[test]
	fn clone_keeps_the_stored_values_and_equality_ignores_them() {
		let weighed = Weighed::new(nested(2));
		let untouched = weighed.clone();
		let info = weighed.get_dispatch_info();
		let encoded_size = weighed.encoded_size();
		assert_eq!(weighed, untouched);

		let cloned = weighed.clone();
		assert_eq!(cloned.stored.info(), Some(info));
		assert_eq!(cloned.stored.encoded_size(), Some(encoded_size));
		assert_eq!(untouched.stored.info(), None);
		assert_eq!(alloc::format!("{weighed:?}"), alloc::format!("{:?}", nested(2)));
	}
}
