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

//! The `input` host call: reading the input of the current runtime call.
//!
//! A JAM runtime entry point takes no arguments. It reads the input of the call through this host
//! call, which the executor serves from the input it was called with.

use alloc::{vec, vec::Vec};

sp_jam_runtime_interface::host_calls! {
	/// Read the input of the current call into the `buffer_len` bytes at `buffer`, returning the
	/// full length of the input.
	///
	/// Writes `min(buffer_len, input length)` bytes. The executor serves this host call, it has no
	/// node side here.
	#[index = 340]
	fn ext_input_read(buffer: *mut u8, buffer_len: u64) -> u32;
}

/// Read the input of the current call into `buffer`, returning the full length of the input.
pub fn read(buffer: &mut [u8]) -> u32 {
	#[cfg(substrate_runtime)]
	// SAFETY: The pointer and length come from a live slice.
	return unsafe { ext_input_read(buffer.as_mut_ptr(), buffer.len() as u64) };
	#[cfg(not(substrate_runtime))]
	{
		let _ = buffer;
		unimplemented!("only a runtime call has an input")
	}
}

/// Read the whole input of the current call.
pub fn read_all() -> Vec<u8> {
	let mut input = vec![0; read(&mut []) as usize];
	read(&mut input);
	input
}
