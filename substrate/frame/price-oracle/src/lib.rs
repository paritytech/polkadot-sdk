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

//! # Price Oracle Pallet
//! 
//! The on-chain half of the Price Oracle: it discovers prices for registered asset pairs together
//! with a counterpart service running within a validator or collator client.
//!
//! ## Pallet API
//!
//! See the [`pallet`] module for more information about the interfaces this pallet exposes,
//! including its configuration trait, dispatchables, storage items, events and errors.
//!
//! ## Overview
//!
//! The Price Oracle is composed of two parts. The first one lives on chain as a pallet: runtime
//! code and persisted data. The second one is a service running within a validator or a collator
//! node.
//!
//! Read the docs of `sc-price-oracle` to learn more about the node side.
//!
//! The pallet provides prices for the registered asset pairs (e.g. DOT/USD). The runtime provides
//! the pricing method like a volume weighted average, or the execution band. An owner (e.g. the
//! Polkadot DAO) registers asset pairs, markets (e.g. the Binance DOT/USDT perp) and various
//! configurations for a pricing machinery.
//!
//! The node service fetches the markets with their configurations through a runtime API, queries
//! the endpoints given for the markets, and forwards the responses to the runtime API functions
//! that parse them and price the pairs. Every oracle node does this periodically, as configured by
//! the pallet. It sends its own results (price reports) to the nodes that author the next blocks,
//! and receives and keeps the latest reports from its peers. When a node authors a block, it
//! includes all the price reports available to it in the block, with an inherent provided by the
//! pallet.
//!
//! The pallet verifies the reports and publishes the prices for the registered pairs.
//!
//! The current version of the pallet ships one pricing method, the execution band.
//!
//! ## Data flow
//!
//! ```text
//! governance ──venues, pairs, markets──▶ storage
//!                                            │ markets, settings
//!                                            ▼
//!                                       oracle nodes
//!                                            │ responses
//!                                            ▼
//!                          runtime APIs `parse`, `aggregate`
//!                                            │ quotes
//!                                            ▼
//!                                      signed report
//!                                            │ delivery, inherent
//!                                            ▼
//! block author ──▶ process_reports ──filter, vote, median──▶ Prices
//!                                                              │
//!                                                PriceProvider │
//!                                                              ▼
//!                                                          consumers
//! ```
//!
//! ## Terminology
//!
//! - **Pair**: links two trading assets, like DOT/USD, where DOT is the base asset and USD the
//!   quote asset, the asset used to price the base asset.
//! - **Venue**: an exchange, like Binance or Kraken.
//! - **Market**: a trading pair on a specific venue under a certain contract, e.g. the DOT/USDT
//!   perp on Binance. Defines the queries with their response schemas, and the pricing parameters.
//! - **Query**: an HTTPS request with its response schema, for example to an order book or last
//!   trades.
//! - **Pricing method**: a method to discover a price for a pair from the market data (e.g. a
//!   volume or time weighted average, or the execution band). Defined by `Config::PricingMethod`.
//! - **Cross rate**: a relation that obtains a price for a pair (e.g. DOT/USD) from two other
//!   related pairs (e.g. DOT/USDT and USDT/USD).
//! - **Oracle node**: a host running a client (validator or collator) with the Price Oracle
//!   service, participating in the price discovery for a pair.
//! - **Signer**: an oracle node that can sign and provide a price report. Generally a member of the
//!   current validator or collator set.
//! - **Tick**: one round of the oracle service: querying the markets, pricing the pairs and sharing
//!   its price report. The cadence is defined by the `tick_interval_ms` configuration.
//! - **Quote**: a pair price provided by a node.
//! - **Report**: or price report, the quotes obtained by a signing node, with an anchor and its
//!   signature.
//! - **Anchor**: a time mark (e.g. a timestamp or the best block number) of a price report.
//! - **Report age**: how long a report stays valid and contributes to an on-chain price. Generally
//!   longer than a single block.
//! - **Vote**: a quote of a signer that, together with the quotes of the other signers, forms a
//!   price.
//! - **Market quorum**: the minimum number of markets data a node needs to form a quote for a pair.
//! - **Signer quorum**: the minimum number of votes required to provide an on-chain price for a
//!   pair.
//!
//! ## Pallet API / Implementation Details
//!
//! ### Pricing a market
//!
//! The pricing method is a type implementing `PairPricing`. From the parameters stored with a
//! market, it defines the queries to fetch, and prices the market from their responses. It also
//! aggregates the market outputs into pair prices, and may keep a state from one tick to the next,
//! such as the last prices. The node holds that state between ticks without reading it. Before
//! pricing, the pallet only checks that each response belongs to one of the market's queries and is
//! not larger than the query allows.
//!
//! ```ignore
//! impl pallet_price_oracle::Config for Runtime {
//! 	type PricingMethod = pallet_price_oracle::order_book::OrderBookPricing;
//! 	// ...
//! }
//! ```
//!
//! A runtime can bring its own method, for example one that reads the last price from a ticker
//! response.
//!
//! ## Execution band pricing
//!
//! The pallet ships one pricing method, the execution band, as `order_book::OrderBookPricing`. The
//! algorithm is described step by step in the docs of the `order_book` module. In short:
//!
//! - Each market gives an interval: the average prices at which `impact_size` quote units are sold
//!   into the bids, the lower edge, and bought from the asks, the upper edge. A side that cannot
//!   fill has no edge. A market is left out if its book is empty, crossed or its trades are stale;
//!   a wide spread does not leave it out.
//! - A pair's band is the median of its markets' lower edges, `L`, and the median of their upper
//!   edges, `U`, if it has at least its market quorum of markets and more than half of them fill
//!   each side. The markets of a cross rate count with both edges multiplied by this tick's price
//!   of the rate.
//! - The price is the node's previous price if that is inside the band, otherwise the nearest edge
//!   of the band. Without a previous price, it is the middle of the band. A pair without a band is
//!   left out of the report and keeps its previous price. The previous prices are the pricing
//!   state, which the node passes from each tick to the next.
//!
//! ### Reading responses
//!
//! Each response is read with the `ResponseSchema` of its query, a path into the JSON document plus
//! the layout of an order book level or the timestamp field of a trade. Any malformed element
//! rejects the whole response. For example, this response and schema:
//!
//! ```text
//! {"bids": [["4.00", "1000"], ["3.99", "5000"]], "asks": [["4.02", "1000"], ["4.03", "5000"]]}
//!
//! ResponseSchema::OrderBook {
//!     bids: ["bids"],
//!     asks: ["asks"],
//!     layout: Array { price: 0, amount: 1 },
//! }
//! ```
//!
//! The `pallet-price-oracle-venues` crate has tested market definitions for well-known exchanges.
//!
//! ## Processing reports
//!
//! The block author includes the inherent `process_reports` with the reports it collected in every
//! block it builds, possibly with none. It is an operational inherent, not a mandatory one: a block
//! without it is valid, and processing happens at most once per block.
//! Nothing is processed while `Params` is unset or processing is paused. A report is ignored if it
//! is not live, if its signer is not in `Signers::signers()`, or if its signature does not verify.
//! Of several reports from one signer in a block, the one with the latest anchor is kept. At equal
//! anchors the later one in the block wins.
//!
//! A report or vote is live while its anchor `T` is within two bounds of the chain's time `C`,
//! the time of `ChainTime`:
//!
//! - `C - T <= max_report_age_ms`: it is not too old. `max_report_age_ms` is one of `Params`.
//! - `T - C <= FutureTolerance`: it is not signed too far ahead. `FutureTolerance` is a constant of
//!   the runtime.
//!
//! The chain's time is not the signer's clock. It can lag behind real time, so a fresh report can
//! be ahead of it, and `FutureTolerance` has to cover that lag.
//!
//! Each quote of an accepted report becomes the signer's vote for that pair, replacing a vote with
//! an older or equal anchor. Votes that are no longer live are dropped. A pair with at least the
//! signer `quorum` of `Params` gets the median as its price, stored with the number of votes and
//! `reported_at`, the time the price was reported at. When the price differs from the stored one,
//! `PriceUpdated` is emitted, unless publishing is paused. The inherent fails only if it carries
//! more reports than `MaxSigners` or comes twice in a block; the block stays valid either way.
//! Rejected reports are counted in `ReportsProcessed`.
//!
//! `reported_at` is the median of the votes' anchors, the older of the two middle ones for an even
//! number of votes, and not later than the chain's time. A pair below the quorum keeps its stored
//! price.
//!
//! ## Reading prices
//!
//! `PriceProvider::price` gives the stored price of a pair while `C - reported_at <=
//! max_report_age_ms`, the age limit of the votes. After that it gives `None`, whether or not
//! blocks still process reports, and also while publishing is paused. A consumer with a stricter
//! limit compares `reported_at` with `PriceProvider::now`, the chain's time `C`.
//! `PriceProvider::max_age` gives `max_report_age_ms`.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod order_book;
pub mod pricing;
pub mod registry;
pub mod signers;
#[cfg(test)]
mod tests;
pub mod weights;

use alloc::{collections::BTreeMap, vec::Vec};
use codec::DecodeAll;
use core::time::Duration;
use frame_support::{
	pallet_prelude::*,
	traits::{PricePoint, PriceProvider, UnixTime},
};
use frame_system::pallet_prelude::*;
use sp_inherents::{InherentData, InherentIdentifier, MakeFatalError};
use sp_price_oracle::{
	inherents::{PriceOracleInherentDataExt, INHERENT_IDENTIFIER},
	market::{Market, MarketId, QueryTag, VenueId},
	runtime_api::{MarketOutput, ParseError, PricingState},
	Anchor, PairAggregate, PairId, Price, ReportWindow, SignedPriceReport,
};
use sp_runtime::{traits::SaturatedConversion, RuntimeAppPublic};

const LOG_TARGET: &str = "runtime::price-oracle";

/// A signed report as accepted by the pallet.
pub type SignedPriceReportOf<T> =
	SignedPriceReport<<T as Config>::SignerId, <T as Config>::SignerSignature>;

pub use pallet::*;
pub use pricing::PairPricing;
pub use registry::{StoredMarket, Venue};
pub use signers::Signers;
pub use weights::WeightInfo;

/// A stored market, with the pricing parameters of [`Config::PricingMethod`].
pub type StoredMarketOf<T> = StoredMarket<<<T as Config>::PricingMethod as PairPricing>::Params>;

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
	pub quorum: u32,
	/// Time between two ticks of an oracle node, in milliseconds.
	pub tick_interval_ms: u32,
}

/// Settings of a registered pair.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub struct PairConfig {
	/// The fewest markets an oracle node needs to quote the pair. What counts as one is up to
	/// [`Config::PricingMethod`]. Used by the nodes, not by the on-chain vote.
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

#[frame_support::pallet]
pub mod pallet {
	use super::*;

	#[pallet::config]
	pub trait Config: frame_system::Config<RuntimeEvent: From<Event<Self>>> {
		/// The key type oracle nodes sign reports with.
		type SignerId: Member
			+ Parameter
			+ Ord
			+ RuntimeAppPublic<Signature = Self::SignerSignature>
			+ MaxEncodedLen;

		/// The signature type of [`Config::SignerId`].
		type SignerSignature: Member + Parameter;

		/// Supplies the set of keys whose reports are accepted.
		type Signers: Signers<Self::SignerId>;

		/// Upper bound on the size of the signer set.
		#[pallet::constant]
		type MaxSigners: Get<u32>;

		/// How markets are priced.
		type PricingMethod: PairPricing;

		/// Maximum number of cross rates of a pair.
		#[pallet::constant]
		type MaxCrossRates: Get<u32>;

		/// The time the anchors of reports and votes are measured against.
		///
		/// The closer to real time the better. If it runs ahead, votes expire early. If it lags,
		/// votes live longer and fresh reports may be rejected as ahead. It should keep advancing
		/// while this chain stalls. Otherwise old votes are valid when the chain resumes.
		///
		/// Example: a parachain takes the time of the Relay Chain, derived from the slot of the
		/// relay parent. The relay parent offset, the allowed ancestry and skipped relay slots can
		/// make this time lag. The lag can be offset, fully or partly, by the implementation or
		/// by [`Config::FutureTolerance`].
		type ChainTime: UnixTime;

		/// How far ahead of [`Config::ChainTime`] a report may be signed.
		///
		/// It covers how far the chain's time can lag behind the clocks of honest signers. It is
		/// also the longest a signer can extend the life of its vote, by dating the report ahead.
		#[pallet::constant]
		type FutureTolerance: Get<Duration>;

		/// Origin allowed to manage venues, markets, schemas and parameters.
		type AdminOrigin: EnsureOrigin<Self::RuntimeOrigin>;

		/// Weights of the pallet's calls and hooks.
		type WeightInfo: WeightInfo;
	}

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	/// Latest vote of every signer, per pair. Sorted by signer.
	#[pallet::storage]
	pub type Votes<T: Config> = StorageMap<
		_,
		Twox64Concat,
		PairId,
		BoundedVec<Vote<T::SignerId>, T::MaxSigners>,
		ValueQuery,
	>;

	/// Latest price per pair.
	#[pallet::storage]
	pub type Prices<T: Config> = StorageMap<_, Twox64Concat, PairId, PricePoint<u64>, OptionQuery>;

	/// Tunable parameters, set by [`Config::AdminOrigin`].
	///
	/// While unset, no reports are accepted and no prices are published.
	#[pallet::storage]
	pub type Params<T: Config> = StorageValue<_, Parameters, OptionQuery>;

	/// What is paused, set by [`Config::AdminOrigin`]. Nothing is paused while unset.
	#[pallet::storage]
	pub type Paused<T: Config> = StorageValue<_, Pause, OptionQuery>;

	/// Registered pairs and their settings.
	#[pallet::storage]
	pub type Pairs<T: Config> = CountedStorageMap<_, Twox64Concat, PairId, PairConfig, OptionQuery>;

	/// Other ways to price a pair, as `(source, rate)` such that `pair = source * rate`.
	///
	/// E.g. DOT/USD => [(DOT/USDT, USDT/USD), (DOT/USDC, USDC/USD)].
	///
	/// Read by the oracle nodes; not used by the on-chain vote.
	#[pallet::storage]
	pub type CrossRates<T: Config> = StorageMap<
		_,
		Twox64Concat,
		PairId,
		BoundedVec<(PairId, PairId), T::MaxCrossRates>,
		ValueQuery,
	>;

	/// Registered venues. Read by the oracle nodes; not used by the on-chain vote.
	#[pallet::storage]
	pub type Venues<T: Config> = StorageMap<_, Twox64Concat, VenueId, Venue, OptionQuery>;

	/// Registered markets. Read by the oracle nodes; not used by the on-chain vote.
	#[pallet::storage]
	pub type Markets<T: Config> =
		StorageMap<_, Twox64Concat, MarketId, StoredMarketOf<T>, OptionQuery>;

	/// Whether the inherent has been processed in the current block.
	#[pallet::storage]
	pub(super) type DidProcess<T: Config> = StorageValue<_, bool, ValueQuery>;

	#[pallet::event]
	#[pallet::generate_deposit(pub(super) fn deposit_event)]
	pub enum Event<T: Config> {
		/// The price of a pair changed.
		PriceUpdated { pair: PairId, price: Price, signers: u32 },
		/// The reports of a block were processed.
		ReportsProcessed { accepted: u32, rejected: u32 },
		/// The parameters were set.
		ParametersSet { params: Parameters },
		/// The pause was set, or lifted if `None`.
		PauseSet { pause: Option<Pause> },
		/// A venue was added or updated.
		VenueSet { id: VenueId },
		/// A venue was removed.
		VenueRemoved { id: VenueId },
		/// A market was added or updated.
		MarketSet { id: MarketId },
		/// A market was removed.
		MarketRemoved { id: MarketId },
		/// A pair was added or updated.
		PairSet { pair: PairId },
		/// The cross rates of a pair were set.
		CrossRatesSet { pair: PairId },
		/// A pair was removed.
		PairRemoved { pair: PairId },
	}

	#[pallet::error]
	pub enum Error<T> {
		/// A parameter is out of its valid range.
		InvalidParameters,
		/// The venue is not registered.
		UnknownVenue,
		/// The market is not registered.
		UnknownMarket,
		/// The pair is not registered.
		UnknownPair,
		/// The venue still has markets.
		VenueInUse,
		/// The pair still has markets, or is used in the cross rates of another pair.
		PairInUse,
		/// A pair used as a `rate` cannot have cross rates of its own.
		RateHasCrossRates,
		/// More reports than signers in one block.
		TooManyReports,
		/// Reports were already processed in this block.
		AlreadyProcessed,
	}

	#[pallet::hooks]
	impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {
		fn on_finalize(_n: BlockNumberFor<T>) {
			DidProcess::<T>::kill();
		}
	}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		/// Process the price reports collected by the block author.
		///
		/// A report is ignored if its anchor is outside of the accepted window, its signer is
		/// unknown, or its signature is invalid.
		///
		/// Expired votes are dropped. Each accepted report replaces the signer's votes that have
		/// the same or an earlier anchor. The price of every pair with enough votes is recomputed.
		#[pallet::call_index(0)]
		#[pallet::weight((
			T::WeightInfo::process_reports(reports.len() as u32),
			DispatchClass::Operational
		))]
		pub fn process_reports(
			origin: OriginFor<T>,
			reports: Vec<SignedPriceReportOf<T>>,
		) -> DispatchResult {
			ensure_none(origin)?;
			ensure!(!DidProcess::<T>::exists(), Error::<T>::AlreadyProcessed);
			DidProcess::<T>::put(true);
			// The block author's pool holds at most one report per signer.
			ensure!(reports.len() <= T::MaxSigners::get() as usize, Error::<T>::TooManyReports);

			let Some(params) = Params::<T>::get() else {
				log::debug!(
					target: LOG_TARGET,
					"Parameters unset, ignoring {} reports",
					reports.len(),
				);
				return Ok(());
			};
			if Paused::<T>::get().is_some_and(|p| p.stops_processing()) {
				log::debug!(
					target: LOG_TARGET,
					"Processing paused, ignoring {} reports",
					reports.len(),
				);
				return Ok(());
			}
			let now_ms = Self::now_ms();
			let future_tolerance_ms = T::FutureTolerance::get().as_millis().saturated_into();
			let window = ReportWindow::at(now_ms, params.max_report_age_ms, future_tolerance_ms);
			let total = reports.len() as u32;
			let accepted = Self::filter_reports(reports, window);

			Self::deposit_event(Event::ReportsProcessed {
				accepted: accepted.len() as u32,
				rejected: total - accepted.len() as u32,
			});

			Self::apply_votes(accepted, window, now_ms, &params);
			Ok(())
		}

		/// Set the parameters. Reports are processed once they are set.
		///
		/// `max_report_age_ms` and `quorum` must be at least one.
		#[pallet::call_index(1)]
		#[pallet::weight(T::WeightInfo::set_parameters())]
		pub fn set_parameters(origin: OriginFor<T>, params: Parameters) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			ensure!(
				params.max_report_age_ms >= 1 && params.quorum >= 1,
				Error::<T>::InvalidParameters
			);
			Params::<T>::put(&params);
			Self::deposit_event(Event::ParametersSet { params });
			Ok(())
		}

		/// Set what is paused. `None` lifts the pause.
		#[pallet::call_index(2)]
		#[pallet::weight(T::WeightInfo::set_pause())]
		pub fn set_pause(origin: OriginFor<T>, pause: Option<Pause>) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			Paused::<T>::set(pause);
			Self::deposit_event(Event::PauseSet { pause });
			Ok(())
		}

		/// Add or update a venue.
		#[pallet::call_index(3)]
		#[pallet::weight(T::WeightInfo::set_venue())]
		pub fn set_venue(origin: OriginFor<T>, id: VenueId, venue: Venue) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			Venues::<T>::insert(id, venue);
			Self::deposit_event(Event::VenueSet { id });
			Ok(())
		}

		/// Remove a venue. Fails while any market refers to it.
		#[pallet::call_index(4)]
		#[pallet::weight(T::WeightInfo::remove_venue())]
		pub fn remove_venue(origin: OriginFor<T>, id: VenueId) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			ensure!(Venues::<T>::contains_key(id), Error::<T>::UnknownVenue);
			ensure!(!Markets::<T>::iter_values().any(|m| m.venue == id), Error::<T>::VenueInUse);
			Venues::<T>::remove(id);
			Self::deposit_event(Event::VenueRemoved { id });
			Ok(())
		}

		/// Add or update a market. Its venue and pair must be registered.
		#[pallet::call_index(5)]
		#[pallet::weight(T::WeightInfo::set_market())]
		pub fn set_market(
			origin: OriginFor<T>,
			id: MarketId,
			market: StoredMarketOf<T>,
		) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			ensure!(Venues::<T>::contains_key(market.venue), Error::<T>::UnknownVenue);
			ensure!(Pairs::<T>::contains_key(market.pair), Error::<T>::UnknownPair);
			ensure!(T::PricingMethod::validate(&market.pricing), Error::<T>::InvalidParameters);
			Markets::<T>::insert(id, market);
			Self::deposit_event(Event::MarketSet { id });
			Ok(())
		}

		/// Add or update a pair.
		///
		/// `market_quorum` must be non-zero.
		#[pallet::call_index(7)]
		#[pallet::weight(T::WeightInfo::set_pair())]
		pub fn set_pair(origin: OriginFor<T>, pair: PairId, config: PairConfig) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			ensure!(config.market_quorum >= 1, Error::<T>::InvalidParameters);
			Pairs::<T>::insert(pair, config);
			Self::deposit_event(Event::PairSet { pair });
			Ok(())
		}

		/// Remove a market.
		#[pallet::call_index(6)]
		#[pallet::weight(T::WeightInfo::remove_market())]
		pub fn remove_market(origin: OriginFor<T>, id: MarketId) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			ensure!(Markets::<T>::contains_key(id), Error::<T>::UnknownMarket);
			Markets::<T>::remove(id);
			Self::deposit_event(Event::MarketRemoved { id });
			Ok(())
		}

		/// Set the cross rates of a pair. An empty list removes them.
		///
		/// All pairs involved must be registered. A pair used as a `rate` cannot have cross rates
		/// of its own, since such a `rate` is not used when pricing.
		#[pallet::call_index(8)]
		#[pallet::weight(T::WeightInfo::set_cross_rates())]
		pub fn set_cross_rates(
			origin: OriginFor<T>,
			pair: PairId,
			cross_rates: BoundedVec<(PairId, PairId), T::MaxCrossRates>,
		) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			ensure!(Pairs::<T>::contains_key(pair), Error::<T>::UnknownPair);
			for (source, rate) in cross_rates.iter() {
				ensure!(Pairs::<T>::contains_key(source), Error::<T>::UnknownPair);
				ensure!(Pairs::<T>::contains_key(rate), Error::<T>::UnknownPair);
				// A `rate` must not have cross rates.
				ensure!(*rate != pair, Error::<T>::RateHasCrossRates);
				ensure!(!CrossRates::<T>::contains_key(rate), Error::<T>::RateHasCrossRates);
			}
			if cross_rates.is_empty() {
				CrossRates::<T>::remove(pair);
			} else {
				// `pair` gets cross rates, so it must not be a `rate`.
				let is_rate =
					CrossRates::<T>::iter_values().flatten().any(|(_, rate)| rate == pair);
				ensure!(!is_rate, Error::<T>::RateHasCrossRates);
				CrossRates::<T>::insert(pair, cross_rates);
			}
			Self::deposit_event(Event::CrossRatesSet { pair });
			Ok(())
		}

		/// Remove a pair, along with its cross rates, votes and price.
		///
		/// The pair must have no markets and not be used in the cross rates of another pair.
		#[pallet::call_index(9)]
		#[pallet::weight(T::WeightInfo::remove_pair())]
		pub fn remove_pair(origin: OriginFor<T>, pair: PairId) -> DispatchResult {
			T::AdminOrigin::ensure_origin(origin)?;
			ensure!(Pairs::<T>::contains_key(pair), Error::<T>::UnknownPair);
			ensure!(!Markets::<T>::iter_values().any(|m| m.pair == pair), Error::<T>::PairInUse);
			let in_cross_rates = CrossRates::<T>::iter().any(|(other, cross_rates)| {
				other != pair &&
					cross_rates.iter().any(|(source, rate)| *source == pair || *rate == pair)
			});
			ensure!(!in_cross_rates, Error::<T>::PairInUse);
			Pairs::<T>::remove(pair);
			CrossRates::<T>::remove(pair);
			Votes::<T>::remove(pair);
			Prices::<T>::remove(pair);
			Self::deposit_event(Event::PairRemoved { pair });
			Ok(())
		}
	}

	#[pallet::inherent]
	impl<T: Config> ProvideInherent for Pallet<T> {
		type Call = Call<T>;
		type Error = MakeFatalError<()>;
		const INHERENT_IDENTIFIER: InherentIdentifier = INHERENT_IDENTIFIER;

		fn create_inherent(data: &InherentData) -> Option<Self::Call> {
			let reports =
				PriceOracleInherentDataExt::<T::SignerId, T::SignerSignature>::price_reports(data)
					.unwrap_or_else(|e| {
						log::error!(
							target: LOG_TARGET,
							"Malformed price oracle inherent data: {e:?}",
						);
						None
					})
					.unwrap_or_default();
			Some(Call::process_reports { reports })
		}

		fn check_inherent(_call: &Self::Call, _data: &InherentData) -> Result<(), Self::Error> {
			Ok(())
		}

		fn is_inherent(call: &Self::Call) -> bool {
			matches!(call, Call::process_reports { .. })
		}
	}
}

impl<T: Config> Pallet<T> {
	/// The active markets in wire form, as served to the oracle nodes.
	///
	/// The rules an oracle node follows: the signers, the future tolerance, the maximum report age
	/// and the tick interval.
	///
	/// Backs [`PriceOracleApi::settings`](sp_price_oracle::runtime_api::PriceOracleApi::settings).
	pub fn settings() -> sp_price_oracle::Settings<T::SignerId> {
		let params = Params::<T>::get();
		sp_price_oracle::Settings {
			signers: T::Signers::signers(),
			max_report_age_ms: params.as_ref().map_or(0, |p| p.max_report_age_ms),
			future_tolerance_ms: T::FutureTolerance::get().as_millis().saturated_into(),
			tick_interval_ms: params.as_ref().map_or(0, |p| p.tick_interval_ms),
		}
	}

	/// Backs [`PriceOracleApi::markets`](sp_price_oracle::runtime_api::PriceOracleApi::markets).
	pub fn active_markets() -> Vec<Market> {
		Markets::<T>::iter()
			.filter(|(_, m)| m.active)
			.map(|(id, m)| m.to_wire::<T::PricingMethod>(id))
			.collect()
	}

	/// Price one market from the responses to its queries, at the node's time `now_ms`.
	///
	/// See [`parse_market`].
	///
	/// Backs [`PriceOracleApi::parse`](sp_price_oracle::runtime_api::PriceOracleApi::parse).
	pub fn parse_market(
		id: MarketId,
		responses: Vec<(QueryTag, Vec<u8>)>,
		now_ms: u64,
	) -> Result<MarketOutput, ParseError> {
		let err = |s: &str| ParseError(s.as_bytes().to_vec());
		let market = Markets::<T>::get(id).ok_or_else(|| err("unknown_market"))?;
		crate::parse_market::<T::PricingMethod>(&market, responses, now_ms)
			.map(|output| MarketOutput(output.encode()))
	}

	/// Anchor of the latest vote on chain, per signer. Lets block authors skip reports that are
	/// already on chain.
	///
	/// Backs [`PriceOracleApi::latest_anchors`](sp_price_oracle::runtime_api::PriceOracleApi::latest_anchors).
	pub fn latest_anchors() -> Vec<(T::SignerId, Anchor)> {
		let mut latest: BTreeMap<T::SignerId, Anchor> = BTreeMap::new();
		for vote in Votes::<T>::iter_values().flatten() {
			latest
				.entry(vote.signer)
				.and_modify(|a| *a = (*a).max(vote.anchor))
				.or_insert(vote.anchor);
		}
		latest.into_iter().collect()
	}

	/// Aggregate market outputs into pair prices, one entry per registered pair, and the state
	/// for the next tick.
	///
	/// Outputs of unknown markets and outputs that do not decode are left out. A state that does
	/// not decode is taken as the default.
	///
	/// Backs [`PriceOracleApi::aggregate`](sp_price_oracle::runtime_api::PriceOracleApi::aggregate).
	pub fn aggregate_markets(
		outputs: Vec<(MarketId, MarketOutput)>,
		state: PricingState,
	) -> (Vec<PairAggregate>, PricingState) {
		type Output<T> = <<T as Config>::PricingMethod as PairPricing>::Output;
		type State<T> = <<T as Config>::PricingMethod as PairPricing>::State;

		let markets = outputs
			.into_iter()
			.filter_map(|(id, output)| {
				let pair = Markets::<T>::get(id)?.pair;
				Some((pair, Output::<T>::decode_all(&mut &output.0[..]).ok()?))
			})
			.collect();
		let state = State::<T>::decode_all(&mut &state.0[..]).unwrap_or_default();
		let pairs: Vec<PairId> = Pairs::<T>::iter_keys().collect();
		let cross_rates = |pair| CrossRates::<T>::get(pair).into_inner();
		let quorum = |pair| Pairs::<T>::get(pair).map_or(u32::MAX, |c| c.market_quorum);
		let (aggregates, state) =
			T::PricingMethod::aggregate(markets, &pairs, cross_rates, quorum, state);
		(aggregates, PricingState(state.encode()))
	}
}

/// Price `market` from the responses to its queries, at the node's time `now_ms`.
///
/// Rejects responses to unknown queries and responses larger than their query allows. The rest is
/// up to `P`.
pub fn parse_market<P: PairPricing>(
	market: &StoredMarket<P::Params>,
	responses: Vec<(QueryTag, Vec<u8>)>,
	now_ms: u64,
) -> Result<P::Output, ParseError> {
	// The text is the node's metric label and log text: see `PairPricing::Error`.
	let err = |s: &str| ParseError(s.as_bytes().to_vec());

	let queries = P::queries(&market.pricing);
	for (tag, body) in &responses {
		let Some(query) = queries.iter().find(|q| q.tag == *tag) else {
			return Err(err("unknown_query_tag"));
		};
		if body.len() > query.request.max_response_bytes as usize {
			return Err(err("too_large"));
		}
	}

	P::price(&market.pricing, &responses, now_ms)
		.map_err(|e| ParseError(alloc::format!("{e}").into_bytes()))
}

impl<T: Config> PriceProvider for Pallet<T> {
	type Pair = PairId;
	type Moment = u64;

	/// `None` while publishing is paused, and once the price was reported more than
	/// `max_report_age_ms` of [`Params`] ago.
	fn price(pair: PairId) -> Option<PricePoint<u64>> {
		if Paused::<T>::get().is_some_and(|p| p.stops_publishing()) {
			return None;
		}
		let max_age_ms = Params::<T>::get()?.max_report_age_ms;
		let point = Prices::<T>::get(pair)?;
		(Self::now_ms().saturating_sub(point.reported_at) <= max_age_ms).then_some(point)
	}

	/// The time of [`Config::ChainTime`], in milliseconds.
	fn now() -> u64 {
		Self::now_ms()
	}

	/// `max_report_age_ms` of [`Params`], or `None` while the parameters are unset.
	fn max_age() -> Option<u64> {
		Params::<T>::get().map(|p| p.max_report_age_ms)
	}
}

impl<T: Config> Pallet<T> {
	/// The time of [`Config::ChainTime`], in milliseconds.
	fn now_ms() -> u64 {
		T::ChainTime::now().as_millis().saturated_into()
	}

	/// The median of the votes anchors, the older of the two middle ones for an even number
	/// of votes. `None` if there are no votes.
	fn median_anchor(votes: &[Vote<T::SignerId>]) -> Option<Anchor> {
		let mut anchors: Vec<Anchor> = votes.iter().map(|v| v.anchor).collect();
		anchors.sort_unstable();
		anchors.get(anchors.len().checked_sub(1)? / 2).copied()
	}

	/// The reports of `reports` to apply: at most one per signer.
	///
	/// A report is dropped if:
	/// - its anchor is outside `window`,
	/// - its signer is unknown,
	/// - its quotes outnumber the registered pairs,
	/// - its signature is invalid.
	///
	/// If a signer has several reports, only the one with the latest anchor is kept. If the
	/// anchors are equal, the last of them in `reports` is kept.
	fn filter_reports(
		reports: Vec<SignedPriceReportOf<T>>,
		window: ReportWindow,
	) -> Vec<SignedPriceReportOf<T>> {
		let signers = T::Signers::signers();
		let max_quotes = Pairs::<T>::count() as usize;
		let mut latest: BTreeMap<T::SignerId, SignedPriceReportOf<T>> = BTreeMap::new();

		for report in reports {
			if !window.contains(report.report.anchor) {
				log::debug!(
					target: LOG_TARGET,
					"Report of {:?} with anchor {}, outside {window:?}",
					report.signer,
					report.report.anchor,
				);
				continue;
			}
			if !signers.contains(&report.signer) {
				log::debug!(target: LOG_TARGET, "Report from unknown signer {:?}", report.signer);
				continue;
			}
			if report.report.quotes.len() > max_quotes {
				log::debug!(
					target: LOG_TARGET,
					"Report of {:?} has {} quotes, more than the {max_quotes} registered pairs",
					report.signer,
					report.report.quotes.len(),
				);
				continue;
			}
			if latest
				.get(&report.signer)
				.is_some_and(|existing| existing.report.anchor > report.report.anchor)
			{
				continue;
			}
			if !report.verify_signature() {
				log::debug!(target: LOG_TARGET, "Invalid signature from {:?}", report.signer);
				continue;
			}
			latest.insert(report.signer.clone(), report);
		}

		latest.into_values().collect()
	}

	/// Drop expired votes, merge the votes of `reports` into storage, and recompute prices.
	fn apply_votes(
		reports: Vec<SignedPriceReportOf<T>>,
		window: ReportWindow,
		now_ms: u64,
		params: &Parameters,
	) {
		let mut votes: BTreeMap<PairId, BoundedVec<Vote<T::SignerId>, T::MaxSigners>> =
			Votes::<T>::iter().collect();
		let stored = votes.clone();

		// Prune first, so expired votes never take the room of new ones.
		for pair_votes in votes.values_mut() {
			pair_votes.retain(|v| window.contains(v.anchor));
		}

		for report in reports {
			let anchor = report.report.anchor;
			for quote in report.report.quotes {
				if !Pairs::<T>::contains_key(quote.pair) {
					continue;
				}
				let pair_votes = votes.entry(quote.pair).or_default();
				let vote = Vote { signer: report.signer.clone(), anchor, price: quote.price };
				match pair_votes.binary_search_by(|v| v.signer.cmp(&vote.signer)) {
					Ok(i) if pair_votes[i].anchor <= anchor => pair_votes[i] = vote,
					Ok(_) => {},
					Err(i) => {
						if pair_votes.try_insert(i, vote).is_err() {
							log::warn!(
								target: LOG_TARGET,
								"Vote storage of {:?} is full",
								quote.pair,
							);
						}
					},
				}
			}
		}

		let publishing_paused = Paused::<T>::get().is_some_and(|p| p.stops_publishing());

		for (pair, pair_votes) in votes.iter() {
			if pair_votes.is_empty() {
				continue;
			}
			if (pair_votes.len() as u32) < params.quorum {
				log::debug!(
					target: LOG_TARGET,
					"{pair:?} has {} of {} votes, not priced",
					pair_votes.len(),
					params.quorum,
				);
				continue;
			}
			let mut prices: Vec<Price> = pair_votes.iter().map(|v| v.price).collect();
			// A median is `None` only for a pair without votes, and such a pair was skipped above.
			let Some(price) = pricing::median(&mut prices) else {
				frame_support::defensive!("a pair with votes has a median price");
				continue;
			};
			let Some(anchor) = Self::median_anchor(pair_votes) else {
				frame_support::defensive!("a pair with votes has a median anchor");
				continue;
			};
			let signers = pair_votes.len() as u32;
			// An anchor may be ahead of the chain's time.
			let reported_at = anchor.min(now_ms);

			let changed = Prices::<T>::get(pair).map_or(true, |p| p.price != price);
			Prices::<T>::insert(pair, PricePoint { price, reported_at, signers });
			if changed && !publishing_paused {
				Self::deposit_event(Event::PriceUpdated { pair: *pair, price, signers });
			}
		}

		for (pair, pair_votes) in votes {
			if stored.get(&pair) == Some(&pair_votes) {
				continue;
			}
			if pair_votes.is_empty() {
				Votes::<T>::remove(pair);
			} else {
				Votes::<T>::insert(pair, pair_votes);
			}
		}
	}
}
