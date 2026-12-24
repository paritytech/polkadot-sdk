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

use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use cumulus_primitives_spec_messaging::{MessagePosition, MmrFrontier};
use cumulus_primitives_spec_messaging_protocol::{Register, RegisterStatus};
use scale_info::TypeInfo;

/// A register applied by the sender, with its position on the recipient's `Ack` stream (the ack
/// highwater).
#[derive(
	Clone,
	Copy,
	Encode,
	Decode,
	DecodeWithMemTracking,
	MaxEncodedLen,
	PartialEq,
	Eq,
	Debug,
	TypeInfo,
)]
pub struct AppliedRegister {
	pub position: MessagePosition,
	pub register: Register,
}

/// Sender side, per outbound channel.
#[derive(
	Clone,
	Copy,
	Encode,
	Decode,
	DecodeWithMemTracking,
	MaxEncodedLen,
	PartialEq,
	Eq,
	Debug,
	Default,
	TypeInfo,
)]
pub struct OutChannelState {
	pub want_open: bool,
	pub register: Option<AppliedRegister>,
}

impl OutChannelState {
	pub(crate) fn acknowledged_up_to(&self) -> MessagePosition {
		self.register.map(|applied| applied.register.up_to).unwrap_or_default()
	}

	pub(crate) fn send_size_limit(&self) -> Option<u32> {
		match self.register?.register.status {
			RegisterStatus::Open { max_message_size } if self.want_open => Some(max_message_size),
			_ => None,
		}
	}

	pub(crate) fn register_cursor(&self) -> Option<MessagePosition> {
		match self.register {
			None => Some(MessagePosition(0)),
			Some(applied) => applied.position.0.checked_add(1).map(MessagePosition),
		}
	}
}

/// Receiver-side lane status. A `Closed` lane is removed once its final register is published.
#[derive(
	Clone,
	Copy,
	Encode,
	Decode,
	DecodeWithMemTracking,
	MaxEncodedLen,
	PartialEq,
	Eq,
	Debug,
	TypeInfo,
)]
pub enum InboundStatus {
	Open,
	Closing,
	Closed,
}

/// Receiver side, per inbound channel.
#[derive(
	Clone, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, PartialEq, Eq, Debug, TypeInfo,
)]
pub struct InChannelState {
	/// Our copy of the sender's channel stream: incoming messages are appended to it; its leaf
	/// count is the position of the next message to consume.
	pub frontier: MmrFrontier,
	pub status: InboundStatus,
	/// The advertised limit remains in force while closing.
	pub max_message_size: u32,
}

impl InChannelState {
	pub(crate) fn is_watched(&self) -> bool {
		matches!(self.status, InboundStatus::Open | InboundStatus::Closing)
	}

	pub(crate) fn register_status(&self) -> RegisterStatus {
		match self.status {
			InboundStatus::Open => RegisterStatus::Open { max_message_size: self.max_message_size },
			InboundStatus::Closing => RegisterStatus::Closing,
			InboundStatus::Closed => RegisterStatus::Closed,
		}
	}
}
