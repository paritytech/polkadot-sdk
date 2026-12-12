// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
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

//! Prometheus metrics for speculative messaging peer discovery.
//!
//! Find followed parachains for which this node has no peers to dial. Each followed para has
//! two series, one per origin, even when discovery is still starting. Closing a channel removes
//! the series once the node stops following its counterparty. `relay_bootnode` counts peers
//! from the selected relay-discovered record, and `para_dht` counts additional peers found
//! through the parachain DHT. For own-chain sync peers, use `substrate_sync_peers`.
//!
//! ```promql
//! sum without (origin) (parachain_spec_msg_discovery_peers) == 0
//! ```
//!
//! Round counters are node-wide. Both `changed` and `unchanged` mean that a round produced a
//! usable record. A round that reached its deadline can still use answers received in time.
//!
//! ```promql
//! rate(parachain_spec_msg_discovery_relay_rounds_total[10m])
//! rate(parachain_spec_msg_discovery_relay_round_timeouts_total[10m])
//! ```
//!
//! Check whether the second discovery stage can join remote DHTs and complete peer lookups.
//! If a join fails, the fetcher can still try peers from the relay-discovered record.
//!
//! ```promql
//! increase(parachain_spec_msg_discovery_dht_joins_total{result="failed"}[30m])
//! rate(parachain_spec_msg_discovery_dht_queries_total[10m])
//! ```

use cumulus_primitives_core::ParaId;
use prometheus_endpoint::{
	prometheus::{
		core::{Collector, Desc},
		proto::MetricFamily,
	},
	register, Counter, CounterVec, Gauge, GaugeVec, Histogram, HistogramOpts, Opts,
	PrometheusError, Registry, U64,
};
use std::{sync::Arc, time::Duration};

const NAMESPACE: &str = "parachain_spec_msg_discovery";

#[derive(Clone)]
struct Inner {
	paras: GaugeVec<U64>,
	peers: GaugeVec<U64>,
	relay_rounds: CounterVec<U64>,
	relay_round_duration: Histogram,
	relay_providers: Counter<U64>,
	relay_nodes_answered: Counter<U64>,
	relay_nodes_conflicting: Counter<U64>,
	relay_timeouts: Counter<U64>,
	dht_joins: CounterVec<U64>,
	dht_queries: CounterVec<U64>,
	peer_events: CounterVec<U64>,
}

impl Inner {
	fn collectors(&self) -> [&dyn Collector; 11] {
		[
			&self.paras,
			&self.peers,
			&self.relay_rounds,
			&self.relay_round_duration,
			&self.relay_providers,
			&self.relay_nodes_answered,
			&self.relay_nodes_conflicting,
			&self.relay_timeouts,
			&self.dht_joins,
			&self.dht_queries,
			&self.peer_events,
		]
	}
}

// Register the whole group at once so a name collision leaves no idle discovery series behind.
impl Collector for Inner {
	fn desc(&self) -> Vec<&Desc> {
		self.collectors().into_iter().flat_map(Collector::desc).collect()
	}

	fn collect(&self) -> Vec<MetricFamily> {
		self.collectors().into_iter().flat_map(Collector::collect).collect()
	}
}

/// Shared instrumentation. The default handle has no registry.
#[derive(Clone, Default)]
pub(crate) struct Metrics(Option<Arc<Inner>>);

impl Metrics {
	pub(crate) fn register(registry: Option<&Registry>) -> Result<Self, PrometheusError> {
		let Some(registry) = registry else { return Ok(Self::default()) };
		let opts = |name, help| Opts::new(name, help).namespace(NAMESPACE);
		let counter = |name, help| Counter::with_opts(opts(name, help));
		let counter_vec = |name, help, label| CounterVec::new(opts(name, help), &[label]);
		let inner = Inner {
			paras: GaugeVec::new(
				opts("paras", "Remote parachains followed or skipped by the discovery limit."),
				&["state"],
			)?,
			peers: GaugeVec::new(
				opts("peers", "Peers available to dial for each followed parachain, by origin."),
				&["para_id", "origin"],
			)?,
			relay_rounds: counter_vec(
				"relay_rounds_total",
				"Completed relay discovery rounds by bootnode record outcome.",
				"result",
			)?,
			relay_round_duration: Histogram::with_opts(
				HistogramOpts::new(
					"relay_round_duration_seconds",
					"Time per completed relay discovery round.",
				)
				.namespace(NAMESPACE)
				.buckets(vec![0.1, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 45.0, 60.0]),
			)?,
			relay_providers: counter(
				"relay_providers_queried_total",
				"Relay providers queried via /paranode, counted once per provider per round.",
			)?,
			relay_nodes_answered: counter(
				"relay_nodes_answered_total",
				"Distinct nonlocal parachain nodes named in decoded answers, summed over rounds.",
			)?,
			relay_nodes_conflicting: counter(
				"relay_nodes_conflicting_total",
				"Answering parachain nodes naming a valid DHT different from the selected DHT.",
			)?,
			relay_timeouts: counter(
				"relay_round_timeouts_total",
				"Relay discovery rounds that reached their deadline, including partial results.",
			)?,
			dht_joins: counter_vec(
				"dht_joins_total",
				"Attempts to open a parachain client Kademlia instance, by outcome.",
				"result",
			)?,
			dht_queries: counter_vec(
				"dht_queries_total",
				"Parachain DHT peer lookups, including skipped and abandoned queries.",
				"result",
			)?,
			peer_events: counter_vec(
				"peer_events_total",
				"Peer discoveries, evictions, bans and bad bootnode reports.",
				"event",
			)?,
		};
		let metrics = Self(Some(Arc::new(register(inner, registry)?)));
		metrics.paras(0, 0);
		Ok(metrics)
	}

	pub(crate) fn paras(&self, followed: usize, skipped: usize) {
		if let Some(metrics) = &self.0 {
			metrics.paras.with_label_values(&["followed"]).set(followed as u64);
			metrics.paras.with_label_values(&["skipped"]).set(skipped as u64);
		}
	}

	/// Allocate the series once per follow. Follow and unfollow are serialized by the caller.
	pub(crate) fn follow(&self, para: ParaId) -> Option<PeerGauge> {
		let metrics = self.0.as_ref()?;
		let para = para.to_string();
		Some(PeerGauge {
			bootnodes: metrics.peers.with_label_values(&[&para, "relay_bootnode"]),
			discovered: metrics.peers.with_label_values(&[&para, "para_dht"]),
		})
	}

	pub(crate) fn unfollow(&self, para: ParaId) {
		if let Some(metrics) = &self.0 {
			let para = para.to_string();
			for origin in ["relay_bootnode", "para_dht"] {
				let _ = metrics.peers.remove_label_values(&[&para, origin]);
			}
		}
	}

	pub(crate) fn relay_round(&self, result: &'static str, duration: Duration) {
		if let Some(metrics) = &self.0 {
			metrics.relay_rounds.with_label_values(&[result]).inc();
			metrics.relay_round_duration.observe(duration.as_secs_f64());
		}
	}

	pub(crate) fn relay_nodes(&self, answered: usize, conflicting: usize) {
		if let Some(metrics) = &self.0 {
			metrics.relay_nodes_answered.inc_by(answered as u64);
			metrics.relay_nodes_conflicting.inc_by(conflicting as u64);
		}
	}

	pub(crate) fn relay_providers(&self, asked: usize) {
		if let Some(metrics) = &self.0 {
			metrics.relay_providers.inc_by(asked as u64);
		}
	}

	pub(crate) fn relay_timeout(&self) {
		if let Some(metrics) = &self.0 {
			metrics.relay_timeouts.inc();
		}
	}

	pub(crate) fn dht_join(&self, result: &'static str) {
		if let Some(metrics) = &self.0 {
			metrics.dht_joins.with_label_values(&[result]).inc();
		}
	}

	pub(crate) fn dht_query(&self, result: &'static str) {
		if let Some(metrics) = &self.0 {
			metrics.dht_queries.with_label_values(&[result]).inc();
		}
	}

	pub(crate) fn peer_event(&self, event: &'static str) {
		if let Some(metrics) = &self.0 {
			metrics.peer_events.with_label_values(&[event]).inc();
		}
	}
}

/// Child gauges for one follow. Once unfollowed, workers still holding these handles can only
/// update the detached samples. A subsequent follow creates fresh samples for the same labels.
#[derive(Clone)]
pub(crate) struct PeerGauge {
	bootnodes: Gauge<U64>,
	discovered: Gauge<U64>,
}

impl PeerGauge {
	pub(crate) fn set(&self, bootnodes: usize, discovered: usize) {
		self.bootnodes.set(bootnodes as u64);
		self.discovered.set(discovered as u64);
	}
}

#[cfg(test)]
pub(crate) fn scrape(registry: &Registry) -> String {
	prometheus_endpoint::prometheus::TextEncoder::new()
		.encode_to_string(&registry.gather())
		.expect("the registry contains valid metrics; qed")
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn gauges_exist_only_while_followed_and_old_handles_stay_detached() {
		let registry = Registry::new();
		let metrics = Metrics::register(Some(&registry)).expect("fresh registry; qed");
		let para = 2000.into();
		let old = metrics.follow(para).expect("metrics enabled; qed");
		let bootnodes =
			r#"parachain_spec_msg_discovery_peers{origin="relay_bootnode",para_id="2000"}"#;
		let discovered = r#"parachain_spec_msg_discovery_peers{origin="para_dht",para_id="2000"}"#;
		let samples = scrape(&registry);
		assert!(samples.contains(&format!("{bootnodes} 0")));
		assert!(samples.contains(&format!("{discovered} 0")));

		old.set(2, 4);
		let samples = scrape(&registry);
		assert!(samples.contains(&format!("{bootnodes} 2")));
		assert!(samples.contains(&format!("{discovered} 4")));
		metrics.unfollow(para);
		assert!(!scrape(&registry).contains(r#"para_id="2000""#));

		let current = metrics.follow(para).expect("metrics enabled; qed");
		current.set(0, 3);
		old.set(9, 9);
		let samples = scrape(&registry);
		assert!(samples.contains(&format!("{bootnodes} 0")));
		assert!(samples.contains(&format!("{discovered} 3")));
	}

	#[test]
	fn exports_relay_round_counts_and_duration_in_seconds() {
		let registry = Registry::new();
		let metrics = Metrics::register(Some(&registry)).expect("fresh registry; qed");
		metrics.relay_round("changed", Duration::from_secs(30));
		metrics.relay_timeout();
		metrics.relay_providers(6);
		metrics.relay_nodes(4, 1);
		metrics.paras(2, 1);
		let samples = scrape(&registry);
		for suffix in [
			r#"relay_rounds_total{result="changed"} 1"#,
			r#"relay_round_duration_seconds_bucket{le="30"} 1"#,
			"relay_round_duration_seconds_count 1",
			"relay_round_duration_seconds_sum 30",
			"relay_round_timeouts_total 1",
			"relay_providers_queried_total 6",
			"relay_nodes_answered_total 4",
			"relay_nodes_conflicting_total 1",
			r#"paras{state="followed"} 2"#,
			r#"paras{state="skipped"} 1"#,
		] {
			let expected = format!("{NAMESPACE}_{suffix}");
			assert!(samples.lines().any(|sample| sample == expected), "{expected}");
		}
	}

	#[test]
	fn registration_supports_disabled_metrics_and_leaves_no_partial_group_on_a_conflict() {
		let disabled = Metrics::register(None).expect("no registry is required; qed");
		assert!(disabled.follow(2000.into()).is_none());
		let registry = Registry::new();
		let conflict = Counter::<U64>::with_opts(
			Opts::new("peer_events_total", "An existing collector.").namespace(NAMESPACE),
		)
		.expect("valid counter; qed");
		register(conflict, &registry).expect("fresh registry; qed");
		let before = scrape(&registry);
		assert!(Metrics::register(Some(&registry)).is_err());
		assert_eq!(scrape(&registry), before);
	}
}
