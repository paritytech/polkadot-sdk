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

//! Definitions of the markets of well-known exchanges.
//!
//! Each function builds one market as stored by
//! [`Pallet::set_market`](pallet_price_oracle::Pallet::set_market), with an order book query and
//! a recent trades query. The definitions are generic over the asset pair. The pair is the one
//! the runtime assigns, and the symbol names any pair the exchange lists, in the exchange's own
//! convention. The markets are priced by the [`pricing`](pallet_price_oracle::pricing) module, with
//! the health limits the runtime chooses.
//!
//! Each definition is tested against a sample response of the exchange. A definition is `None`
//! only if one of its values does not fit the bounds of the request types.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::{format, vec::Vec};
use pallet_price_oracle::{
	market::StoredQuery,
	request::{MaxParamName, MaxParamValue, StoredRequest},
	response::{LevelLayout, Path, PathStep, ResponseSchema, TimeFormat},
	StoredMarket,
};
use sp_price_oracle::{market::QueryTag, PairId, Price};
use sp_runtime::{
	traits::{Get, One},
	BoundedVec,
};

/// The tag of the order book query of every market defined in this crate.
const BOOK: QueryTag = QueryTag(0);
/// The tag of the trades query of every market defined in this crate.
const TRADES: QueryTag = QueryTag(1);

/// The time after which a request is abandoned. A venue that does not answer in time is left
/// out of the tick.
const TIMEOUT_MS: u32 = 1_200;
/// The maximum size of an order book response. A book of [`DEPTH`] levels is about 6 KiB.
const MAX_BOOK_BYTES: u32 = 64 * 1024;
/// The maximum size of a whole order book, from a venue without a depth parameter. Nothing
/// bounds its size, so the limit only guards against a broken response.
const MAX_FULL_BOOK_BYTES: u32 = 256 * 1024;
/// The maximum size of a trades response. A single trade with its envelope is about 300 bytes.
const MAX_TRADES_BYTES: u32 = 16 * 1024;
/// The maximum size of the trades of a time window, from a venue without a trade count parameter.
/// Nothing bounds their number.
const MAX_TRADE_WINDOW_BYTES: u32 = 256 * 1024;
/// The number of levels requested where the exchange allows choosing.
const DEPTH: &str = "100";
/// The number of trades requested where the exchange allows choosing. Only the latest trade is
/// needed, and exchanges return the most recent ones.
const TRADES_LIMIT: &str = "1";
/// The layout of a level given as a `[price, amount, ..]` array, used by most exchanges.
const ARRAY: LevelLayout = LevelLayout::Array { price: 0, amount: 1 };

/// The Binance spot market of `symbol`.
pub fn binance_spot(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	// The host for public market data only. `api.binance.com` refuses a node in the US.
	binance(pair, "data-api.binance.vision", "/api/v3", symbol, impact_size, max_trade_age_ms)
}

/// The Binance USDⓈ-M perpetual of `symbol`. Sizes are in the base asset.
pub fn binance_perp(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	binance(pair, "fapi.binance.com", "/fapi/v1", symbol, impact_size, max_trade_age_ms)
}

/// The book is `{"bids": [[price, qty], ..], "asks": [..]}` and the trades are
/// `[{"time": ms, ..}, ..]`.
fn binance(
	pair: PairId,
	host: &str,
	prefix: &str,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			request(
				host,
				&format!("{prefix}/depth"),
				&[("symbol", symbol), ("limit", DEPTH)],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("bids")?],
			&[PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				host,
				&format!("{prefix}/trades"),
				&[("symbol", symbol), ("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[],
			&[PathStep::key("time")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The OKX spot market of `inst_id`.
pub fn okx_spot(
	pair: PairId,
	inst_id: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	okx(pair, inst_id, Price::one(), impact_size, max_trade_age_ms)
}

/// The OKX perpetual swap of `inst_id`. Sizes are in contracts of `contract_size` base units,
/// the instrument's `ctVal`.
pub fn okx_perp(
	pair: PairId,
	inst_id: &str,
	contract_size: Price,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	okx(pair, inst_id, contract_size, impact_size, max_trade_age_ms)
}

/// The book is `{"data": [{"bids": [[price, size, ..], ..], "asks": [..]}]}` and the trades
/// are `{"data": [{"ts": "ms", ..}, ..]}`.
fn okx(
	pair: PairId,
	inst_id: &str,
	contract_size: Price,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "www.okx.com";
	market(
		pair,
		contract_size,
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/api/v5/market/books",
				&[("instId", inst_id), ("sz", DEPTH)],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("data")?, PathStep::Index(0), PathStep::key("bids")?],
			&[PathStep::key("data")?, PathStep::Index(0), PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				"/api/v5/market/trades",
				&[("instId", inst_id), ("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("data")?],
			&[PathStep::key("ts")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The Bybit spot market of `symbol`.
pub fn bybit_spot(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	bybit(pair, "spot", symbol, impact_size, max_trade_age_ms)
}

/// The Bybit USDT perpetual of `symbol`. Sizes are in the base asset.
pub fn bybit_perp(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	bybit(pair, "linear", symbol, impact_size, max_trade_age_ms)
}

/// The book is `{"result": {"b": [[price, size], ..], "a": [..]}}` and the trades are
/// `{"result": {"list": [{"time": "ms", ..}, ..]}}`.
fn bybit(
	pair: PairId,
	category: &str,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.bybit.com";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/v5/market/orderbook",
				&[("category", category), ("symbol", symbol), ("limit", DEPTH)],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("result")?, PathStep::key("b")?],
			&[PathStep::key("result")?, PathStep::key("a")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				"/v5/market/recent-trade",
				&[("category", category), ("symbol", symbol), ("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("result")?, PathStep::key("list")?],
			&[PathStep::key("time")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The MEXC spot market of `symbol`.
///
/// The book is `{"bids": [[price, qty], ..], "asks": [..]}` and the trades are
/// `[{"time": ms, ..}, ..]`.
pub fn mexc_spot(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.mexc.com";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/api/v3/depth",
				&[("symbol", symbol), ("limit", DEPTH)],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("bids")?],
			&[PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				"/api/v3/trades",
				&[("symbol", symbol), ("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[],
			&[PathStep::key("time")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The MEXC USDT perpetual of `symbol`. Sizes are in contracts of `contract_size` base units,
/// the instrument's `contractSize`.
///
/// The book is `{"data": {"bids": [[price, vol, ..], ..], "asks": [..]}}` and the trades are
/// `{"data": [{"t": ms, ..}, ..]}`.
pub fn mexc_perp(
	pair: PairId,
	symbol: &str,
	contract_size: Price,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "contract.mexc.com";
	market(
		pair,
		contract_size,
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				&format!("/api/v1/contract/depth/{symbol}"),
				&[("limit", DEPTH)],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("data")?, PathStep::key("bids")?],
			&[PathStep::key("data")?, PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				&format!("/api/v1/contract/deals/{symbol}"),
				&[("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("data")?],
			&[PathStep::key("t")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The KuCoin spot market of `symbol`.
///
/// The book is `{"data": {"bids": [[price, size], ..], "asks": [..]}}` and the ticker is
/// `{"data": {"time": ms, ..}}`.
pub fn kucoin_spot(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.kucoin.com";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/api/v1/market/orderbook/level2_100",
				&[("symbol", symbol)],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("data")?, PathStep::key("bids")?],
			&[PathStep::key("data")?, PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				"/api/v1/market/orderbook/level1",
				&[("symbol", symbol)],
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("data")?],
			&[PathStep::key("time")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The KuCoin USDT perpetual of `symbol`. Sizes are in lots of `contract_size` base units, the
/// contract's `multiplier`.
///
/// The book is `{"data": {"bids": [[price, size], ..], "asks": [..]}}` and the ticker, the
/// last trade, is `{"data": {"ts": ns, ..}}`.
pub fn kucoin_perp(
	pair: PairId,
	symbol: &str,
	contract_size: Price,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api-futures.kucoin.com";
	market(
		pair,
		contract_size,
		impact_size,
		max_trade_age_ms,
		book(
			request(HOST, "/api/v1/level2/depth100", &[("symbol", symbol)], MAX_BOOK_BYTES)?,
			&[PathStep::key("data")?, PathStep::key("bids")?],
			&[PathStep::key("data")?, PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(HOST, "/api/v1/ticker", &[("symbol", symbol)], MAX_TRADES_BYTES)?,
			&[PathStep::key("data")?],
			&[PathStep::key("ts")?],
			TimeFormat::Nanos,
		)?,
	)
}

/// The Gate.io spot market of `currency_pair`.
///
/// The book is `{"bids": [[price, amount], ..], "asks": [..]}` and the trades are
/// `[{"create_time_ms": "ms", ..}, ..]`.
pub fn gate_spot(
	pair: PairId,
	currency_pair: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.gateio.ws";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/api/v4/spot/order_book",
				&[("currency_pair", currency_pair), ("limit", DEPTH), ("interval", "0")],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("bids")?],
			&[PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				"/api/v4/spot/trades",
				&[("currency_pair", currency_pair), ("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[],
			&[PathStep::key("create_time_ms")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The Gate.io USDT perpetual of `contract`. Sizes are in contracts of `contract_size` base
/// units, the contract's `quanto_multiplier`.
///
/// The book is `{"bids": [{"p": price, "s": size}, ..], "asks": [..]}` and the trades are
/// `[{"create_time": s, ..}, ..]`.
pub fn gate_perp(
	pair: PairId,
	contract: &str,
	contract_size: Price,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.gateio.ws";
	market(
		pair,
		contract_size,
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/api/v4/futures/usdt/order_book",
				&[("contract", contract), ("limit", DEPTH), ("interval", "0")],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("bids")?],
			&[PathStep::key("asks")?],
			LevelLayout::Object { price: bounded("p")?, amount: bounded("s")? },
		)?,
		trades(
			request(
				HOST,
				"/api/v4/futures/usdt/trades",
				&[("contract", contract), ("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[],
			&[PathStep::key("create_time")?],
			TimeFormat::Seconds,
		)?,
	)
}

/// The Bitget USDT perpetual of `symbol`. Sizes are in the base asset.
///
/// The book is `{"data": {"bids": [[price, size], ..], "asks": [..]}}` and the trades are
/// `{"data": [{"ts": "ms", ..}, ..]}`.
pub fn bitget_perp(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.bitget.com";
	let product = ("productType", "USDT-FUTURES");
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/api/v2/mix/market/merge-depth",
				&[product, ("symbol", symbol), ("limit", DEPTH), ("precision", "scale0")],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("data")?, PathStep::key("bids")?],
			&[PathStep::key("data")?, PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				"/api/v2/mix/market/fills",
				&[product, ("symbol", symbol), ("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("data")?],
			&[PathStep::key("ts")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The Coinbase spot market of `product_id`.
///
/// The book is `{"pricebook": {"bids": [{"price": .., "size": ..}, ..], "asks": [..]}}` and
/// the trades are `{"trades": [{"time": iso8601, ..}, ..]}`.
pub fn coinbase_spot(
	pair: PairId,
	product_id: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.coinbase.com";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			skip_cache(request(
				HOST,
				"/api/v3/brokerage/market/product_book",
				&[("product_id", product_id), ("limit", DEPTH)],
				// Levels are objects with whitespace, about twice the size of arrays.
				MAX_BOOK_BYTES,
			)?),
			&[PathStep::key("pricebook")?, PathStep::key("bids")?],
			&[PathStep::key("pricebook")?, PathStep::key("asks")?],
			LevelLayout::Object { price: bounded("price")?, amount: bounded("size")? },
		)?,
		trades(
			request(
				HOST,
				&format!("/api/v3/brokerage/market/products/{product_id}/ticker"),
				&[("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("trades")?],
			&[PathStep::key("time")?],
			TimeFormat::Iso8601,
		)?,
	)
}

/// The Kraken Futures perpetual of `symbol`. Sizes are in the base asset.
///
/// The book is `{"orderBook": {"bids": [[price, size], ..], "asks": [..]}}` and the ticker,
/// with the last trade, is `{"ticker": {"lastTime": iso8601, ..}}`.
pub fn kraken_perp(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "futures.kraken.com";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/derivatives/api/v3/orderbook",
				&[("symbol", symbol)],
				MAX_FULL_BOOK_BYTES,
			)?,
			&[PathStep::key("orderBook")?, PathStep::key("bids")?],
			&[PathStep::key("orderBook")?, PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				&format!("/derivatives/api/v3/tickers/{symbol}"),
				&[],
				// The ticker carries the day's statistics as well.
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("ticker")?],
			&[PathStep::key("lastTime")?],
			TimeFormat::Iso8601,
		)?,
	)
}

/// The Kraken spot market queried as `pair_name`. The response is keyed by `key`, Kraken's own
/// name of the pair, which can differ from the queried one: USDT/USD is queried as `USDTUSD`
/// and keyed `USDTZUSD`.
///
/// The book is `{"result": {key: {"bids": [[price, volume, time], ..], "asks": [..]}}}` and the
/// trades are `{"result": {key: [[price, volume, time_s, ..], ..]}}`.
pub fn kraken_spot(
	pair: PairId,
	pair_name: &str,
	key: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.kraken.com";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			skip_cache(request(
				HOST,
				"/0/public/Depth",
				&[("pair", pair_name), ("count", DEPTH)],
				MAX_BOOK_BYTES,
			)?),
			&[PathStep::key("result")?, PathStep::key(key)?, PathStep::key("bids")?],
			&[PathStep::key("result")?, PathStep::key(key)?, PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				"/0/public/Trades",
				&[("pair", pair_name), ("count", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("result")?, PathStep::key(key)?],
			&[PathStep::Index(2)],
			TimeFormat::Seconds,
		)?,
	)
}

/// The Bitget spot market of `symbol`.
///
/// The book is `{"data": {"bids": [[price, size], ..], "asks": [..]}}` and the trades are
/// `{"data": [{"ts": "ms", ..}, ..]}`.
pub fn bitget_spot(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.bitget.com";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			request(
				HOST,
				"/api/v2/spot/market/orderbook",
				&[("symbol", symbol), ("type", "step0"), ("limit", DEPTH)],
				MAX_BOOK_BYTES,
			)?,
			&[PathStep::key("data")?, PathStep::key("bids")?],
			&[PathStep::key("data")?, PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				"/api/v2/spot/market/fills",
				&[("symbol", symbol), ("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[PathStep::key("data")?],
			&[PathStep::key("ts")?],
			TimeFormat::Millis,
		)?,
	)
}

/// The Bitfinex spot market. The book is on the v1 API under `symbol`, such as `ustusd`, and
/// the trades are on the v2 API under `trading_pair`, such as `tUSTUSD`: v1 limits its trades
/// to fewer requests than one per tick.
///
/// The book is `{"bids": [{"price": .., "amount": ..}, ..], "asks": [..]}` and the trades are
/// `[[id, ms, amount, price], ..]`.
pub fn bitfinex_spot(
	pair: PairId,
	symbol: &str,
	trading_pair: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "api.bitfinex.com";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			skip_cache(request(
				HOST,
				&format!("/v1/book/{symbol}"),
				// Levels are grouped by price.
				&[("limit_bids", DEPTH), ("limit_asks", DEPTH), ("group", "1")],
				MAX_BOOK_BYTES,
			)?),
			&[PathStep::key("bids")?],
			&[PathStep::key("asks")?],
			LevelLayout::Object { price: bounded("price")?, amount: bounded("amount")? },
		)?,
		trades(
			request(
				HOST,
				&format!("/v2/trades/{trading_pair}/hist"),
				&[("limit", TRADES_LIMIT)],
				MAX_TRADES_BYTES,
			)?,
			&[],
			&[PathStep::Index(1)],
			TimeFormat::Millis,
		)?,
	)
}

/// The Bitstamp spot market of `symbol`. The book comes whole, as there is no depth parameter,
/// and the trades come by time window. A minute is often empty, so the last hour is fetched.
///
/// The book is `{"bids": [[price, amount], ..], "asks": [..]}` and the trades are
/// `[{"date": "s", ..}, ..]`.
pub fn bitstamp_spot(
	pair: PairId,
	symbol: &str,
	impact_size: Price,
	max_trade_age_ms: u32,
) -> Option<StoredMarket> {
	const HOST: &str = "www.bitstamp.net";
	market(
		pair,
		Price::one(),
		impact_size,
		max_trade_age_ms,
		book(
			skip_cache(request(
				HOST,
				&format!("/api/v2/order_book/{symbol}/"),
				// Levels are grouped by price.
				&[("group", "1")],
				MAX_FULL_BOOK_BYTES,
			)?),
			&[PathStep::key("bids")?],
			&[PathStep::key("asks")?],
			ARRAY,
		)?,
		trades(
			request(
				HOST,
				&format!("/api/v2/transactions/{symbol}/"),
				&[("time", "hour")],
				MAX_TRADE_WINDOW_BYTES,
			)?,
			&[],
			&[PathStep::key("date")?],
			TimeFormat::Seconds,
		)?,
	)
}

/// Convert `s` to a bounded byte vector.
fn bounded<S: Get<u32>>(s: &str) -> Option<BoundedVec<u8, S>> {
	s.as_bytes().to_vec().try_into().ok()
}

/// Build a bounded JSON path from `steps`.
fn path(steps: &[PathStep]) -> Option<Path> {
	steps.to_vec().try_into().ok()
}

/// Build the stored `GET` request for `host` and `path` with the given query parameters.
fn request(
	host: &str,
	path: &str,
	query: &[(&str, &str)],
	max_response_bytes: u32,
) -> Option<StoredRequest> {
	let query: Vec<(BoundedVec<u8, MaxParamName>, BoundedVec<u8, MaxParamValue>)> = query
		.iter()
		.map(|(n, v)| Some((bounded(n)?, bounded(v)?)))
		.collect::<Option<_>>()?;
	Some(StoredRequest {
		host: bounded(host)?,
		path: bounded(path)?,
		query: query.try_into().ok()?,
		timeout_ms: TIMEOUT_MS,
		max_response_bytes,
		skip_cache: false,
	})
}

/// Have `request` skip the cache of the exchange, which answers the order book from it otherwise.
fn skip_cache(request: StoredRequest) -> StoredRequest {
	StoredRequest { skip_cache: true, ..request }
}

/// Build the order book request of a market, with the schema to read its response.
fn book(
	request: StoredRequest,
	bids: &[PathStep],
	asks: &[PathStep],
	layout: LevelLayout,
) -> Option<(StoredRequest, ResponseSchema)> {
	Some((request, ResponseSchema::OrderBook { bids: path(bids)?, asks: path(asks)?, layout }))
}

/// Build the trades request of a market, with the schema to read its response.
fn trades(
	request: StoredRequest,
	rows: &[PathStep],
	time: &[PathStep],
	format: TimeFormat,
) -> Option<(StoredRequest, ResponseSchema)> {
	Some((request, ResponseSchema::Trades { trades: path(rows)?, time: path(time)?, format }))
}

/// Assemble an active market from its order book and trades requests.
fn market(
	pair: PairId,
	contract_size: Price,
	impact_size: Price,
	max_trade_age_ms: u32,
	(book, book_schema): (StoredRequest, ResponseSchema),
	(trades, trades_schema): (StoredRequest, ResponseSchema),
) -> Option<StoredMarket> {
	let queries = alloc::vec![
		StoredQuery { tag: BOOK, request: book, response: book_schema },
		StoredQuery { tag: TRADES, request: trades, response: trades_schema },
	]
	.try_into()
	.ok()?;
	Some(StoredMarket { pair, queries, contract_size, impact_size, max_trade_age_ms, active: true })
}

#[cfg(test)]
mod tests {
	use super::*;
	use pallet_price_oracle::{
		error::{HealthError, MarketError},
		pricing::{market_interval, Interval},
		response::parse_decimal,
	};

	/// 2026-09-17T10:00:00Z. The fixtures were recorded in the two hours before it, with the
	/// recorded asset trading near 1 USDT.
	const NOW_MS: u64 = 1_789_639_200_000;
	/// 2026-12-03T17:10:00Z. The fixtures of Kraken spot, Bitget spot, Bitfinex and Bitstamp were
	/// recorded in the ten minutes before it, with USDT trading near 1 USD.
	const NOW_USDT_MS: u64 = 1_796_317_800_000;
	/// Long enough to cover the recording session.
	const MAX_TRADE_AGE_MS: u32 = 2 * 60 * 60 * 1_000;
	const PAIR: PairId = PairId(0);

	macro_rules! fixture {
		($name:literal) => {
			include_bytes!(concat!("../fixtures/", $name, ".json")).as_slice()
		};
	}

	fn p(s: &str) -> Price {
		parse_decimal(s).unwrap()
	}

	fn impact_size() -> Price {
		p("5000")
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

	/// The recorded responses of a market, tagged for [`StoredMarket::parse`].
	fn responses(book: &[u8], trades: &[u8]) -> Vec<(QueryTag, Vec<u8>)> {
		vec![(BOOK, book.to_vec()), (TRADES, trades.to_vec())]
	}

	/// Price `market` from its recorded responses. Both sides must fill, near 1 USDT, and the
	/// market must turn stale once the recorded trade is older than allowed.
	fn assert_prices(market: &StoredMarket, book: &[u8], trades: &[u8]) {
		assert_prices_at(market, book, trades, NOW_MS)
	}

	/// [`assert_prices`] for responses recorded shortly before `now_ms`.
	fn assert_prices_at(market: &StoredMarket, book: &[u8], trades: &[u8], now_ms: u64) {
		let interval = parse_market(market, &responses(book, trades), now_ms).unwrap();
		let (Some(lower), Some(upper)) = (interval.lower, interval.upper) else {
			panic!("a side does not fill: {interval:?}");
		};
		assert!(lower <= upper, "crossed interval {interval:?}");
		assert!(lower > p("0.95") && upper < p("1.05"), "unexpected interval {interval:?}");

		let later = now_ms + MAX_TRADE_AGE_MS as u64 + 1;
		let stale = parse_market(market, &responses(book, trades), later);
		assert_eq!(stale, Err(MarketError::Unhealthy(HealthError::StaleTrades)));
	}

	#[test]
	fn binance_spot_fixture() {
		let market = binance_spot(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("binance_spot_book"), fixture!("binance_spot_trades"));
	}

	#[test]
	fn binance_perp_fixture() {
		let market = binance_perp(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("binance_perp_book"), fixture!("binance_perp_trades"));
	}

	#[test]
	fn okx_spot_fixture() {
		let market = okx_spot(PAIR, "DOT-USDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("okx_spot_book"), fixture!("okx_spot_trades"));
	}

	#[test]
	fn okx_perp_fixture() {
		let market =
			okx_perp(PAIR, "DOT-USDT-SWAP", p("1"), impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("okx_perp_book"), fixture!("okx_perp_trades"));
	}

	#[test]
	fn bybit_spot_fixture() {
		let market = bybit_spot(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("bybit_spot_book"), fixture!("bybit_spot_trades"));
	}

	#[test]
	fn bybit_perp_fixture() {
		let market = bybit_perp(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("bybit_perp_book"), fixture!("bybit_perp_trades"));
	}

	#[test]
	fn mexc_spot_fixture() {
		let market = mexc_spot(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("mexc_spot_book"), fixture!("mexc_spot_trades"));
	}

	#[test]
	fn mexc_perp_fixture() {
		let market =
			mexc_perp(PAIR, "DOT_USDT", p("0.1"), impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("mexc_perp_book"), fixture!("mexc_perp_trades"));
	}

	#[test]
	fn kucoin_spot_fixture() {
		let market = kucoin_spot(PAIR, "DOT-USDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("kucoin_spot_book"), fixture!("kucoin_spot_trades"));
	}

	#[test]
	fn kucoin_perp_fixture() {
		let market =
			kucoin_perp(PAIR, "DOTUSDTM", p("1"), impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("kucoin_perp_book"), fixture!("kucoin_perp_trades"));
	}

	#[test]
	fn gate_spot_fixture() {
		let market = gate_spot(PAIR, "DOT_USDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("gate_spot_book"), fixture!("gate_spot_trades"));
	}

	#[test]
	fn gate_perp_fixture() {
		let market = gate_perp(PAIR, "DOT_USDT", p("1"), impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("gate_perp_book"), fixture!("gate_perp_trades"));
	}

	#[test]
	fn bitget_perp_fixture() {
		let market = bitget_perp(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("bitget_perp_book"), fixture!("bitget_perp_trades"));
	}

	#[test]
	fn coinbase_spot_fixture() {
		let market = coinbase_spot(PAIR, "DOT-USD", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("coinbase_spot_book"), fixture!("coinbase_spot_trades"));
	}

	#[test]
	fn kraken_perp_fixture() {
		let market = kraken_perp(PAIR, "PF_DOTUSD", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		assert_prices(&market, fixture!("kraken_perp_book"), fixture!("kraken_perp_trades"));
	}

	#[test]
	fn kraken_spot_fixture() {
		let market =
			kraken_spot(PAIR, "USDTUSD", "USDTZUSD", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		let (book, trades) = (fixture!("kraken_spot_book"), fixture!("kraken_spot_trades"));
		assert_prices_at(&market, book, trades, NOW_USDT_MS);
	}

	#[test]
	fn bitget_spot_fixture() {
		let market = bitget_spot(PAIR, "USDTUSD", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		let (book, trades) = (fixture!("bitget_spot_book"), fixture!("bitget_spot_trades"));
		assert_prices_at(&market, book, trades, NOW_USDT_MS);
	}

	#[test]
	fn bitfinex_spot_fixture() {
		let market =
			bitfinex_spot(PAIR, "ustusd", "tUSTUSD", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		let (book, trades) = (fixture!("bitfinex_spot_book"), fixture!("bitfinex_spot_trades"));
		assert_prices_at(&market, book, trades, NOW_USDT_MS);
	}

	#[test]
	fn bitstamp_spot_fixture() {
		let market = bitstamp_spot(PAIR, "usdtusd", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		let (book, trades) = (fixture!("bitstamp_spot_book"), fixture!("bitstamp_spot_trades"));
		assert_prices_at(&market, book, trades, NOW_USDT_MS);
	}

	#[test]
	fn oversized_response_is_rejected() {
		let mut market = binance_spot(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		market.queries[0].request.max_response_bytes = 16;
		let responses = responses(fixture!("binance_spot_book"), fixture!("binance_spot_trades"));
		let rejected = parse_market(&market, &responses, NOW_MS);
		assert_eq!(rejected, Err(MarketError::TooLarge));
	}

	#[test]
	fn contract_size_scales_the_book() {
		// At a thousandth of a unit per contract the recorded book holds a few hundred USDT, too
		// thin for 5000 USDT of impact size.
		let mut market = binance_spot(PAIR, "DOTUSDT", impact_size(), MAX_TRADE_AGE_MS).unwrap();
		market.contract_size = p("0.001");
		let responses = responses(fixture!("binance_spot_book"), fixture!("binance_spot_trades"));
		let thin = parse_market(&market, &responses, NOW_MS);
		assert_eq!(thin, Ok(Interval { lower: None, upper: None }));
	}
}
