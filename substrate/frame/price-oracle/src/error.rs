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

//! The errors of pricing markets and parsing responses.
//!
//! Each error has a short string representation implemented by `as_str` method. The string used by
//! the node service as metric labels and tags in logs messages.

use sp_price_oracle::runtime_api::ParseError;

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
