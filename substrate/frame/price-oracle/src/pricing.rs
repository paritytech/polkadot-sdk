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

//! Order book pricing: the execution band.
//!
//! [`price_market`] reads the order book and latest trade time from a market's query responses.
//! It converts contract amounts to base asset units using `contract_size` and computes one
//! [`Interval`] per healthy market. [`price_pairs`] combines these intervals with equal weight,
//! using this tick's cross rates and the node's previous price `p`, initially unset.
//!
//! 1. **Select books.** Exclude missing books, books with no level on either side, invalid levels
//!    (zero price), stale trades (age > [`StoredMarket::max_trade_age_ms`]), markets of a cross
//!    rate whose `rate` has no price, and crossed books (best bid ≥ best ask). Ignore zero amounts
//!    after validation. Empty sides are allowed. An insufficiently filled side supplies an unknown
//!    edge rather than excluding the market.
//!
//! 2. **Fill each side independently at `Q`**, [`StoredMarket::impact_size`]. Start with remaining
//!    quote amount `R = Q` and base units `B = 0`. For each level `(price, amount)`, best-first:
//!
//!    ```text
//!    spent = min(R, price × amount)
//!    B += spent / price
//!    R -= spent
//!    stop when R = 0
//!    ```
//!
//!    If fully filled, the fill price is `Q / B`.
//!
//! 3. **Make intervals.** Lower edge = bid-side fill price, or **−∞** if unfilled. Upper edge =
//!    ask-side fill price, or **+∞** if unfilled. For a cross rate `(source, rate)`, multiply the
//!    finite edges of the `source` markets by the price of `rate`.
//!
//! 4. **Aggregate.** Let `N` be the number of markets retained after step 1, and `M` the pair's
//!    market quorum. Require `N ≥ M`, and require more than `N/2` finite lower edges and more than
//!    `N/2` finite upper edges. Set `L = median(lower edges)` and `U = median(upper edges)`,
//!    retaining the −∞/+∞ edges in the sorted lists. For an even count, average the middle two
//!    values. If any requirement fails, or `0 < L ≤ U < ∞` fails, report no new price and keep `p`
//!    unchanged.
//!
//! 5. **Report and remember one price.** If `p` is unset, use `(L + U) / 2`; otherwise use:
//!
//!    ```text
//!    p = max(L, min(p, U))
//!    ```
//!
//! At each tick, run steps 1–5 first for the pairs without cross rates, such as USDT/USD, then for
//! the others, such as DOT/USD. Each node keeps its own previous price `p`, the pricing state. Use
//! this tick's price of a `rate` to convert the `source` markets, even if the price is unchanged.
//! If the `rate` has no price, skip the `source` markets for that tick.
//!
//! [`StoredMarket::impact_size`]: crate::StoredMarket::impact_size
//! [`StoredMarket::max_trade_age_ms`]: crate::StoredMarket::max_trade_age_ms

use crate::{
	error::{pricing_note, HealthError, MarketError, PricingError},
	response::{RawLevel, RawOrderBook},
	StoredMarket,
};
use alloc::{collections::BTreeMap, vec::Vec};
use codec::{Decode, Encode};
use sp_price_oracle::{market::QueryTag, PairAggregate, PairId, Price};
use sp_runtime::traits::{CheckedAdd, CheckedDiv, CheckedMul, CheckedSub, Zero};

/// The prices at which a market fills [`StoredMarket::impact_size`] on each side of its book.
///
/// [`StoredMarket::impact_size`]: crate::StoredMarket::impact_size
#[derive(Clone, Copy, PartialEq, Eq, Debug, Encode, Decode)]
pub struct Interval {
	/// Selling into the bids. `None` if the bids cannot fill it.
	pub lower: Option<Price>,
	/// Buying from the asks. `None` if the asks cannot fill it.
	pub upper: Option<Price>,
}

impl Interval {
	/// This interval with both edges multiplied by `rate`. `None` if an edge overflows.
	pub fn checked_mul(&self, rate: Price) -> Option<Self> {
		let edge = |edge: Option<Price>| match edge {
			Some(price) => price.checked_mul(&rate).map(Some),
			None => Some(None),
		};
		Some(Self { lower: edge(self.lower)?, upper: edge(self.upper)? })
	}
}

/// One level of an order book: its price, and its amount in base asset units.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Level {
	pub price: Price,
	pub amount: Price,
}

/// An order book with its amounts in base asset units, bids sorted best (highest) first and asks
/// best (lowest) first.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct OrderBook {
	pub bids: Vec<Level>,
	pub asks: Vec<Level>,
}

impl OrderBook {
	/// The book `raw` with its amounts in base asset units: one unit of a raw amount is
	/// `contract_size` base asset units.
	///
	/// Levels without a price or an amount are left out. The schema rejects the first; the
	/// contract size can leave a level too small to hold a base asset unit.
	pub fn from_raw(raw: RawOrderBook, contract_size: Price) -> Result<Self, MarketError> {
		let convert = |levels: Vec<RawLevel>| {
			levels
				.into_iter()
				.filter_map(|RawLevel { price, amount }| match amount.checked_mul(&contract_size) {
					None => Some(Err(MarketError::Overflow)),
					Some(amount) if price.is_zero() || amount.is_zero() => None,
					Some(amount) => Some(Ok(Level { price, amount })),
				})
				.collect::<Result<Vec<_>, _>>()
		};
		Ok(Self { bids: convert(raw.bids)?, asks: convert(raw.asks)? })
	}
}

/// Price a market from its query responses at the node's time `now_ms`.
///
/// Reject malformed responses, empty or crossed books, and stale trades. A side that cannot
/// fill the market's impact size contributes no edge to the interval.
pub fn price_market(
	market: &StoredMarket,
	responses: &[(QueryTag, Vec<u8>)],
	now_ms: u64,
) -> Result<Interval, MarketError> {
	let (book, latest_trade_ms) = market.parse_responses(responses)?;
	Ok(market_interval(
		&book,
		latest_trade_ms,
		now_ms,
		market.impact_size,
		market.max_trade_age_ms,
	)?)
}

/// The interval of a market from its order book, if the market is healthy: its book is not empty
/// or crossed, and its latest trade is at most `max_trade_age_ms` old.
///
/// One side may be empty or too thin to fill `impact_size`; its edge is then `None`. A book with
/// no level on either side is rejected.
fn market_interval(
	book: &OrderBook,
	latest_trade_ms: u64,
	now_ms: u64,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Result<Interval, HealthError> {
	match (book.bids.first(), book.asks.first()) {
		(None, None) => return Err(HealthError::EmptyBook),
		(Some(best_bid), Some(best_ask)) if best_bid.price >= best_ask.price => {
			return Err(HealthError::CrossedBook)
		},
		_ => {},
	}
	if now_ms.saturating_sub(latest_trade_ms) > max_trade_age_ms as u64 {
		return Err(HealthError::StaleTrades);
	}
	Ok(Interval {
		lower: fill_price(&book.bids, impact_size)?,
		upper: fill_price(&book.asks, impact_size)?,
	})
}

/// The average price at which `size` quote units are filled against `side`, walking the levels
/// in order. `None` if the side cannot fill `size`.
fn fill_price(side: &[Level], size: Price) -> Result<Option<Price>, HealthError> {
	let mut remaining = size;
	let mut received = Price::zero();
	for level in side {
		let cost = level.price.checked_mul(&level.amount).ok_or(HealthError::Overflow)?;
		if cost >= remaining {
			let partial = remaining.checked_div(&level.price).ok_or(HealthError::Overflow)?;
			received = received.checked_add(&partial).ok_or(HealthError::Overflow)?;
			remaining = Price::zero();
			break;
		}
		received = received.checked_add(&level.amount).ok_or(HealthError::Overflow)?;
		remaining = remaining.checked_sub(&cost).ok_or(HealthError::Overflow)?;
	}
	if !remaining.is_zero() || received.is_zero() {
		return Ok(None);
	}
	size.checked_div(&received).map(Some).ok_or(HealthError::Overflow)
}

/// The last price of every pair that had one.
///
/// This is the pricing state that a node holds from one tick to the next. It is empty when the
/// node's last tick did not report, and after a restart.
pub type Prices = BTreeMap<PairId, Price>;

/// The intervals of the markets of every pair.
pub type Intervals = BTreeMap<PairId, Vec<Interval>>;

/// A pair to price.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Pair {
	/// The id of the pair.
	pub id: PairId,
	/// The fewest markets needed for a band.
	pub market_quorum: u32,
	/// Other ways to price the pair, as `(source, rate)` such that `pair = source * rate`.
	pub cross_rates: Vec<(PairId, PairId)>,
}

/// The price of every pair in `pairs` from the intervals of its markets. `intervals` holds the
/// intervals of the markets of each pair, and `previous_prices` the prices of the previous tick.
///
/// A pair is priced from its own markets and from converted ones. For a cross rate
/// `(source, rate)`, such as `(DOT/USDT, USDT/USD)` for DOT/USD, each `source` market is
/// converted by multiplying both its edges by this tick's price of `rate`. Pairs without cross
/// rates are priced first, so they can be rates, and their aggregates come first. If a rate has
/// no price in this tick, its `source` markets are left out.
///
/// A pair has a band if it has at least `market_quorum` markets, more than half of them fill each
/// side, and the median lower edge is not above the median upper edge. The price is the previous
/// price if it is inside the band, otherwise the nearest edge of the band. Without a previous
/// price, it is the middle of the band. A pair without a band has no price.
pub fn price_pairs(
	pairs: &[Pair],
	intervals: &Intervals,
	previous_prices: &Prices,
) -> Vec<PairAggregate> {
	// The final aggregated result of every pair.
	let mut aggregates = Vec::<PairAggregate>::new();
	// Helper var: the prices found so far, looked up as the `rate` for the pairs with cross rates.
	let mut prices = Prices::new();

	// The prices of the pairs without cross rates are calculated first (e.g. USDT/USD). The later
	// iterations are for the pairs with cross rates (e.g. DOT/USD), where these prices are used as
	// a `rate` to convert the intervals of a `source` (e.g. DOT/USDT).
	let (plain, crossed): (Vec<_>, Vec<_>) =
		pairs.iter().partition(|pair| pair.cross_rates.is_empty());

	for pair in plain.into_iter().chain(crossed) {
		// The intervals of the pair's own markets, e.g. the DOT/USD markets.
		let mut pair_intervals = intervals.get(&pair.id).cloned().unwrap_or_default();
		// For a pair with cross rates, extend `pair_intervals` with the intervals of each
		// `source`, converted by its `rate`.
		for (source, rate) in &pair.cross_rates {
			// E.g. for DOT/USD, `source` DOT/USDT and `rate` USDT/USD.
			let (Some(sources), Some(rate)) = (intervals.get(source), prices.get(rate)) else {
				// No DOT/USDT markets or no USDT/USD price: nothing to convert.
				continue;
			};
			// Convert the intervals with the price of `rate` calculated earlier.
			pair_intervals.extend(sources.iter().filter_map(|i| i.checked_mul(*rate)));
		}

		// Price the pair, given its price from the previous state.
		let previous_price = previous_prices.get(&pair.id).copied();
		let aggregate = price_pair(pair.id, &pair_intervals, pair.market_quorum, previous_price);
		// Remember the price for the pairs that use it as a `rate`, e.g. USDT/USD for DOT/USD.
		if let Some(price) = aggregate.price {
			prices.insert(pair.id, price);
		}
		aggregates.push(aggregate);
	}
	aggregates
}

/// The band and price of `pair` from its `intervals`.
fn price_pair(
	pair: PairId,
	intervals: &[Interval],
	market_quorum: u32,
	previous: Option<Price>,
) -> PairAggregate {
	let markets = intervals.len() as u32;
	// The fill prices of the markets: on the bid side (lower), and on the ask side (upper).
	let mut lowers: Vec<Price> = intervals.iter().filter_map(|i| i.lower).collect();
	let mut uppers: Vec<Price> = intervals.iter().filter_map(|i| i.upper).collect();
	// Highest first.
	lowers.sort_unstable_by(|a, b| b.cmp(a));
	// Lowest first.
	uppers.sort_unstable();
	// The band: the median of the lower and of the upper fill prices. `None` if a side has no
	// median.
	let band = median_edge(&lowers, intervals.len()).zip(median_edge(&uppers, intervals.len()));
	let price = match band {
		// Fewer markets than the quorum.
		_ if markets < market_quorum => Err(PricingError::BelowQuorum),
		// No band.
		None => Err(PricingError::SideUnfilled),
		// The band is upside down.
		Some((lower, upper)) if lower > upper => Err(PricingError::CrossedBand),
		// The previous price if it is inside the band, otherwise the nearest edge of the band.
		// Without a previous price, the middle of the band.
		Some((lower, upper)) => Ok(previous.map_or(mean(lower, upper), |p| p.clamp(lower, upper))),
	};
	PairAggregate {
		pair,
		inputs: markets,
		quorum: market_quorum,
		price: price.ok(),
		note: pricing_note(price.err(), band, markets, lowers.len() as u32, uppers.len() as u32),
	}
}

/// The median of `prices`: the middle one, or the mean of the middle two. Returns `None` if
/// `prices` is empty. Sorts `prices`.
pub fn median(prices: &mut [Price]) -> Option<Price> {
	// Equal prices are indistinguishable, so a stable sort would give the same result.
	prices.sort_unstable();
	// All prices are given, none is missing.
	median_edge(prices, prices.len())
}

/// The median of `count` prices, where only the first part or all given in `filled`.
///
/// The `filled` is sorted. The prices that are not given located after `filled`. The median is
/// the price in the middle of all `count`, or the mean of the two if `count` is even. `None` if
/// a price in the middle is not given.
///
/// ```text
/// filled = [14, 12, 10, 8], count = 5: the third of five is 10
/// filled = [14, 12],        count = 5: the third of five is not given, `None`
/// filled = [14, 12, 10],    count = 4: the second and the third are 12 and 10, the mean is 11
/// filled = [14, 12],        count = 4: the third of four is not given, `None`
/// ```
fn median_edge(filled: &[Price], count: usize) -> Option<Price> {
	// The positions of the two middle edges; the same for an odd count.
	let first_middle = count.checked_sub(1)? / 2;
	let second_middle = count / 2;
	// The mean of an edge with itself is that edge.
	Some(mean(*filled.get(first_middle)?, *filled.get(second_middle)?))
}

/// The mean of two prices, rounded down.
fn mean(a: Price, b: Price) -> Price {
	let (low, high) = (a.min(b).into_inner(), a.max(b).into_inner());
	// From the lower one, half the way to the higher one. The sum of both could overflow.
	Price::from_inner(low + (high - low) / 2)
}

#[cfg(test)]
mod market_interval_tests {
	use super::*;
	use crate::response::parse_decimal;

	fn p(s: &str) -> Price {
		parse_decimal(s).unwrap()
	}
	fn level(price: &str, amount: &str) -> Level {
		Level { price: p(price), amount: p(amount) }
	}
	const MAX_TRADE_AGE_MS: u32 = 300_000;
	fn impact_size() -> Price {
		p("10000")
	}
	/// Bids 4.00 x 1000, 3.99 x 5000; asks 4.02 x 1000, 4.03 x 5000.
	fn book() -> OrderBook {
		OrderBook {
			bids: vec![level("4.00", "1000"), level("3.99", "5000")],
			asks: vec![level("4.02", "1000"), level("4.03", "5000")],
		}
	}

	#[test]
	fn fill_price_walks_levels() {
		// 10000 quote into asks: 1000 @ 4.02 = 4020, remaining 5980 @ 4.03 = 1483.87 units.
		let received = p("1000") + p("5980").checked_div(&p("4.03")).unwrap();
		assert_eq!(fill_price(&book().asks, p("10000")), Ok(Some(p("10000") / received)));
		// Exactly one level.
		assert_eq!(fill_price(&book().asks, p("4020")), Ok(Some(p("4.02"))));
		// Too thin, or empty: no fill.
		assert_eq!(fill_price(&book().asks, p("100000")), Ok(None));
		assert_eq!(fill_price(&[], p("1")), Ok(None));
	}

	#[test]
	fn interval_is_the_fill_of_each_side() {
		let interval = market_interval(&book(), 0, 0, impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_eq!(interval.lower, fill_price(&book().bids, p("10000")).unwrap());
		assert_eq!(interval.upper, fill_price(&book().asks, p("10000")).unwrap());
		assert!(interval.lower.unwrap() < p("4.00") && interval.upper.unwrap() > p("4.02"));
	}

	#[test]
	fn a_side_that_cannot_fill_has_no_edge() {
		// Thin: neither side fills, the market still gives an interval.
		let interval = market_interval(&book(), 0, 0, p("1000000"), MAX_TRADE_AGE_MS);
		assert_eq!(interval, Ok(Interval { lower: None, upper: None }));
		// Empty asks.
		let mut b = book();
		b.asks.clear();
		let interval = market_interval(&b, 0, 0, impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert!(interval.lower.is_some());
		assert_eq!(interval.upper, None);
	}

	#[test]
	fn a_wide_book_is_priced() {
		let mut b = book();
		b.asks = vec![level("8.00", "5000")];
		let interval = market_interval(&b, 0, 0, impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_eq!(interval.upper, Some(p("8.00")));
	}

	#[test]
	fn health_checks_reject() {
		let now = 1_000_000;
		// No level on either side.
		assert_eq!(
			market_interval(&OrderBook::default(), now, now, impact_size(), MAX_TRADE_AGE_MS),
			Err(HealthError::EmptyBook)
		);
		// Crossed, and touching.
		let mut b = book();
		b.bids[0].price = p("4.03");
		assert_eq!(
			market_interval(&b, now, now, impact_size(), MAX_TRADE_AGE_MS),
			Err(HealthError::CrossedBook)
		);
		b.bids[0].price = p("4.02");
		assert_eq!(
			market_interval(&b, now, now, impact_size(), MAX_TRADE_AGE_MS),
			Err(HealthError::CrossedBook)
		);
		// Stale trades; the limit itself passes.
		assert!(
			market_interval(&book(), now, now + 300_000, impact_size(), MAX_TRADE_AGE_MS).is_ok()
		);
		assert_eq!(
			market_interval(&book(), now, now + 300_001, impact_size(), MAX_TRADE_AGE_MS),
			Err(HealthError::StaleTrades)
		);
	}
}

#[cfg(test)]
mod band_tests {
	use super::*;
	use crate::response::parse_decimal;

	const DOT_USDT: PairId = PairId(1);
	const DOT_USD: PairId = PairId(2);
	const USDT_USD: PairId = PairId(3);

	/// A pair without cross rates.
	fn pair(id: PairId, market_quorum: u32) -> Pair {
		Pair { id, market_quorum, cross_rates: vec![] }
	}
	/// The three pairs with quorum 1; DOT/USD is also priced from DOT/USDT.
	fn pairs() -> Vec<Pair> {
		let dot_usd =
			Pair { id: DOT_USD, market_quorum: 1, cross_rates: vec![(DOT_USDT, USDT_USD)] };
		vec![pair(DOT_USDT, 1), dot_usd, pair(USDT_USD, 1)]
	}

	fn p(s: &str) -> Price {
		parse_decimal(s).unwrap()
	}
	/// An interval; `-` is an edge that does not fill.
	fn i(lower: &str, upper: &str) -> Interval {
		let edge = |s: &str| (s != "-").then(|| p(s));
		Interval { lower: edge(lower), upper: edge(upper) }
	}
	/// The aggregate of `pair`.
	fn of(aggregates: &[PairAggregate], pair: PairId) -> &PairAggregate {
		aggregates.iter().find(|a| a.pair == pair).unwrap()
	}
	/// Aggregate `markets` of DOT/USD alone, quorum 1.
	fn dot_usd(markets: &[Interval], previous: Option<&str>) -> PairAggregate {
		let markets = BTreeMap::from([(DOT_USD, markets.to_vec())]);
		let previous = previous.map(|s| (DOT_USD, p(s))).into_iter().collect();
		let mut aggregates = price_pairs(&[pair(DOT_USD, 1)], &markets, &previous);
		aggregates.remove(0)
	}

	#[test]
	fn band_is_the_median_of_each_edge() {
		// The example of the design: E has no bids.
		let markets = [
			i("1.1487", "1.1513"),
			i("1.1480", "1.1520"),
			i("1.1490", "1.1510"),
			i("1.1470", "1.1540"),
			i("-", "1.1530"),
		];
		let a = dot_usd(&markets, None);
		// L 1.1480, U 1.1520: the price starts in the middle.
		assert_eq!(a.price, Some(p("1.15")));
		assert_eq!(a.note, b"L 1.148, U 1.152, bids 4/5, asks 5/5".to_vec());
		assert_eq!((a.inputs, a.quorum), (5, 1));
	}

	#[test]
	fn even_count_takes_the_mean_of_the_middle_two() {
		let markets = [i("1.10", "1.20"), i("1.12", "1.22"), i("1.14", "1.24"), i("-", "1.26")];
		// Lowers -, 1.10, 1.12, 1.14: L = 1.11. Uppers 1.20, 1.22, 1.24, 1.26: U = 1.23.
		assert_eq!(dot_usd(&markets, None).price, Some(p("1.17")));
	}

	#[test]
	fn previous_price_moves_into_the_band() {
		let markets = [i("1.148", "1.152")];
		// Inside: unchanged. Above: to U. Below: to L.
		assert_eq!(dot_usd(&markets, Some("1.150")).price, Some(p("1.150")));
		assert_eq!(dot_usd(&markets, Some("1.160")).price, Some(p("1.152")));
		assert_eq!(dot_usd(&markets, Some("1.140")).price, Some(p("1.148")));
	}

	#[test]
	fn ticks_of_the_design() {
		// The ticks of the design's table, each with the previous tick's price.
		let mut previous = Prices::new();
		for (lower, upper, want) in [
			("1.148", "1.152", "1.150"),
			("1.146", "1.151", "1.150"),
			("1.138", "1.144", "1.144"),
			("1.128", "1.134", "1.134"),
			("1.136", "1.142", "1.136"),
		] {
			let markets = BTreeMap::from([(DOT_USD, vec![i(lower, upper)])]);
			let aggregates = price_pairs(&[pair(DOT_USD, 1)], &markets, &previous);
			assert_eq!(aggregates[0].price, Some(p(want)));
			previous.insert(DOT_USD, p(want));
		}
	}

	#[test]
	fn more_than_half_must_fill_each_side() {
		// 3 of 5 fill both sides: a band, from the filled ones.
		let markets = [i("1.0", "1.2"), i("1.1", "1.3"), i("1.2", "1.4"), i("-", "-"), i("-", "-")];
		let a = dot_usd(&markets, None);
		assert_eq!(a.note, b"L 1, U 1.4, bids 3/5, asks 3/5".to_vec());
		// 2 of 4 is not more than half.
		let markets = [i("1.0", "1.2"), i("1.1", "1.3"), i("-", "1.4"), i("-", "1.5")];
		let a = dot_usd(&markets, None);
		assert_eq!(a.price, None);
		assert_eq!(a.note, b"side_unfilled, bids 2/4, asks 4/4".to_vec());
	}

	#[test]
	fn market_quorum_counts_markets_that_fill_nothing() {
		let markets = BTreeMap::from([(DOT_USD, vec![i("1.0", "1.2"), i("-", "-")])]);
		let a = price_pairs(&[pair(DOT_USD, 3)], &markets, &Prices::new());
		assert_eq!(
			(a[0].price, a[0].note.clone()),
			(None, b"below_quorum, bids 1/2, asks 1/2".to_vec())
		);
		let a = price_pairs(&[pair(DOT_USD, 2)], &markets, &Prices::new());
		// Two markets pass the quorum, but one filled side of two is not more than half.
		assert_eq!(a[0].price, None);
	}

	#[test]
	fn no_markets_no_price() {
		let a = dot_usd(&[], None);
		assert_eq!((a.price, a.note), (None, b"below_quorum, bids 0/0, asks 0/0".to_vec()));
	}

	#[test]
	fn cross_rate_converts_both_edges_with_the_rate_price() {
		let markets = BTreeMap::from([
			(USDT_USD, vec![i("0.998", "1.002")]),
			(DOT_USDT, vec![i("4.00", "4.02")]),
			(DOT_USD, vec![i("3.99", "4.03")]),
		]);
		let aggregates = price_pairs(&pairs(), &markets, &Prices::new());
		// USDT/USD starts at 1.000. DOT/USD: 3.99 and 4.00, 4.02 and 4.03: L 3.995, U 4.025.
		assert_eq!(of(&aggregates, USDT_USD).price, Some(p("1")));
		assert_eq!(of(&aggregates, DOT_USD).price, Some(p("4.01")));
		assert_eq!(of(&aggregates, DOT_USD).inputs, 2);
		// The pairs without cross rates come first.
		let order: Vec<_> = aggregates.iter().map(|a| a.pair).collect();
		assert_eq!(order, vec![DOT_USDT, USDT_USD, DOT_USD]);
	}

	#[test]
	fn rate_uses_its_price_of_this_tick() {
		// USDT/USD was 1.001; its band 0.998 to 1.000 moves it to 1.000, and that converts.
		let markets = BTreeMap::from([
			(USDT_USD, vec![i("0.998", "1.000")]),
			(DOT_USDT, vec![i("4.00", "4.00")]),
		]);
		let previous = [(USDT_USD, p("1.001"))].into_iter().collect();
		let aggregates = price_pairs(&pairs(), &markets, &previous);
		assert_eq!(of(&aggregates, DOT_USD).price, Some(p("4.00")));
	}

	#[test]
	fn no_rate_leaves_out_the_markets_it_converts() {
		// USDT/USD has no markets, so DOT/USDT does not count towards DOT/USD.
		let markets = BTreeMap::from([
			(DOT_USDT, vec![i("4.00", "4.02")]),
			(DOT_USD, vec![i("3.99", "4.03")]),
		]);
		let aggregates = price_pairs(&pairs(), &markets, &Prices::new());
		assert_eq!(of(&aggregates, DOT_USD).inputs, 1);
		assert_eq!(of(&aggregates, DOT_USD).price, Some(p("4.01")));
	}

	#[test]
	fn crossed_band_has_no_price() {
		// Converted with a rate far off, the edges of two pools of markets cross.
		let markets = [i("1.30", "1.40"), i("1.31", "1.41"), i("1.00", "1.10")];
		// Lowers 1.00, 1.30, 1.31: L 1.30. Uppers 1.10, 1.40, 1.41: U 1.40. Not crossed.
		assert_eq!(dot_usd(&markets, None).price, Some(p("1.35")));
		// One market with its lower edge above its upper one cannot come from a book, but is
		// still caught.
		let a = dot_usd(&[i("1.2", "1.1")], None);
		assert_eq!(a.price, None);
		assert_eq!(a.note, b"crossed_band, L 1.2, U 1.1, bids 1/1, asks 1/1".to_vec());
	}

	#[test]
	fn median_edge_counts_unfilled_edges_as_furthest_out() {
		// (filled edges from the middle outwards, count of all edges, median)
		let cases: &[(&[&str], usize, Option<&str>)] = &[
			// No markets.
			(&[], 0, None),
			// One market.
			(&["1.0"], 1, Some("1.0")),
			(&[], 1, None),
			// Two markets: the mean of both, so both must fill.
			(&["1.148", "1.146"], 2, Some("1.147")),
			(&["1.148"], 2, None),
			// Three markets: the second, so one may be unfilled.
			(&["3", "2", "1"], 3, Some("2")),
			(&["3", "2"], 3, Some("2")),
			(&["3"], 3, None),
			// Four markets: the mean of the second and third, so one may be unfilled.
			(&["4", "3", "2", "1"], 4, Some("2.5")),
			(&["4", "3", "2"], 4, Some("2.5")),
			(&["4", "3"], 4, None),
			// Five markets: the third, so two may be unfilled.
			(&["5", "4", "3", "2", "1"], 5, Some("3")),
			(&["5", "4", "3"], 5, Some("3")),
			(&["5", "4"], 5, None),
			// Six markets: the mean of the third and fourth, so two may be unfilled.
			(&["6", "5", "4", "3"], 6, Some("3.5")),
			(&["6", "5", "4"], 6, None),
		];
		for (filled, count, want) in cases {
			let filled: Vec<Price> = filled.iter().map(|s| p(s)).collect();
			assert_eq!(
				median_edge(&filled, *count),
				want.map(p),
				"{} filled of {count}",
				filled.len()
			);
		}
	}
}

#[cfg(test)]
mod median_tests {
	use super::*;

	fn p(units: u128, thousandths: u128) -> Price {
		Price::from_rational(units * 1_000 + thousandths, 1_000)
	}

	#[test]
	fn median_of_nothing_is_none() {
		assert_eq!(median(&mut []), None);
	}

	#[test]
	fn median_of_one_is_that_one() {
		assert_eq!(median(&mut [p(4, 200)]), Some(p(4, 200)));
	}

	#[test]
	fn median_of_odd_count_is_the_middle_one() {
		let mut prices = [p(4, 300), p(4, 100), p(9, 0), p(4, 200), p(0, 1)];
		assert_eq!(median(&mut prices), Some(p(4, 200)));
	}

	#[test]
	fn median_of_even_count_is_the_mean_of_the_middle_two() {
		let mut prices = [p(4, 400), p(4, 100), p(4, 200), p(9, 0)];
		assert_eq!(median(&mut prices), Some(p(4, 300)));
	}

	#[test]
	fn mean_of_two_rounds_down_on_odd_inner_sum() {
		let a = Price::from_inner(3);
		let b = Price::from_inner(4);
		assert_eq!(median(&mut [a, b]), Some(Price::from_inner(3)));
		assert_eq!(
			median(&mut [Price::from_inner(u128::MAX), Price::from_inner(u128::MAX)]),
			Some(Price::from_inner(u128::MAX))
		);
	}

	#[test]
	fn mean_of_a_price_with_itself_is_that_price() {
		for inner in [0, 1, 2, 3, u128::MAX - 1, u128::MAX] {
			let price = Price::from_inner(inner);
			assert_eq!(mean(price, price), price);
		}
	}
}
