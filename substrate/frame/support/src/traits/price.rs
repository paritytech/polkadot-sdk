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
//! Traits for accessing prices.

use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use scale_info::TypeInfo;
use sp_arithmetic::FixedU128;

/// A price with the time of its data.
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
pub struct PricePoint<Moment> {
	/// The price, in quote asset units per one base asset unit, with 18 decimal places.
	pub price: FixedU128,
	/// The time the price was reported by its sources.
	pub reported_at: Moment,
	/// Number of independent sources the price was computed from.
	pub signers: u32,
}

/// Read access to current prices.
pub trait PriceProvider {
	/// Identifies a pair of assets.
	type Pair;
	/// The type the provider measures time, for example milliseconds since the Unix epoch.
	type Moment;

	/// The current price of `pair`, or `None` if there is no price.
	///
	/// There is no price once its data is older than the provider allows. A consumer with a
	/// stricter limit compares [`PricePoint::reported_at`] with [`Self::now`].
	fn price(pair: Self::Pair) -> Option<PricePoint<Self::Moment>>;

	/// The current time, from the same clock as [`PricePoint::reported_at`].
	fn now() -> Self::Moment;

	/// The maximum age of a price, or `None` if there is no limit.
	///
	/// [`Self::price`] returns `None` for a price older than this. The age of a price is
	/// [`Self::now`] minus [`PricePoint::reported_at`].
	fn max_age() -> Option<Self::Moment>;
}
