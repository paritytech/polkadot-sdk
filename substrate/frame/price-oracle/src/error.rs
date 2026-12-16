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

//! The errors of pricing markets and pairs, and of parsing responses.
//!
//! Each error has a short string representation implemented by `as_str` method. The string used by
//! the node service as metric labels and tags in logs messages.

use alloc::{format, string::String, vec::Vec};
use sp_price_oracle::{decimal, runtime_api::ParseError, Price};

/// Why a market could not be priced from the responses to its queries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MarketError {
	/// The market is not registered.
	UnknownMarket,
	/// A response belongs to none of the market's queries.
	UnknownQuery,
	/// A response is larger than its query allows.
	TooLarge,
	/// A response could not be read.
	Response(ResponseError),
	/// Scaling the book by the contract size overflowed.
	Overflow,
	/// There is no order book response.
	NoOrderBook,
	/// There is no trades response.
	NoTrades,
	/// The market failed a health check.
	Unhealthy(HealthError),
}

impl MarketError {
	/// The identifier of this error, as the node logs it and uses it as a metric label. A value
	/// may be added but not changed.
	pub const fn as_str(&self) -> &'static str {
		match self {
			Self::UnknownMarket => "unknown_market",
			Self::UnknownQuery => "unknown_query_tag",
			Self::TooLarge => "too_large",
			Self::Response(e) => e.as_str(),
			Self::Overflow => "contract_size_overflow",
			Self::NoOrderBook => "no_book_response",
			Self::NoTrades => "no_trades_response",
			Self::Unhealthy(e) => e.as_str(),
		}
	}
}

impl From<ResponseError> for MarketError {
	fn from(e: ResponseError) -> Self {
		Self::Response(e)
	}
}

impl From<HealthError> for MarketError {
	fn from(e: HealthError) -> Self {
		Self::Unhealthy(e)
	}
}

/// The text of the error, as the node receives it.
impl From<MarketError> for ParseError {
	fn from(e: MarketError) -> Self {
		ParseError(e.as_str().as_bytes().to_vec())
	}
}

/// Why a response could not be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResponseError {
	NotJson,
	PathNotFound,
	NotAnArray,
	MalformedLevel,
	MalformedTime,
	NoTrades,
}

impl ResponseError {
	/// The identifier of this error, as the node logs it and uses it as a metric label. A value
	/// may be added but not changed.
	pub const fn as_str(&self) -> &'static str {
		match self {
			Self::NotJson => "not_json",
			Self::PathNotFound => "path_not_found",
			Self::NotAnArray => "not_an_array",
			Self::MalformedLevel => "malformed_level",
			Self::MalformedTime => "malformed_time",
			Self::NoTrades => "no_trades",
		}
	}
}

/// Why a market failed a health check.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HealthError {
	/// The book has no level on either side.
	EmptyBook,
	/// The best bid is not below the best ask.
	CrossedBook,
	/// The latest trade is older than
	/// [`StoredMarket::max_trade_age_ms`](crate::StoredMarket::max_trade_age_ms).
	StaleTrades,
	/// Arithmetic overflow.
	Overflow,
}

impl HealthError {
	/// The identifier of this error, as the node logs it and uses it as a metric label. A value
	/// may be added but not changed.
	pub const fn as_str(&self) -> &'static str {
		match self {
			Self::EmptyBook => "empty_book",
			Self::CrossedBook => "crossed_book",
			Self::StaleTrades => "stale_trades",
			Self::Overflow => "fill_overflow",
		}
	}
}

/// Why a pair has no price.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PricingError {
	/// The pair has fewer markets than its quorum.
	BelowQuorum,
	/// Half of the markets or fewer fill the bid side, or the ask side.
	SideUnfilled,
	/// The lower edge of the band is above the upper one.
	CrossedBand,
}

impl PricingError {
	/// The identifier of this error, as the node logs it. A value may be added but not changed.
	pub const fn as_str(&self) -> &'static str {
		match self {
			Self::BelowQuorum => "below_quorum",
			Self::SideUnfilled => "side_unfilled",
			Self::CrossedBand => "crossed_band",
		}
	}
}

/// How a pair was priced, as text for the logs of the node: the `error` if the pair has no
/// price, the `band` if each side has a median edge, and how many of the `markets` fill the bid
/// and the ask side, e.g. `crossed_band, L 1.2, U 1.1, bids 3/3, asks 3/3`.
pub fn pricing_note(
	error: Option<PricingError>,
	band: Option<(Price, Price)>,
	markets: u32,
	bids: u32,
	asks: u32,
) -> Vec<u8> {
	// The parts of the note, joined with `, ` at the end.
	let mut parts = Vec::<String>::new();
	// The error, if the pair has no price.
	if let Some(error) = error {
		parts.push(error.as_str().into());
	}
	// The edges of the band, if there is one.
	if let Some((lower, upper)) = band {
		parts.push(format!("L {}", decimal(lower)));
		parts.push(format!("U {}", decimal(upper)));
	}
	// The markets that fill each side, out of all markets.
	parts.push(format!("bids {bids}/{markets}"));
	parts.push(format!("asks {asks}/{markets}"));
	parts.join(", ").into_bytes()
}
