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

//! The Parachain Service host functions of a JAM parachain runtime.
//!
//! The Parachain Service serves its host functions only to the PVF, so a runtime reaches them
//! from `validate_block`. Those only `validate_block` calls are re-exports of
//! `parachain_service_core`. [`send_upward_message`] is also called during block execution, which
//! runs on the node as well. Its runtime implementation discards the message, and `validate_block`
//! replaces it with the service's host function, so the node is never called.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(all(jam, substrate_runtime))]
pub use parachain_service_core::{
	host::{report_error, request_code_upgrade, set_head, set_parent_head_hash, solicit},
	refine::{extrinsic, refine_context},
};

#[cfg(any(jam, not(substrate_runtime)))]
use parachain_service_core::{types::MessageId, upward_message::UpwardMessage};

/// Send `message` to the Parachain Service, tagged with `message_id`.
///
/// The service logs every `AccumulateLog` the message causes under `message_id`, so the id is how
/// the runtime matches the service's feedback to what it sent.
#[cfg(any(jam, not(substrate_runtime)))]
pub fn send_upward_message(message_id: MessageId, message: &UpwardMessage) {
	#[cfg(all(jam, substrate_runtime))]
	host_send_upward_message.get()(message_id, message);
	#[cfg(not(substrate_runtime))]
	let _ = (message_id, message);
}

/// Exchangeable implementation of [`send_upward_message`]. `validate_block` replaces it with
/// `parachain_service_core::host::send_upward_message`.
#[cfg(all(jam, substrate_runtime))]
#[allow(non_upper_case_globals)]
pub static host_send_upward_message: sp_runtime_interface::wasm::ExchangeableFunction<
	fn(MessageId, &UpwardMessage),
> = sp_runtime_interface::wasm::ExchangeableFunction::new(discard_upward_message);

#[cfg(all(jam, substrate_runtime))]
fn discard_upward_message(_: MessageId, _: &UpwardMessage) {}
