// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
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

//! JAM chain-state read side of the additional-data channel.
//!
//! The generic additional-data machinery (the
//! [`AdditionalData`](sp_additional_data::AdditionalData) map, the finalizer registry and the
//! `finalize` host function) lives in `sp-additional-data`. This module holds the parts specific to
//! *reading JAM chain state* into that channel:
//!
//! - [`JAM_PROOF_KEY`] — the map key under which the JAM read-proof is carried,
//! - [`JamStateReader`] + [`JamStateExt`] — the externalities extension the read host function
//!   dispatches through,
//! - [`jam_state::jam_state_read`] — the host function a parachain runtime calls to read JAM
//!   storage dynamically during block execution.
//!
//! The `key` argument is the 31-byte JAM state key itself, so a read can address any state item —
//! a service's own storage (derived by the caller via `service_value_state_key`), another
//! service's, or a system entry. The service id therefore lives with the caller, not the reader.
//!
//! A read [`JAM_PROOF_KEY`] entry pairs with an `sp-additional-data` finalizer registered under
//! the same key, so the JAM read-proof is both served (here) and committed to (in the generic
//! digest).

extern crate alloc;

use alloc::{string::String, vec::Vec};

use crate::StateKey;

/// Key under which the JAM state read-proof lives in the additional-data map.
///
/// The value is the SCALE-encoding of `(anchor_state_root, parachain_service_core::StateProof)`:
/// every read verifies against the package anchor's state root.
pub const JAM_PROOF_KEY: &str = "jam/state_proof";

/// Serves JAM chain-state reads for [`jam_state::jam_state_read`], recording the proof it
/// touches.
///
/// On build it reads the value live and collects the touched proof nodes; on validation/import it
/// reads the value back from — and authenticates it against — the collected proof and the trusted
/// state root. Registered as a [`JamStateExt`] before executing a block that reads JAM state.
///
/// [`jam_state::jam_state_read`]: jam_state::jam_state_read
pub trait JamStateReader: Send {
	/// Read the JAM state item at the 31-byte `key`, returning its value or `None` when
	/// (provably) absent, or an error when the read cannot be served. The caller owns the key
	/// derivation, so any state item is addressable.
	fn read(&self, key: &StateKey) -> Result<Option<Vec<u8>>, String>;

	/// Estimated encoded size of the proof recorded so far — the additional-data contribution to
	/// the PoV, so the runtime's proof-size accounting budgets for it. `0` when nothing was
	/// recorded.
	fn proof_size(&self) -> usize;
}

/// Lets a shared provider register as the reader: the build/import side wraps its (only-`Send`)
/// provider in an `Arc` (of a `Sync` cell) and registers a clone under [`JamStateExt`] while the
/// same object serves the additional-data digest under `AdditionalDataExt`.
impl<T: JamStateReader + Sync + ?Sized> JamStateReader for alloc::sync::Arc<T> {
	fn read(&self, key: &StateKey) -> Result<Option<Vec<u8>>, String> {
		(**self).read(key)
	}

	fn proof_size(&self) -> usize {
		(**self).proof_size()
	}
}

#[cfg(feature = "std")]
sp_externalities::decl_extension! {
	/// Externalities extension backing [`jam_state::jam_state_read`].
	///
	/// Register this before executing a block that calls [`jam_state::jam_state_read`] — on build,
	/// on `validate_block`, and on the generic block-import path.
	pub struct JamStateExt(alloc::boxed::Box<dyn JamStateReader>);
}

/// Reading JAM chain state: [`jam_state::jam_state_read`] plus the exchangeable
/// `jam_state::host_jam_state_read_into` (runtime builds only) that `validate_block` replaces to
/// serve reads from the carried proof.
#[cfg(any(jam, feature = "std"))]
pub mod jam_state {
	use alloc::vec::Vec;

	#[cfg(not(substrate_runtime))]
	use sp_jam_runtime_interface::FunctionContext;

	sp_jam_runtime_interface::host_calls! {
		/// Read the JAM state item at the 31-byte `key`, writing the value into `value_out` and
		/// returning its full length, or `-1` when the key is (provably) absent.
		///
		/// Fails if [`JamStateExt`](super::JamStateExt) is not registered in the externalities or
		/// its reader fails.
		#[index = 344]
		pub fn ext_jam_state_read_into(
			ctx: &mut dyn FunctionContext,
			key: *const u8,
			key_len: u64,
			value_out: *mut u8,
			value_out_len: u64,
		) -> i64 {
			let key = ctx.read_memory(key, key_len)?;
			ctx.with_buffer(value_out, value_out_len, |value_out| node_read_into(&key, value_out))?
		}
	}

	/// Node logic of [`jam_state_read_into`].
	#[cfg(not(substrate_runtime))]
	fn node_read_into(key: &[u8], value_out: &mut [u8]) -> Result<i64, alloc::string::String> {
		use alloc::{format, string::String};
		use sp_externalities::ExternalitiesExt;

		let key: &crate::StateKey = key
			.try_into()
			.map_err(|_| format!("a JAM state key is 31 bytes, got {}", key.len()))?;
		let value = sp_externalities::with_externalities(|mut ext| {
			ext.extension::<super::JamStateExt>().map(|ext| ext.0.read(key))
		})
		.ok_or_else(|| {
			String::from(
				"`jam_state_read_into` called outside of an Externalities-provided environment",
			)
		})?
		.ok_or_else(|| String::from("JamStateExt extension not registered"))??;

		Ok(match value {
			Some(v) => {
				let n = core::cmp::min(v.len(), value_out.len());
				value_out[..n].copy_from_slice(&v[..n]);
				v.len() as i64
			},
			None => -1,
		})
	}

	#[cfg(substrate_runtime)]
	fn host_call(key: &[u8], value_out: &mut [u8]) -> i64 {
		// SAFETY: The pointers and lengths come from live slices.
		unsafe {
			ext_jam_state_read_into(
				key.as_ptr(),
				key.len() as u64,
				value_out.as_mut_ptr(),
				value_out.len() as u64,
			)
		}
	}

	/// Exchangeable implementation of [`jam_state_read_into`]; `validate_block` replaces it to
	/// serve reads from the carried proof.
	#[cfg(substrate_runtime)]
	#[allow(non_upper_case_globals)]
	pub static host_jam_state_read_into: sp_runtime_interface::wasm::ExchangeableFunction<
		fn(&[u8], &mut [u8]) -> i64,
	> = sp_runtime_interface::wasm::ExchangeableFunction::new(host_call);

	/// Read the JAM state item at the 31-byte `key`, writing the value into `value_out` and
	/// returning its full length, or `-1` when the key is (provably) absent.
	///
	/// Runtime-side-allocation compatible: the runtime owns `value_out`; the host never allocates
	/// guest memory. Prefer [`jam_state_read`], which reconstructs an `Option<Vec<u8>>`. On build
	/// the value is read live and its proof collected; on validation/import it is read back from
	/// — and verified against — the carried proof and the trusted state root.
	///
	/// # Panics
	///
	/// Natively, if [`JamStateExt`](super::JamStateExt) is not registered or its reader fails.
	pub fn jam_state_read_into(key: &[u8], value_out: &mut [u8]) -> i64 {
		#[cfg(substrate_runtime)]
		return host_jam_state_read_into.get()(key, value_out);
		#[cfg(not(substrate_runtime))]
		return node_read_into(key, value_out).unwrap_or_else(|error| panic!("{error}"));
	}

	/// Read `key` from the JAM chain state, returning its value or `None` when (provably) absent.
	///
	/// Ergonomic wrapper over [`jam_state_read_into`] that owns the destination buffer
	/// runtime-side, resizing once if the value is larger than the initial guess.
	pub fn jam_state_read(key: impl AsRef<[u8]>) -> Option<Vec<u8>> {
		let mut buf = alloc::vec![0u8; 256];
		let len = jam_state_read_into(key.as_ref(), &mut buf[..]);
		if len < 0 {
			return None;
		}
		let len = len as usize;
		if len > buf.len() {
			buf.resize(len, 0u8);
			jam_state_read_into(key.as_ref(), &mut buf[..]);
		}
		buf.truncate(len);
		Some(buf)
	}
}

#[cfg(test)]
mod tests {
	use alloc::{string::String, sync::Arc, vec, vec::Vec};
	use parachain_service_core::service_value_state_key;
	use sp_state_machine::BasicExternalities;

	use super::{jam_state, JamStateExt, JamStateReader, StateKey};

	const SERVICE_ID: u32 = 9;

	/// A service-local key and the 31-byte JAM state key it addresses. The caller owns this
	/// derivation now, so the reader is generic over any state key.
	fn key(tag: &[u8]) -> StateKey {
		service_value_state_key(SERVICE_ID, tag)
	}

	struct StubReader;

	impl JamStateReader for StubReader {
		fn read(&self, state_key: &StateKey) -> Result<Option<Vec<u8>>, String> {
			Ok(if state_key == &key(b"present") {
				Some(vec![1u8, 2, 3, 4])
			} else if state_key == &key(b"large") {
				Some(vec![0xABu8; 300])
			} else {
				None
			})
		}

		fn proof_size(&self) -> usize {
			0
		}
	}

	/// The `Arc<T>` impl forwards reads to the shared provider, so the same object serves the
	/// extension and the additional-data digest.
	#[test]
	fn arc_forwards_reads() {
		let reader: Arc<StubReader> = Arc::new(StubReader);

		assert_eq!(JamStateReader::read(&reader, &key(b"present")), Ok(Some(vec![1u8, 2, 3, 4])));
		assert_eq!(JamStateReader::read(&reader, &key(b"missing")), Ok(None));
		assert_eq!(reader.proof_size(), 0);
	}

	#[test]
	fn reads_value_through_stub_reader() {
		let mut ext = BasicExternalities::default();
		ext.register_extension(JamStateExt(Box::new(StubReader)));

		ext.execute_with(|| {
			let value = jam_state::jam_state_read(key(b"present"));
			assert_eq!(value, Some(vec![1u8, 2, 3, 4]));

			let absent = jam_state::jam_state_read(key(b"missing"));
			assert_eq!(absent, None);
		});
	}

	#[test]
	fn resize_path_returns_full_value_over_256_bytes() {
		let mut ext = BasicExternalities::default();
		ext.register_extension(JamStateExt(Box::new(StubReader)));

		ext.execute_with(|| {
			let value = jam_state::jam_state_read(key(b"large"));
			assert_eq!(value, Some(vec![0xABu8; 300]));
		});
	}

	#[test]
	#[should_panic(expected = "JamStateExt extension not registered")]
	fn missing_extension_panics() {
		BasicExternalities::default().execute_with(|| {
			let _ = jam_state::jam_state_read(key(b"present"));
		});
	}

	/// The generic read addresses any state key: two different service-local keys map to two
	/// different state keys and are read independently.
	#[test]
	fn generic_read_addresses_distinct_state_keys() {
		let mut ext = BasicExternalities::default();
		ext.register_extension(JamStateExt(Box::new(StubReader)));

		ext.execute_with(|| {
			assert_ne!(key(b"present"), key(b"large"));
			assert_eq!(jam_state::jam_state_read(key(b"present")), Some(vec![1u8, 2, 3, 4]));
			assert_eq!(jam_state::jam_state_read(key(b"large")), Some(vec![0xABu8; 300]));
		});
	}
}
