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

//! How to read the responses of a market's queries.
//!
//! A [`ResponseSchema`] describes where in a JSON document the data sits. The interpreter turns a
//! response into a [`RawOrderBook`] or the latest trade time, rejecting the whole response on
//! any malformed element rather than returning partial data.

use crate::error::ResponseError;
use alloc::vec::Vec;
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use frame_support::{traits::ConstU32, BoundedVec};
use scale_info::TypeInfo;
use serde_json::Value;
use sp_price_oracle::Price;
use sp_runtime::traits::Zero;

pub type MaxKey = ConstU32<32>;
pub type MaxPathDepth = ConstU32<8>;

/// How to read a response.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub enum ResponseSchema {
	/// An order book.
	OrderBook {
		/// Path to the array of bid levels.
		bids: Path,
		/// Path to the array of ask levels.
		asks: Path,
		/// Layout of one level.
		layout: LevelLayout,
	},
	/// A list of recent trades.
	Trades {
		/// Path to the array of trades, or to a single trade.
		trades: Path,
		/// Path from one trade to its timestamp.
		time: Path,
		/// Encoding of the timestamp.
		format: TimestampFormat,
	},
}

/// Market data extracted from a single query response.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ParsedResponse {
	OrderBook(RawOrderBook),
	/// Unix time of the latest trade, in milliseconds.
	LatestTradeMs(u64),
}

impl ResponseSchema {
	/// Parse `body` according to this schema.
	pub fn parse(&self, body: &[u8]) -> Result<ParsedResponse, ResponseError> {
		let doc: Value = serde_json::from_slice(body).map_err(|_| ResponseError::NotJson)?;
		let select = |path: &Path| value_at(&doc, path).ok_or(ResponseError::PathNotFound);
		match self {
			Self::OrderBook { bids, asks, layout } => {
				let bids = layout.parse_side(select(bids)?)?;
				let asks = layout.parse_side(select(asks)?)?;
				Ok(ParsedResponse::OrderBook(RawOrderBook::from_sides(bids, asks)))
			},
			Self::Trades { trades, time, format } => {
				let value = select(trades)?;
				let rows = match value {
					Value::Array(rows) => rows.as_slice(),
					Value::Object(_) => core::slice::from_ref(value),
					_ => return Err(ResponseError::NotAnArray),
				};
				let mut latest = None;
				for row in rows {
					let ms = value_at(row, time)
						.and_then(|value| format.parse_unix_ms(value))
						.ok_or(ResponseError::MalformedTime)?;
					latest = Some(latest.map_or(ms, |n: u64| n.max(ms)));
				}
				latest.map(ParsedResponse::LatestTradeMs).ok_or(ResponseError::NoTrades)
			},
		}
	}
}

/// A sequence of steps relative to a JSON value. An empty path selects that value.
pub type Path = BoundedVec<PathStep, MaxPathDepth>;

/// One step into a JSON document.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub enum PathStep {
	/// The value under this key of an object.
	Key(BoundedVec<u8, MaxKey>),
	/// The element at this index of an array.
	Index(u32),
}

impl PathStep {
	/// The step selecting the value under `key`, or `None` if `key` exceeds [`MaxKey`].
	pub fn key(key: &str) -> Option<Self> {
		key.as_bytes().to_vec().try_into().ok().map(PathStep::Key)
	}
}

/// Where the price and amount of one order book level sit.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub enum LevelLayout {
	/// A level is an array; price and amount are at these positions.
	Array { price: u32, amount: u32 },
	/// A level is an object; price and amount are under these keys.
	Object { price: BoundedVec<u8, MaxKey>, amount: BoundedVec<u8, MaxKey> },
}

impl LevelLayout {
	/// Parse all levels of one side. A side may be empty. Any malformed level fails the side.
	fn parse_side(&self, side: &Value) -> Result<Vec<RawLevel>, ResponseError> {
		let rows = side.as_array().ok_or(ResponseError::NotAnArray)?;
		rows.iter().filter_map(|row| self.parse_level(row).transpose()).collect()
	}

	/// Both fields are required. Reject zero prices and skip levels with zero amount.
	fn parse_level(&self, row: &Value) -> Result<Option<RawLevel>, ResponseError> {
		let (price, amount) = match self {
			LevelLayout::Array { price, amount } => {
				(row.get(*price as usize), row.get(*amount as usize))
			},
			LevelLayout::Object { price, amount } => (
				core::str::from_utf8(price).ok().and_then(|k| row.get(k)),
				core::str::from_utf8(amount).ok().and_then(|k| row.get(k)),
			),
		};
		let price = price.and_then(decimal_of).ok_or(ResponseError::MalformedLevel)?;
		let amount = amount.and_then(decimal_of).ok_or(ResponseError::MalformedLevel)?;
		if price.is_zero() {
			return Err(ResponseError::MalformedLevel);
		}
		Ok((!amount.is_zero()).then_some(RawLevel { price, amount }))
	}
}

/// How a trade's timestamp is encoded.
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
pub enum TimestampFormat {
	/// Unix time in seconds, possibly fractional.
	Seconds,
	/// Unix time in milliseconds.
	Milliseconds,
	/// Unix time in nanoseconds.
	Nanoseconds,
	/// ISO 8601 UTC, e.g. `2026-08-14T12:34:56.789Z`.
	Iso8601,
}

impl TimestampFormat {
	/// Parse a timestamp in this format, as Unix milliseconds.
	fn parse_unix_ms(self, value: &Value) -> Option<u64> {
		let text = str_of(value)?;
		const ONE: u128 = 1_000_000_000_000_000_000;
		// Numeric formats: scale to milliseconds through the decimal parser (18 places of
		// precision). The divisor turns the parsed value, which has 18 decimal places, into
		// milliseconds.
		let divisor = match self {
			Self::Iso8601 => return parse_iso8601_ms(text),
			Self::Seconds => ONE / 1_000,
			Self::Milliseconds => ONE,
			Self::Nanoseconds => ONE * 1_000_000,
		};
		let value = parse_decimal(text)?.into_inner();
		u64::try_from(value / divisor).ok()
	}
}

/// One level of an order book as the exchange reports it: price and amount, both positive.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RawLevel {
	pub price: Price,
	/// In the units of the exchange, which can be contracts.
	pub amount: Price,
}

/// An order book as the exchange reports it, with bids sorted best (highest) first and asks best
/// (lowest) first.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RawOrderBook {
	pub bids: Vec<RawLevel>,
	pub asks: Vec<RawLevel>,
}

impl RawOrderBook {
	/// Put the best price first on each side, regardless of the exchange's ordering.
	fn from_sides(mut bids: Vec<RawLevel>, mut asks: Vec<RawLevel>) -> Self {
		bids.sort_unstable_by_key(|level| core::cmp::Reverse(level.price));
		asks.sort_unstable_by_key(|level| level.price);
		Self { bids, asks }
	}
}

/// Follow `path` from the document root or from an individual trade.
fn value_at<'a>(mut value: &'a Value, path: &Path) -> Option<&'a Value> {
	for step in path {
		value = match step {
			PathStep::Key(key) => value.get(core::str::from_utf8(key).ok()?),
			PathStep::Index(i) => value.get(*i as usize),
		}?;
	}
	Some(value)
}

/// The text of a JSON number or of a JSON string. `None` for any other value.
///
/// A JSON number is taken as its text in the response and never as a float, so no digit is lost.
/// This relies on the `arbitrary_precision` feature of `serde_json`, which keeps a number as text;
/// without the feature [`serde_json::Number::as_str`] does not exist.
fn str_of(value: &Value) -> Option<&str> {
	match value {
		Value::Number(n) => Some(n.as_str()),
		Value::String(s) => Some(s.as_str()),
		_ => None,
	}
}

/// A non-negative decimal given as a JSON number or as a string.
fn decimal_of(value: &Value) -> Option<Price> {
	str_of(value).and_then(parse_decimal)
}

/// Unix milliseconds of an ISO 8601 UTC timestamp `YYYY-MM-DDThh:mm:ss[.fff...]Z`.
fn parse_iso8601_ms(s: &str) -> Option<u64> {
	let b = s.as_bytes();
	if b.len() < 20 ||
		b[4] != b'-' ||
		b[7] != b'-' ||
		b[10] != b'T' ||
		b[13] != b':' ||
		b[16] != b':'
	{
		return None;
	}
	let num = |r: core::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
	let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
	let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
	if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
		return None;
	}
	// Optional fraction, then a mandatory 'Z'.
	let mut i = 19;
	let mut millis = 0u64;
	if b.get(i) == Some(&b'.') {
		i += 1;
		let start = i;
		while i < b.len() && b[i].is_ascii_digit() {
			i += 1;
		}
		let frac = &s[start..i];
		if frac.is_empty() {
			return None;
		}
		let first3 = &frac[..frac.len().min(3)];
		millis = first3.parse::<u64>().ok()? * 10u64.pow(3 - first3.len() as u32);
	}
	if b.get(i) != Some(&b'Z') || i + 1 != b.len() {
		return None;
	}
	// Days from civil date (Howard Hinnant's algorithm).
	let yy = if mo <= 2 { y - 1 } else { y };
	let era = if yy >= 0 { yy } else { yy - 399 } / 400;
	let yoe = yy - era * 400;
	let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
	let days = era * 146_097 + (yoe * 365 + yoe / 4 - yoe / 100 + doy) - 719_468;
	let secs = days * 86_400 + h * 3_600 + mi * 60 + sec;
	u64::try_from(secs).ok()?.checked_mul(1_000)?.checked_add(millis)
}

/// Parse a non-negative decimal number such as `4.206`, `12`, `.5` or `1e-3` into a [`Price`].
///
/// Digits beyond the 18 decimal places of [`Price`] are dropped. Returns `None` for anything
/// that is not a plain decimal number or does not fit.
pub fn parse_decimal(s: &str) -> Option<Price> {
	const DECIMALS: i64 = 18;

	let (mantissa, exponent) = match s.find(['e', 'E']) {
		Some(i) => (&s[..i], s[i + 1..].parse::<i32>().ok()? as i64),
		None => (s, 0),
	};
	let (int_part, frac_part) = match mantissa.find('.') {
		Some(i) => (&mantissa[..i], &mantissa[i + 1..]),
		None => (mantissa, ""),
	};
	if int_part.is_empty() && frac_part.is_empty() {
		return None;
	}
	let digits: alloc::vec::Vec<u8> = int_part.bytes().chain(frac_part.bytes()).collect();
	if !digits.iter().all(u8::is_ascii_digit) {
		return None;
	}

	// The inner value is the first `keep` digits of `digits`, padded with zeros on the right.
	let keep = int_part.len() as i64 + exponent + DECIMALS;
	if keep <= 0 {
		return Some(Price::zero());
	}
	let keep = keep as usize;
	let used = keep.min(digits.len());
	let mut inner: u128 = 0;
	for d in &digits[..used] {
		inner = inner.checked_mul(10)?.checked_add((d - b'0') as u128)?;
	}
	if inner == 0 {
		return Some(Price::zero());
	}
	let padding = u32::try_from(keep - used).ok()?;
	Some(Price::from_inner(inner.checked_mul(10u128.checked_pow(padding)?)?))
}

#[cfg(test)]
mod tests {
	use super::*;
	use sp_runtime::FixedPointNumber;

	fn key(k: &str) -> PathStep {
		PathStep::key(k).unwrap()
	}
	fn path(steps: Vec<PathStep>) -> Path {
		steps.try_into().unwrap()
	}
	fn p(s: &str) -> Price {
		parse_decimal(s).unwrap()
	}

	fn binance_book() -> ResponseSchema {
		ResponseSchema::OrderBook {
			bids: path(vec![key("bids")]),
			asks: path(vec![key("asks")]),
			layout: LevelLayout::Array { price: 0, amount: 1 },
		}
	}

	#[test]
	fn reads_and_sorts_an_order_book() {
		let body = br#"{"bids":[["3.99","25"],["4.00","10"]],"asks":[["4.02","35"],["4.01",8]]}"#;
		let Ok(ParsedResponse::OrderBook(book)) = binance_book().parse(body) else { panic!() };
		assert_eq!(book.bids[0], RawLevel { price: p("4.00"), amount: p("10") });
		assert_eq!(book.bids[1].price, p("3.99"));
		assert_eq!(book.asks[0], RawLevel { price: p("4.01"), amount: p("8") });
	}

	#[test]
	fn json_numbers_keep_every_digit() {
		// 18 decimal places and 19 significant digits: more than a float holds.
		let body =
			br#"{"bids":[[4.123456789012345678,1e-18]],"asks":[[4.2e0,12345678901234567.5]]}"#;
		let Ok(ParsedResponse::OrderBook(book)) = binance_book().parse(body) else { panic!() };
		assert_eq!(book.bids[0].price.into_inner(), 4_123_456_789_012_345_678);
		assert_eq!(book.bids[0].amount.into_inner(), 1);
		assert_eq!(book.asks[0].price, p("4.2"));
		assert_eq!(
			book.asks[0].amount.into_inner(),
			12_345_678_901_234_567_500_000_000_000_000_000,
		);
	}

	#[test]
	fn nested_path_and_object_levels() {
		let schema = ResponseSchema::OrderBook {
			bids: path(vec![key("result"), key("XDOTUSD"), key("bids")]),
			asks: path(vec![key("result"), key("XDOTUSD"), key("asks")]),
			layout: LevelLayout::Object {
				price: b"p".to_vec().try_into().unwrap(),
				amount: b"q".to_vec().try_into().unwrap(),
			},
		};
		let body =
			br#"{"result":{"XDOTUSD":{"bids":[{"p":"4","q":"1","t":1}],"asks":[{"p":"5","q":"2"}]}}}"#;
		let Ok(ParsedResponse::OrderBook(book)) = schema.parse(body) else { panic!() };
		assert_eq!(book.bids[0].price, p("4"));
		assert_eq!(book.asks[0].amount, p("2"));
	}

	#[test]
	fn malformed_level_fails_the_whole_book() {
		assert_eq!(
			binance_book().parse(br#"{"bids":[["4.00","10"],["oops"]],"asks":[["4.01","1"]]}"#),
			Err(ResponseError::MalformedLevel)
		);
		assert_eq!(
			binance_book().parse(br#"{"bids":[["0","10"]],"asks":[["4.01","1"]]}"#),
			Err(ResponseError::MalformedLevel)
		);
		assert_eq!(
			binance_book().parse(br#"{"bids":[["4.00"]],"asks":[]}"#),
			Err(ResponseError::MalformedLevel)
		);
		assert_eq!(binance_book().parse(br#"{"asks":[]}"#), Err(ResponseError::PathNotFound));
	}

	#[test]
	fn empty_sides_and_zero_amounts() {
		let parse = |body: &[u8]| {
			let Ok(ParsedResponse::OrderBook(book)) = binance_book().parse(body) else { panic!() };
			book
		};
		// An empty side is read as empty.
		let book = parse(br#"{"bids":[],"asks":[["4.01","1"]]}"#);
		assert!(book.bids.is_empty());
		assert_eq!(book.asks, vec![RawLevel { price: p("4.01"), amount: p("1") }]);
		// A level with zero amount is left out, even the best one.
		let book = parse(br#"{"bids":[["4.00","0"],["3.99","2"]],"asks":[["4.01","0"]]}"#);
		assert_eq!(book.bids, vec![RawLevel { price: p("3.99"), amount: p("2") }]);
		assert!(book.asks.is_empty());
		assert_eq!(binance_book().parse(b"not json"), Err(ResponseError::NotJson));
	}

	#[test]
	fn latest_trade_in_each_timestamp_format() {
		let parse = |format, body: &[u8], time: Vec<PathStep>| {
			ResponseSchema::Trades { trades: path(vec![]), time: path(time), format }.parse(body)
		};
		assert_eq!(
			parse(
				TimestampFormat::Milliseconds,
				br#"[{"time":100},{"time":300},{"time":200}]"#,
				vec![key("time")]
			),
			Ok(ParsedResponse::LatestTradeMs(300))
		);
		assert_eq!(
			parse(TimestampFormat::Seconds, br#"[{"t":"1786708800.5"}]"#, vec![key("t")]),
			Ok(ParsedResponse::LatestTradeMs(1_786_708_800_500))
		);
		assert_eq!(
			parse(
				TimestampFormat::Nanoseconds,
				br#"[["DOT",1786708800500000000]]"#,
				vec![PathStep::Index(1)]
			),
			Ok(ParsedResponse::LatestTradeMs(1_786_708_800_500))
		);
		assert_eq!(
			parse(
				TimestampFormat::Iso8601,
				br#"[{"time":"2026-08-14T12:00:00.500Z"}]"#,
				vec![key("time")]
			),
			Ok(ParsedResponse::LatestTradeMs(1_786_708_800_500))
		);
		assert_eq!(
			parse(TimestampFormat::Milliseconds, br#"[]"#, vec![key("time")]),
			Err(ResponseError::NoTrades)
		);
		assert_eq!(
			parse(TimestampFormat::Milliseconds, br#"[{"time":1},{"x":2}]"#, vec![key("time")]),
			Err(ResponseError::MalformedTime)
		);
	}

	#[test]
	fn a_single_trade_is_read_like_a_list() {
		let schema = ResponseSchema::Trades {
			trades: path(vec![key("ticker")]),
			time: path(vec![key("lastTime")]),
			format: TimestampFormat::Iso8601,
		};
		assert_eq!(
			schema.parse(br#"{"ticker":{"last":1.01,"lastTime":"2026-08-14T12:00:00.5Z"}}"#),
			Ok(ParsedResponse::LatestTradeMs(1_786_708_800_500))
		);
		assert_eq!(schema.parse(br#"{"ticker":"1.01"}"#), Err(ResponseError::NotAnArray));
		assert_eq!(schema.parse(br#"{}"#), Err(ResponseError::PathNotFound));
		assert_eq!(schema.parse(br#"{"ticker":{}}"#), Err(ResponseError::MalformedTime));
	}

	#[test]
	fn iso8601_edge_cases() {
		assert_eq!(parse_iso8601_ms("1970-01-01T00:00:00Z"), Some(0));
		assert_eq!(parse_iso8601_ms("2026-08-14T12:00:00.5Z"), Some(1_786_708_800_500));
		assert_eq!(parse_iso8601_ms("2026-08-14T12:00:00.123456Z"), Some(1_786_708_800_123));
		assert_eq!(parse_iso8601_ms("2026-08-14T12:00:00"), None);
		assert_eq!(parse_iso8601_ms("2026-13-14T12:00:00Z"), None);
		assert_eq!(parse_iso8601_ms("not a date"), None);
	}

	#[test]
	fn price_type_has_expected_precision() {
		assert_eq!(Price::accuracy(), 1_000_000_000_000_000_000);
	}
}

#[cfg(test)]
mod parse_decimal_tests {
	use super::*;

	fn p(units: u128, thousandths: u128) -> Price {
		Price::from_rational(units * 1_000 + thousandths, 1_000)
	}

	const ACC: u128 = 1_000_000_000_000_000_000;

	/// Deterministic pseudo random `u128` values, spread across all magnitudes.
	fn pseudo_random_inners(n: usize) -> impl Iterator<Item = u128> {
		let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
		(0..n).map(move |i| {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			let wide = ((state as u128) << 64) | (state.rotate_left(29) as u128);
			// Vary the magnitude, so small and large values are both covered.
			wide >> (i % 128)
		})
	}

	#[test]
	fn parse_decimal_works() {
		assert_eq!(parse_decimal("4.206"), Some(p(4, 206)));
		assert_eq!(parse_decimal("4.20600000"), Some(p(4, 206)));
		assert_eq!(parse_decimal("12"), Some(p(12, 0)));
		assert_eq!(parse_decimal("0012.5"), Some(p(12, 500)));
		assert_eq!(parse_decimal(".5"), Some(p(0, 500)));
		assert_eq!(parse_decimal("1."), Some(p(1, 0)));
		assert_eq!(parse_decimal("0"), Some(Price::zero()));
		assert_eq!(parse_decimal("0.000"), Some(Price::zero()));
		assert_eq!(parse_decimal("1e-3"), Some(p(0, 1)));
		assert_eq!(parse_decimal("1e+3"), Some(p(1_000, 0)));
		assert_eq!(parse_decimal("4.206E2"), Some(p(420, 600)));
		assert_eq!(parse_decimal("4206e-3"), Some(p(4, 206)));
		assert_eq!(parse_decimal("0.4206e1"), Some(p(4, 206)));
		assert_eq!(parse_decimal("1e-18"), Some(Price::from_inner(1)));
		assert_eq!(parse_decimal("0.000000000000000001"), Some(Price::from_inner(1)));
		// Truncation past 18 places.
		assert_eq!(parse_decimal("1e-19"), Some(Price::zero()));
		assert_eq!(parse_decimal("0.0000000000000000019"), Some(Price::from_inner(1)));
		assert_eq!(
			parse_decimal("4.2069999999999999999999"),
			Some(Price::from_inner(4_206_999_999_999_999_999))
		);
		// Largest representable value.
		assert_eq!(
			parse_decimal("340282366920938463463.374607431768211455"),
			Some(Price::from_inner(u128::MAX))
		);
	}

	#[test]
	fn parse_decimal_rejects_garbage() {
		for s in [
			"", ".", "-1", "+1", "1.2.3", "abc", "1,5", " 1", "1 ", "1e", "e3", "1e1.5", "1e+",
			"0x10", "NaN", "inf", "1_000", "１", "1.-5", "--1", "1e--3",
		] {
			assert_eq!(parse_decimal(s), None, "{s:?}");
		}
	}

	#[test]
	fn parse_decimal_rejects_values_that_do_not_fit() {
		assert_eq!(parse_decimal("340282366920938463463.374607431768211456"), None);
		assert_eq!(parse_decimal("1e21"), None);
		assert_eq!(parse_decimal("1e30"), None);
		assert_eq!(parse_decimal("999999999999999999999999"), None);
	}

	#[test]
	fn parse_decimal_survives_hostile_exponents_and_lengths() {
		// Exponents at the edge of `i32` neither overflow nor loop.
		assert_eq!(parse_decimal("1e2147483647"), None);
		assert_eq!(parse_decimal("1e-2147483648"), Some(Price::zero()));
		assert_eq!(parse_decimal("0e2147483647"), Some(Price::zero()));
		assert_eq!(parse_decimal("0.0e-2147483648"), Some(Price::zero()));
		assert_eq!(parse_decimal("1e2147483648"), None); // does not parse as i32
												   // Long runs of zeros.
		let zeros = "0".repeat(10_000);
		assert_eq!(parse_decimal(&zeros), Some(Price::zero()));
		assert_eq!(parse_decimal(&alloc::format!("0.{zeros}")), Some(Price::zero()));
		assert_eq!(parse_decimal(&alloc::format!("{zeros}4.2")), Some(p(4, 200)));
		assert_eq!(parse_decimal(&alloc::format!("4.2{zeros}")), Some(p(4, 200)));
		assert_eq!(parse_decimal(&alloc::format!("0.{zeros}1")), Some(Price::zero()));
		assert_eq!(parse_decimal(&alloc::format!("1{zeros}")), None);
	}

	#[test]
	fn parse_decimal_round_trips_the_canonical_form() {
		for inner in pseudo_random_inners(5_000).chain([0, 1, ACC - 1, ACC, ACC + 1, u128::MAX]) {
			let s = alloc::format!("{}.{:018}", inner / ACC, inner % ACC);
			assert_eq!(parse_decimal(&s), Some(Price::from_inner(inner)), "{s}");
		}
	}

	#[test]
	fn parse_decimal_handles_every_exponent_position() {
		// The same value written with the decimal point at every possible position.
		for inner in pseudo_random_inners(500).chain([1, ACC, u128::MAX]) {
			let digits = alloc::format!("{inner:039}"); // 39 digits, zero padded
			for point in 0..=digits.len() {
				let (int_part, frac_part) = digits.split_at(point);
				// `digits` with the point at `point` is `inner * 10^(point - 39 + 18)`.
				let exponent = 39 - 18 - point as i64;
				let s = alloc::format!("{int_part}.{frac_part}e{exponent}");
				assert_eq!(parse_decimal(&s), Some(Price::from_inner(inner)), "{s}");
			}
		}
	}
}
