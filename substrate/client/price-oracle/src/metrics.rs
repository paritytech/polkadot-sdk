// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.
//! Prometheus metrics of the price oracle service.

use crate::{tick::TickOutcome, LOG_TARGET};
use prometheus_endpoint::{
	prometheus::HistogramTimer, register, CounterVec, Gauge, GaugeVec, Histogram, HistogramOpts,
	HistogramVec, Opts, PrometheusError, Registry, I64, U64,
};
use sp_price_oracle::{market::MarketId, PairId};
use std::time::Duration;

/// Metrics of the price oracle: of the service and of the inherent data provider, which get the
/// same handle. Recording is a no-op when metrics are disabled, as with [`Default`].
#[derive(Clone, Default)]
pub struct Metrics(Option<Inner>);

#[derive(Clone)]
struct Inner {
	ticks: CounterVec<U64>,
	tick_duration: Histogram,
	market_results: CounterVec<U64>,
	market_fetch_duration: HistogramVec,
	pair_market_margins: GaugeVec<I64>,
	received_reports: CounterVec<U64>,
	sent_reports: CounterVec<U64>,
	pool_reports: Gauge<U64>,
	provided_report_age: Histogram,
	connection_duration: HistogramVec,
}

impl Metrics {
	/// Register the metrics with `registry`, if given. Without a registry, or if registration
	/// fails, nothing is recorded.
	pub fn register(registry: Option<&Registry>) -> Self {
		Self(registry.and_then(|registry| {
			Inner::register(registry)
				.map_err(|e| log::warn!(target: LOG_TARGET, "Failed to register metrics: {e}"))
				.ok()
		}))
	}

	/// Count a tick ending with `outcome`.
	pub(crate) fn on_tick(&self, outcome: TickOutcome) {
		if let Some(metrics) = &self.0 {
			metrics.ticks.with_label_values(&[outcome.label()]).inc();
		}
	}

	/// Start timing a tick that fetches the markets. The duration is recorded when the timer is
	/// dropped.
	pub(crate) fn tick_timer(&self) -> Option<HistogramTimer> {
		self.0.as_ref().map(|metrics| metrics.tick_duration.start_timer())
	}

	/// Count `market` ending a tick with `result`: `priced`, how the fetch failed, or the reason
	/// the runtime did not price it, prefixed with `parse_`.
	pub(crate) fn on_market_result(&self, market: MarketId, result: &str) {
		if let Some(metrics) = &self.0 {
			metrics.market_results.with_label_values(&[&market.0.to_string(), result]).inc();
		}
	}

	/// Record `market` being fetched `elapsed` after the start of a tick.
	/// Only markets whose responses were delivered are recorded; failed fetches are counted in
	/// the market results.
	pub(crate) fn on_market_fetched(&self, market: MarketId, elapsed: Duration) {
		if let Some(metrics) = &self.0 {
			metrics
				.market_fetch_duration
				.with_label_values(&[&market.0.to_string()])
				.observe(elapsed.as_secs_f64());
		}
	}

	/// Drop the market margins of the previous tick, so pairs no longer aggregated disappear.
	pub(crate) fn reset_pair_market_margins(&self) {
		if let Some(metrics) = &self.0 {
			metrics.pair_market_margins.reset();
		}
	}

	/// Set the `markets` that went into `pair` in a tick beyond its `quorum`.
	pub(crate) fn on_pair_market_margin(&self, pair: PairId, markets: u32, quorum: u32) {
		if let Some(metrics) = &self.0 {
			metrics
				.pair_market_margins
				.with_label_values(&[&pair.0.to_string()])
				.set(i64::from(markets) - i64::from(quorum));
		}
	}

	/// Count a report received from a peer with validation `result`.
	pub(crate) fn on_received_report(&self, result: &str) {
		if let Some(metrics) = &self.0 {
			metrics.received_reports.with_label_values(&[result]).inc();
		}
	}

	/// Count a report sent to a peer with `result`.
	pub(crate) fn on_sent_report(&self, result: &str) {
		if let Some(metrics) = &self.0 {
			metrics.sent_reports.with_label_values(&[result]).inc();
		}
	}

	/// Set the number of reports in the pool.
	pub(crate) fn on_pool_reports(&self, count: usize) {
		if let Some(metrics) = &self.0 {
			metrics.pool_reports.set(count as u64);
		}
	}

	/// Record an attempt to open a connection to `host` that ended with `result` after `elapsed`.
	pub(crate) fn on_connection(&self, host: &str, result: &str, elapsed: Duration) {
		if let Some(metrics) = &self.0 {
			metrics
				.connection_duration
				.with_label_values(&[host, result])
				.observe(elapsed.as_secs_f64());
		}
	}

	/// Record a report of `age` being provided for a block this node builds.
	pub(crate) fn on_provided_report(&self, age: Duration) {
		if let Some(metrics) = &self.0 {
			metrics.provided_report_age.observe(age.as_secs_f64());
		}
	}
}

impl Inner {
	/// Bucket bounds for the tick duration, in seconds. Above the last one a tick overran.
	const TICK_DURATION_BUCKETS: [f64; 16] =
		[0.1, 0.15, 0.2, 0.25, 0.3, 0.35, 0.4, 0.5, 0.6, 0.65, 0.7, 0.8, 1.0, 1.2, 1.5, 2.0];
	/// Bucket bounds for the fetch of a market, in seconds.
	const MARKET_FETCH_DURATION_BUCKETS: [f64; 12] =
		[0.025, 0.05, 0.1, 0.15, 0.2, 0.3, 0.4, 0.6, 0.8, 1.0, 1.2, 1.8];
	/// Bucket bounds for the time to open a connection, in seconds.
	const CONNECTION_DURATION_BUCKETS: [f64; 7] = [0.05, 0.1, 0.2, 0.4, 0.8, 1.0, 1.2];
	/// Bucket bounds for the age of a report provided to an inherent, in seconds.
	const REPORT_AGE_BUCKETS: [f64; 14] =
		[0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 20.0, 30.0, 60.0];

	fn register(registry: &Registry) -> Result<Self, PrometheusError> {
		Ok(Self {
			ticks: register(
				CounterVec::new(
					Opts::new("substrate_price_oracle_ticks_total", "Number of ticks by outcome"),
					&["outcome"],
				)?,
				registry,
			)?,
			tick_duration: register(
				Histogram::with_opts(
					HistogramOpts::new(
						"substrate_price_oracle_tick_duration_seconds",
						"Duration of the ticks that fetched the markets",
					)
					.buckets(Self::TICK_DURATION_BUCKETS.to_vec()),
				)?,
				registry,
			)?,
			market_results: register(
				CounterVec::new(
					Opts::new(
						"substrate_price_oracle_market_results_total",
						"Number of ticks a market ended with a result, by market and result: priced, \
						how the fetch failed, or the reason the runtime did not price it, prefixed \
						with parse_",
					),
					&["market", "result"],
				)?,
				registry,
			)?,
			market_fetch_duration: register(
				HistogramVec::new(
					HistogramOpts::new(
						"substrate_price_oracle_market_fetch_duration_seconds",
						"Time from the start of a tick until the responses of a market were \
						delivered for parsing, by market. Failed fetches are not recorded",
					)
					.buckets(Self::MARKET_FETCH_DURATION_BUCKETS.to_vec()),
					&["market"],
				)?,
				registry,
			)?,
			pair_market_margins: register(
				GaugeVec::new(
					Opts::new(
						"substrate_price_oracle_pair_market_margin",
						"Markets that went into a pair beyond its quorum in the last tick that \
						aggregated, by pair",
					),
					&["pair"],
				)?,
				registry,
			)?,
			received_reports: register(
				CounterVec::new(
					Opts::new(
						"substrate_price_oracle_received_reports_total",
						"Number of reports received from peers, by validation result",
					),
					&["result"],
				)?,
				registry,
			)?,
			sent_reports: register(
				CounterVec::new(
					Opts::new(
						"substrate_price_oracle_sent_reports_total",
						"Number of reports sent to peers, by result",
					),
					&["result"],
				)?,
				registry,
			)?,
			pool_reports: register(
				Gauge::new(
					"substrate_price_oracle_pool_reports",
					"Number of reports in the pool at the start of the last tick",
				)?,
				registry,
			)?,
			provided_report_age: register(
				Histogram::with_opts(
					HistogramOpts::new(
						"substrate_price_oracle_provided_report_age_seconds",
						"Age of the reports this node provided for the blocks it built: its clock \
						at that moment minus the timestamp of the report, which is the clock of \
						the signer.",
					)
					.buckets(Self::REPORT_AGE_BUCKETS.to_vec()),
				)?,
				registry,
			)?,
			connection_duration: register(
				HistogramVec::new(
					HistogramOpts::new(
						"substrate_price_oracle_connection_duration_seconds",
						"Time to open a new connection to a host of a market, by host and \
						result: ok, error, or cancelled when the request ended first. Its count \
						stays flat while connections are reused",
					)
					.buckets(Self::CONNECTION_DURATION_BUCKETS.to_vec()),
					&["host", "result"],
				)?,
				registry,
			)?,
		})
	}
}

#[cfg(test)]
impl Metrics {
	/// The number of connections to `host` recorded with `result`.
	pub(crate) fn connections(&self, host: &str, result: &str) -> u64 {
		let metrics = self.0.as_ref().expect("metrics are registered");
		metrics
			.connection_duration
			.with_label_values(&[host, result])
			.get_sample_count()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn provided_report_ages_are_recorded() {
		let registry = Registry::new();
		let metrics = Metrics::register(Some(&registry));
		metrics.on_provided_report(Duration::from_millis(1_200));
		metrics.on_provided_report(Duration::ZERO);

		let ages = &metrics.0.as_ref().expect("registered").provided_report_age;
		assert_eq!(ages.get_sample_count(), 2);
		assert_eq!(ages.get_sample_sum(), 1.2);
		// Disabled metrics record nothing and do not panic.
		Metrics::default().on_provided_report(Duration::from_secs(1));
		assert!(Metrics::register(None).0.is_none());
	}
}
