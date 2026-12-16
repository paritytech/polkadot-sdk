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

//! Configuration, reports and votes used by the pallet.

use crate::Config;
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use scale_info::TypeInfo;
use sp_price_oracle::{Anchor, Price, SignedPriceReport};

/// Tunable parameters of the pallet.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub struct Parameters {
	/// The maximum age of an anchor, in milliseconds, measured against [`Config::ChainTime`].
	/// Reports with an older anchor are rejected, and votes with an older anchor are dropped.
	pub max_report_age_ms: u64,
	/// Minimum number of live votes, one per signer, for a pair to have a price. A vote is live
	/// while the age of its anchor is at most `max_report_age_ms`.
	pub signer_quorum: u32,
	/// Time between two ticks of an oracle node, in milliseconds.
	pub tick_interval_ms: u32,
}

/// Settings of a registered pair.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub struct PairConfig {
	/// The fewest markets an oracle node needs to quote the pair. What counts as one is up to
	/// the [`pricing`](crate::pricing) module. Used by the nodes, not by the on-chain vote.
	pub market_quorum: u32,
}

/// What is paused.
#[derive(
	Clone,
	Copy,
	PartialEq,
	Eq,
	Debug,
	Encode,
	Decode,
	DecodeWithMemTracking,
	MaxEncodedLen,
	TypeInfo,
)]
pub enum Pause {
	/// Nothing is processed or published.
	Full,
	/// Prices are computed, but not exposed to consumers.
	Publishing,
	/// Reports are ignored, so votes and prices do not change. Consumers keep reading the last
	/// prices.
	Processing,
}

impl Pause {
	/// Whether reports are ignored.
	pub fn stops_processing(&self) -> bool {
		matches!(self, Pause::Full | Pause::Processing)
	}

	/// Whether prices are withheld from consumers.
	pub fn stops_publishing(&self) -> bool {
		matches!(self, Pause::Full | Pause::Publishing)
	}
}

/// A signed report as accepted by the pallet.
pub type SignedPriceReportOf<T> =
	SignedPriceReport<<T as Config>::SignerId, <T as Config>::SignerSignature>;

/// The latest price one signer reported for a pair.
#[derive(Clone, PartialEq, Eq, Debug, Encode, Decode, MaxEncodedLen, TypeInfo)]
pub struct Vote<Id> {
	/// The signer.
	pub signer: Id,
	/// The time mark when the report was built and signed.
	pub anchor: Anchor,
	/// The reported price.
	pub price: Price,
}
