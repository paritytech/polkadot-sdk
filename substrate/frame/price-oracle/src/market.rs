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

//! The market as stored by the pallet, and how it is priced.

use crate::{
	error::MarketError,
	pricing::OrderBook,
	request::StoredRequest,
	response::{Parsed, ResponseSchema},
};
use alloc::vec::Vec;
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use frame_support::{traits::ConstU32, BoundedVec};
use scale_info::TypeInfo;
use sp_price_oracle::{
	market::{Query, QueryTag},
	PairId, Price,
};
use sp_runtime::FixedU128;

/// Represents a market and it's parameters stored on-chain as a pair pricing configuration.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub struct StoredMarket {
	/// The venue of the market.
	/// The pair of the market.
	pub pair: PairId,
	/// The queries to fetch.
	pub queries: BoundedVec<StoredQuery, MaxQueries>,
	/// The amount of the base asset that one unit of a level's amount represents. One for spot
	/// markets and for derivatives sized in the base asset. Only instruments whose amount is a
	/// fixed quantity of the base asset can be configured; inverse contracts, sized in the quote
	/// currency, cannot.
	pub contract_size: FixedU128,
	/// Quote asset amount filled against each side of the book.
	pub impact_size: Price,
	/// A market whose latest trade is older than this is rejected.
	pub max_trade_age_ms: u32,
	/// Inactive markets are kept in storage but not served to the nodes.
	pub active: bool,
}

/// The maximum number of queries a market can have.
pub type MaxQueries = ConstU32<4>;

/// A query of a market: a request with the schema to read its response.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub struct StoredQuery {
	/// Tells which response belongs to this query.
	pub tag: QueryTag,
	/// What the node requests.
	pub request: StoredRequest,
	/// How the response is read.
	pub response: ResponseSchema,
}

impl From<StoredQuery> for Query {
	fn from(q: StoredQuery) -> Self {
		Query { tag: q.tag, request: q.request.into() }
	}
}

impl StoredMarket {
	/// The order book of this market and the time of its latest trade, read from the responses
	/// to its queries.
	///
	/// The amounts of the book are in base asset units, and levels without a price or an amount
	/// are left out. The time is in milliseconds since the Unix epoch.
	///
	/// Needs an order book and a trades response. Rejects a response that belongs to none of the
	/// queries, and a response larger than its query allows.
	pub fn parse(
		&self,
		responses: &[(QueryTag, Vec<u8>)],
	) -> Result<(OrderBook, u64), MarketError> {
		let mut book = None;
		let mut latest_trade_ms = None;
		for (tag, body) in responses {
			let Some(query) = self.queries.iter().find(|query| query.tag == *tag) else {
				return Err(MarketError::UnknownQuery);
			};
			if body.len() > query.request.max_response_bytes as usize {
				return Err(MarketError::TooLarge);
			}
			match query.response.parse(body)? {
				Parsed::OrderBook(raw) => {
					book = Some(OrderBook::from_raw(raw, self.contract_size)?)
				},
				Parsed::LatestTradeMs(t) => latest_trade_ms = Some(t),
			}
		}
		Ok((book.ok_or(MarketError::NoOrderBook)?, latest_trade_ms.ok_or(MarketError::NoTrades)?))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		error::{HealthError, ResponseError},
		pricing::{market_interval, Interval},
		request::StoredRequest,
		response::{parse_decimal, LevelLayout, PathStep, TimeFormat},
	};

	const BOOK: QueryTag = QueryTag(0);
	const TRADES: QueryTag = QueryTag(1);
	const NOW_MS: u64 = 1_000_000;
	/// Bids 4.00 x 1000, 3.99 x 5000; asks 4.02 x 1000, 4.03 x 5000.
	const BOOK_JSON: &[u8] = br#"{
		"bids": [["4.00", "1000"], ["3.99", "5000"]],
		"asks": [["4.02", "1000"], ["4.03", "5000"]]
	}"#;
	/// One trade at `NOW_MS`.
	const TRADES_JSON: &[u8] = br#"[{"time": 1000000}]"#;

	fn p(s: &str) -> Price {
		parse_decimal(s).unwrap()
	}

	/// A query with `tag`. Its request is never sent.
	fn query(tag: QueryTag, response: ResponseSchema) -> StoredQuery {
		let request = StoredRequest {
			host: Default::default(),
			path: Default::default(),
			query: Default::default(),
			timeout_ms: 1_000,
			max_response_bytes: 1_024,
			skip_cache: false,
		};
		StoredQuery { tag, request, response }
	}

	fn market() -> StoredMarket {
		let key = |k| PathStep::key(k).unwrap();
		let book = ResponseSchema::OrderBook {
			bids: vec![key("bids")].try_into().unwrap(),
			asks: vec![key("asks")].try_into().unwrap(),
			layout: LevelLayout::Array { price: 0, amount: 1 },
		};
		let trades = ResponseSchema::Trades {
			trades: Default::default(),
			time: vec![key("time")].try_into().unwrap(),
			format: TimeFormat::Millis,
		};
		StoredMarket {
			pair: PairId(0),
			queries: vec![query(BOOK, book), query(TRADES, trades)].try_into().unwrap(),
			contract_size: p("1"),
			impact_size: p("10000"),
			max_trade_age_ms: 300_000,
			active: true,
		}
	}

	/// Parse and price `market`, as [`Pallet::parse_market`](crate::Pallet::parse_market) does.
	fn parse_market(
		market: &StoredMarket,
		responses: &[(QueryTag, &[u8])],
		now_ms: u64,
	) -> Result<Interval, MarketError> {
		let responses: Vec<_> = responses.iter().map(|(tag, body)| (*tag, body.to_vec())).collect();
		let (book, last_trade_ms) = market.parse(&responses)?;
		market_interval(&book, last_trade_ms, now_ms, market.impact_size, market.max_trade_age_ms)
			.map_err(MarketError::Unhealthy)
	}

	#[test]
	fn prices_the_interval_of_the_book() {
		let Ok(Parsed::OrderBook(raw)) = market().queries[0].response.parse(BOOK_JSON) else {
			panic!("the book fixture is readable")
		};
		let book = OrderBook::from_raw(raw, p("1")).unwrap();
		assert_eq!(
			parse_market(&market(), &[(BOOK, BOOK_JSON), (TRADES, TRADES_JSON)], NOW_MS),
			market_interval(&book, NOW_MS, NOW_MS, p("10000"), 300_000)
				.map_err(MarketError::Unhealthy),
		);
	}

	#[test]
	fn needs_a_book_and_trades() {
		assert_eq!(
			parse_market(&market(), &[(TRADES, TRADES_JSON)], NOW_MS),
			Err(MarketError::NoOrderBook)
		);
		assert_eq!(
			parse_market(&market(), &[(BOOK, BOOK_JSON)], NOW_MS),
			Err(MarketError::NoTrades)
		);
	}

	#[test]
	fn rejects_responses_it_cannot_read() {
		assert_eq!(
			parse_market(&market(), &[(QueryTag(9), BOOK_JSON)], NOW_MS),
			Err(MarketError::UnknownQuery)
		);
		assert_eq!(
			parse_market(&market(), &[(BOOK, b"not json")], NOW_MS),
			Err(MarketError::Response(ResponseError::NotJson)),
		);
	}

	#[test]
	fn contract_size_scales_the_book() {
		// At a thousandth of a unit per contract each side holds about 24 USDT, too thin for 10000.
		let mut market = market();
		market.contract_size = p("0.001");
		assert_eq!(
			parse_market(&market, &[(BOOK, BOOK_JSON), (TRADES, TRADES_JSON)], NOW_MS),
			Ok(Interval { lower: None, upper: None }),
		);
	}

	#[test]
	fn levels_without_amount_after_the_contract_size_are_left_out() {
		// A best bid of 4.05 too small to hold a unit would cross the book if it were kept.
		let book = br#"{
			"bids": [["4.05", "0.000000000000000001"], ["4.00", "1000"], ["3.99", "5000"]],
			"asks": [["4.02", "1000"], ["4.03", "5000"]]
		}"#;
		let mut market = market();
		market.contract_size = p("0.1");
		let interval = parse_market(&market, &[(BOOK, book), (TRADES, TRADES_JSON)], NOW_MS);
		assert!(interval.is_ok(), "{interval:?}");
	}

	#[test]
	fn a_book_of_levels_without_amount_is_empty() {
		let book = br#"{"bids": [["4.00", "0"]], "asks": [["4.02", "0"]]}"#;
		assert_eq!(
			parse_market(&market(), &[(BOOK, book), (TRADES, TRADES_JSON)], NOW_MS),
			Err(MarketError::Unhealthy(HealthError::EmptyBook)),
		);
	}

	#[test]
	fn applies_the_health_limits() {
		let later = NOW_MS + 300_001;
		assert_eq!(
			parse_market(&market(), &[(BOOK, BOOK_JSON), (TRADES, TRADES_JSON)], later),
			Err(MarketError::Unhealthy(HealthError::StaleTrades)),
		);
	}
}
