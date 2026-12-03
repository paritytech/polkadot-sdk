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
	order_book::{HealthLimits, OrderBookParams, OrderBookPricing},
	parse_market,
	pricing::parse_decimal,
	registry::StoredMarket,
	MarketPricing,
};
use pallet_price_oracle_venues as venues;
use sc_price_oracle::fetcher::{Fetcher, MarketFailure};
use sp_price_oracle::{
	market::{MarketId, VenueId},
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

fn p(s: &str) -> Price {
	parse_decimal(s).unwrap()
}

fn limits() -> HealthLimits {
	HealthLimits { max_trade_age_ms: 5 * 60 * 1_000, impact_size: p("10000") }
}

/// One market per constructor in [`pallet_price_oracle_venues`].
fn markets() -> Vec<(&'static str, StoredMarket<OrderBookParams>)> {
	[
		("binance_spot", venues::binance_spot(VenueId(0), PAIR, "DOTUSDT", limits())),
		("binance_perp", venues::binance_perp(VenueId(1), PAIR, "DOTUSDT", limits())),
		("okx_spot", venues::okx_spot(VenueId(2), PAIR, "DOT-USDT", limits())),
		("okx_perp", venues::okx_perp(VenueId(3), PAIR, "DOT-USDT-SWAP", p("1"), limits())),
		("bybit_spot", venues::bybit_spot(VenueId(4), PAIR, "DOTUSDT", limits())),
		("bybit_perp", venues::bybit_perp(VenueId(5), PAIR, "DOTUSDT", limits())),
		("mexc_spot", venues::mexc_spot(VenueId(6), PAIR, "DOTUSDT", limits())),
		("mexc_perp", venues::mexc_perp(VenueId(7), PAIR, "DOT_USDT", p("0.1"), limits())),
		("kucoin_spot", venues::kucoin_spot(VenueId(8), PAIR, "DOT-USDT", limits())),
		("kucoin_perp", venues::kucoin_perp(VenueId(9), PAIR, "DOTUSDTM", p("1"), limits())),
		("gate_spot", venues::gate_spot(VenueId(10), PAIR, "DOT_USDT", limits())),
		("gate_perp", venues::gate_perp(VenueId(11), PAIR, "DOT_USDT", p("1"), limits())),
		("bitget_perp", venues::bitget_perp(VenueId(12), PAIR, "DOTUSDT", limits())),
		("coinbase_spot", venues::coinbase_spot(VenueId(13), PAIR, "DOT-USD", limits())),
		("kraken_perp", venues::kraken_perp(VenueId(14), PAIR, "PF_DOTUSD", limits())),
		(
			"kraken_spot",
			venues::kraken_spot(VenueId(15), USDT_PAIR, "USDTUSD", "USDTZUSD", limits()),
		),
		("bitget_spot", venues::bitget_spot(VenueId(16), USDT_PAIR, "USDTUSD", limits())),
		(
			"bitfinex_spot",
			venues::bitfinex_spot(VenueId(17), USDT_PAIR, "ustusd", "tUSTUSD", limits()),
		),
		("bitstamp_spot", venues::bitstamp_spot(VenueId(18), USDT_PAIR, "usdtusd", limits())),
	]
	.into_iter()
	.map(|(name, market)| {
		let mut market = market.unwrap();
		market
			.pricing
			.queries
			.iter_mut()
			.for_each(|(query, _)| query.request.timeout_ms = TIMEOUT_MS);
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
		.map(|(i, (_, market))| market.clone().to_wire::<OrderBookPricing>(MarketId(i as u32)))
		.collect();
	let started = Instant::now();
	let deadline = started + Duration::from_millis(TIMEOUT_MS.into());
	let (tx, rx) = mpsc::unbounded();
	let fetch = fetcher.fetch_markets(&wire, deadline, tx);
	let wait = async { rx.collect::<Vec<_>>().await };
	let (failures, fetched) = futures::join!(fetch, wait);

	let now = now_ms();
	let mut intervals = Vec::new();
	let mut missing = Vec::new();
	fetched.into_iter().for_each(|r| {
		let (name, market) = &stored[r.market.0 as usize];
		match parse_market::<OrderBookPricing>(market, r.responses, now) {
			Ok(interval) => intervals.push((market.pair, interval)),
			Err(e) => missing.push((*name, String::from_utf8_lossy(&e.0).into_owned())),
		}
	});
	failures.iter().for_each(|(id, failure)| {
		missing.push((stored[id.0 as usize].0, fetch_reason(failure)));
	});

	let n = intervals.len();
	let m = stored.len();
	let (aggregates, _) = OrderBookPricing::aggregate(
		intervals,
		&[PAIR, USDT_PAIR],
		|_| Vec::new(),
		|_| 1,
		Default::default(),
	);
	println!("{n}/{m} priced");
	aggregates.iter().for_each(|a| match a.price {
		Some(price) => println!("  {:?}: {price}", a.pair),
		None => println!("  {:?}: no price", a.pair),
	});
	missing.iter().for_each(|(name, reason)| println!("  {name}: {reason}"));

	assert!(n > 0, "no market could be fetched and priced");
}
