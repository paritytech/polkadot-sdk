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

//! Live check that venue constructors still fetch and price against public APIs.
//!
//! ```text
//! cargo test -p pallet-price-oracle-venues --test live -- --ignored --nocapture
//! ```

use futures::{channel::mpsc, StreamExt};
use pallet_price_oracle::{
	error::MarketError,
	pricing::{market_interval, price_pairs, Interval, Intervals, Pair},
	response::parse_decimal,
	StoredMarket,
};
use pallet_price_oracle_venues as venues;
use sc_price_oracle::fetcher::{Fetcher, MarketFailure};
use sp_price_oracle::{
	market::{Market, MarketId, QueryTag},
	PairId, Price,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::time::{Duration, Instant};

const PAIR: PairId = PairId(1);
/// The pair of the markets that trade USDT against USD.
const USDT_PAIR: PairId = PairId(2);
/// The timeout of a request in this test. It is longer than the one of the venues, because the
/// test opens every connection anew, which a running node does not.
const TIMEOUT_MS: u32 = 5_000;

/// Current Unix time in milliseconds.
fn now_ms() -> u64 {
	SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Parse and price `market`, as `Pallet::parse_market` does.
fn parse_market(
	market: &StoredMarket,
	responses: &[(QueryTag, Vec<u8>)],
	now_ms: u64,
) -> Result<Interval, MarketError> {
	let (book, last_trade_ms) = market.parse(responses)?;
	market_interval(&book, last_trade_ms, now_ms, market.impact_size, market.max_trade_age_ms)
		.map_err(MarketError::Unhealthy)
}

fn p(s: &str) -> Price {
	parse_decimal(s).unwrap()
}

const MAX_TRADE_AGE_MS: u32 = 5 * 60 * 1_000;

fn impact_size() -> Price {
	p("10000")
}

/// One market per constructor in [`pallet_price_oracle_venues`].
fn markets() -> Vec<(&'static str, StoredMarket)> {
	[
		("binance_spot", venues::binance_spot(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS)),
		("binance_perp", venues::binance_perp(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS)),
		("okx_spot", venues::okx_spot(PAIR, "DOT-USDT", impact_size(), MAX_TRADE_AGE_MS)),
		(
			"okx_perp",
			venues::okx_perp(PAIR, "DOT-USDT-SWAP", p("1"), impact_size(), MAX_TRADE_AGE_MS),
		),
		("bybit_spot", venues::bybit_spot(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS)),
		("bybit_perp", venues::bybit_perp(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS)),
		("mexc_spot", venues::mexc_spot(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS)),
		(
			"mexc_perp",
			venues::mexc_perp(PAIR, "DOT_USDT", p("0.1"), impact_size(), MAX_TRADE_AGE_MS),
		),
		("kucoin_spot", venues::kucoin_spot(PAIR, "DOT-USDT", impact_size(), MAX_TRADE_AGE_MS)),
		(
			"kucoin_perp",
			venues::kucoin_perp(PAIR, "DOTUSDTM", p("1"), impact_size(), MAX_TRADE_AGE_MS),
		),
		("gate_spot", venues::gate_spot(PAIR, "DOT_USDT", impact_size(), MAX_TRADE_AGE_MS)),
		("gate_perp", venues::gate_perp(PAIR, "DOT_USDT", p("1"), impact_size(), MAX_TRADE_AGE_MS)),
		("bitget_perp", venues::bitget_perp(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS)),
		("coinbase_spot", venues::coinbase_spot(PAIR, "DOT-USD", impact_size(), MAX_TRADE_AGE_MS)),
		("kraken_perp", venues::kraken_perp(PAIR, "PF_DOTUSD", impact_size(), MAX_TRADE_AGE_MS)),
		(
			"kraken_spot",
			venues::kraken_spot(USDT_PAIR, "USDTUSD", "USDTZUSD", impact_size(), MAX_TRADE_AGE_MS),
		),
		("bitget_spot", venues::bitget_spot(USDT_PAIR, "USDTUSD", impact_size(), MAX_TRADE_AGE_MS)),
		(
			"bitfinex_spot",
			venues::bitfinex_spot(USDT_PAIR, "ustusd", "tUSTUSD", impact_size(), MAX_TRADE_AGE_MS),
		),
		(
			"bitstamp_spot",
			venues::bitstamp_spot(USDT_PAIR, "usdtusd", impact_size(), MAX_TRADE_AGE_MS),
		),
	]
	.into_iter()
	.map(|(name, market)| {
		let mut market = market.unwrap();
		market
			.queries
			.iter_mut()
			.for_each(|query| query.request.timeout_ms = TIMEOUT_MS);
		(name, market)
	})
	.collect()
}

fn fetch_reason(failure: &MarketFailure) -> String {
	match failure {
		MarketFailure::Deadline => "deadline".into(),
		MarketFailure::Paused => "paused".into(),
		MarketFailure::Query { error, .. } => error.to_string(),
	}
}

#[tokio::test]
#[ignore] // Requires network access to public exchanges; run with `--ignored`.
async fn venues_are_fetched_and_priced() {
	let fetcher = Fetcher::new(Default::default()).unwrap();
	let stored = markets();
	let wire: Vec<_> = stored
		.iter()
		.enumerate()
		.map(|(i, (_, market))| Market {
			id: MarketId(i as u32),
			pair: market.pair,
			queries: market.queries.iter().cloned().map(Into::into).collect(),
		})
		.collect();
	let started = Instant::now();
	let deadline = started + Duration::from_millis(TIMEOUT_MS.into());
	let (tx, rx) = mpsc::unbounded();
	let fetch = fetcher.fetch_markets(&wire, deadline, tx);
	let wait = async { rx.collect::<Vec<_>>().await };
	let (failures, fetched) = futures::join!(fetch, wait);

	let now = now_ms();
	let mut intervals = Intervals::new();
	let mut missing = Vec::new();
	fetched.into_iter().for_each(|r| {
		let (name, market) = &stored[r.market.0 as usize];
		match parse_market(market, &r.responses, now) {
			Ok(interval) => intervals.entry(market.pair).or_default().push(interval),
			Err(e) => missing.push((*name, e.as_str().to_string())),
		}
	});
	failures.iter().for_each(|(id, failure)| {
		missing.push((stored[id.0 as usize].0, fetch_reason(failure)));
	});

	let n: usize = intervals.values().map(Vec::len).sum();
	let m = stored.len();
	let pairs = [PAIR, USDT_PAIR].map(|id| Pair { id, quorum: 1, cross_rates: Vec::new() });
	let aggregates = price_pairs(&pairs, &intervals, &Default::default());
	println!("{n}/{m} priced");
	aggregates.iter().for_each(|a| match a.price {
		Some(price) => println!("  {:?}: {price}", a.pair),
		None => println!("  {:?}: no price", a.pair),
	});
	missing.iter().for_each(|(name, reason)| println!("  {name}: {reason}"));

	assert!(n > 0, "no market could be fetched and priced");
}
