// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

//! Speculative messaging Prometheus metrics, prefixed with `parachain_spec_msg_`.
//!
//! Counters start at the first finalized snapshot. They omit messages acknowledged or retired
//! before backfill can identify them. Pending gauges include retained startup backlog and wait
//! for backfill when needed. Age starts when this process observes a message.
//! Unexpected gaps or malformed known variants withdraw delivery metrics until restart.
//!
//! Observed confirmation percentage per node and recipient, excluding idle traffic.
//! The counter misses messages first acknowledged by the ACK that retires a lane.
//! Use totals: confirmation rates can exceed send rates while draining backlog.
//!
//! ```promql
//! 100 * parachain_spec_msg_messages_confirmed_total
//!   / (parachain_spec_msg_messages_sent_total > 0)
//! ```
//!
//! Oldest pending age in seconds:
//!
//! ```promql
//! clamp_min(time() - (parachain_spec_msg_oldest_pending_timestamp_seconds > 0), 0)
//! ```
//!
//! Fetch success percentage, excluding expected unwritten-stream polls and idle windows:
//!
//! ```promql
//! 100 * sum without(result) (
//!   rate(parachain_spec_msg_fetch_requests_total{result="success"}[5m]))
//! / (sum without(result) (
//!   rate(parachain_spec_msg_fetch_requests_total{result!="unknown_stream_pending"}[5m])) > 0)
//! ```

use crate::LOG_TARGET;
use codec::DecodeAll;
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::StreamId;
use cumulus_primitives_spec_messaging_protocol::ChannelMessage;
use prometheus_endpoint::{register, CounterVec, GaugeVec, Opts, PrometheusError, Registry, U64};
use std::{
	collections::{BTreeMap, VecDeque},
	ops::Range,
	sync::Arc,
};

struct Inner {
	sent: CounterVec<U64>,
	confirmed: CounterVec<U64>,
	pending: GaugeVec<U64>,
	oldest_pending: GaugeVec<U64>,
	fetch_requests: CounterVec<U64>,
	fetch_attempts: CounterVec<U64>,
}

/// Shared speculative-messaging metrics. The default is disabled.
#[derive(Clone, Default)]
pub struct Metrics(Option<Arc<Inner>>);

impl Metrics {
	/// Register in the node's registry, or disable instrumentation when it has no registry.
	pub fn register(registry: Option<&Registry>) -> Result<Self, PrometheusError> {
		let Some(registry) = registry else { return Ok(Self::default()) };
		Ok(Self(Some(Arc::new(Inner {
			sent: register(
				CounterVec::new(
					Opts::new(
						"parachain_spec_msg_messages_sent_total",
						"Finalized outbound Data messages observed after this process's baseline.",
					),
					&["recipient"],
				)?,
				registry,
			)?,
			confirmed: register(
				CounterVec::new(
					Opts::new(
						"parachain_spec_msg_messages_confirmed_total",
						"Data sends counted by this process and covered by a finalized receiver watermark.",
					),
					&["recipient"],
				)?,
				registry,
			)?,
			pending: register(
				GaugeVec::new(
					Opts::new(
						"parachain_spec_msg_messages_pending",
						"Finalized Data awaiting receiver confirmation, including retained startup backlog.",
					),
					&["recipient"],
				)?,
				registry,
			)?,
			oldest_pending: register(
				GaugeVec::new(
					Opts::new(
						"parachain_spec_msg_oldest_pending_timestamp_seconds",
						"Unix time the oldest pending Data was observed in this process; zero if none.",
					),
					&["recipient"],
				)?,
				registry,
			)?,
			fetch_requests: register(
				CounterVec::new(
					Opts::new(
						"parachain_spec_msg_fetch_requests_total",
						"Logical fetch outcomes after peer fallback, including cancelled fetches.",
					),
					&["source", "kind", "result"],
				)?,
				registry,
			)?,
			fetch_attempts: register(
				CounterVec::new(
					Opts::new(
						"parachain_spec_msg_fetch_attempts_total",
						"Individual peer fetch attempt outcomes after decoding and verification.",
					),
					&["source", "kind", "result"],
				)?,
				registry,
			)?,
		}))))
	}

	pub(crate) fn delivery(&self) -> Option<DeliveryMetrics> {
		self.0.as_ref().map(|metrics| DeliveryMetrics {
			metrics: metrics.clone(),
			channels: Some(BTreeMap::new()),
			baseline_at: None,
		})
	}

	pub(crate) fn fetch(&self, source: ParaId, kind: FetchKind) -> FetchMetrics<'_> {
		let observation = FetchMetrics {
			metrics: self.0.as_deref(),
			source: self.0.as_ref().map(|_| source.to_string()).unwrap_or_default(),
			kind: kind.label(),
			result: "cancelled",
		};
		if let Some(metrics) = observation.metrics {
			// A failed first fetch must yield a zero success rate, not an absent numerator.
			metrics.fetch_requests.with_label_values(&[
				&observation.source,
				observation.kind,
				"success",
			]);
			metrics.fetch_attempts.with_label_values(&[
				&observation.source,
				observation.kind,
				"success",
			]);
		}
		observation
	}
}

/// The caller knows whether an unwritten stream is expected; the wire request alone does not.
#[derive(Clone, Copy)]
pub(crate) enum FetchKind {
	Channel { pending: bool },
	Register { pending: bool },
	Proof,
	Backfill,
	Other,
}

impl FetchKind {
	fn label(self) -> &'static str {
		match self {
			Self::Channel { .. } => "channel",
			Self::Register { .. } => "register",
			Self::Proof => "proof",
			Self::Backfill => "backfill",
			Self::Other => "other",
		}
	}

	pub(crate) fn expects_unknown_stream(self) -> bool {
		matches!(self, Self::Channel { pending: true } | Self::Register { pending: true })
	}
}

/// Dropping an in-progress request (e.g. the inherent's deadline) is observable too.
pub(crate) struct FetchMetrics<'a> {
	metrics: Option<&'a Inner>,
	source: String,
	kind: &'static str,
	result: &'static str,
}

/// One request to one peer. A fetch can have several in progress at once.
pub(crate) struct AttemptMetrics<'a> {
	fetch: &'a FetchMetrics<'a>,
	result: &'static str,
}

impl FetchMetrics<'_> {
	pub(crate) fn start_attempt(&self) -> AttemptMetrics<'_> {
		AttemptMetrics { fetch: self, result: "cancelled" }
	}

	pub(crate) fn finish(&mut self, result: &'static str) {
		self.result = result;
	}
}

impl Drop for FetchMetrics<'_> {
	fn drop(&mut self) {
		if let Some(metrics) = self.metrics {
			metrics
				.fetch_requests
				.with_label_values(&[&self.source, self.kind, self.result])
				.inc();
		}
	}
}

impl AttemptMetrics<'_> {
	pub(crate) fn finish(mut self, result: &'static str) {
		self.result = result;
	}
}

impl Drop for AttemptMetrics<'_> {
	fn drop(&mut self) {
		if let Some(metrics) = self.fetch.metrics {
			metrics
				.fetch_attempts
				.with_label_values(&[&self.fetch.source, self.fetch.kind, self.result])
				.inc();
		}
	}
}

#[derive(Default)]
struct ChannelDelivery {
	/// Positions before this baseline enter the pending gauges but neither counter.
	baseline: u64,
	/// The next finalized position to inspect. Set to the existing count at startup.
	next: u64,
	/// The retained backlog before the baseline has not yet been read or confirmed.
	history_pending: bool,
	/// Only Data positions, with the Unix time they were first observed finalized.
	pending: VecDeque<(u64, u64)>,
}

impl ChannelDelivery {
	/// Update a channel and return new sends and confirmations, or the unreadable position.
	fn observe(
		&mut self,
		count: u64,
		up_to: Option<u64>,
		now: u64,
		baseline_at: u64,
		backfill: impl FnOnce() -> Range<u64>,
		payload: impl Fn(u64) -> Option<Vec<u8>>,
	) -> Result<(u64, u64), u64> {
		let data_at =
			|position| payload(position).and_then(|bytes| is_data(&bytes)).ok_or(position);
		let gap = if self.next < count || self.history_pending { backfill() } else { 0..0 };
		let waiting = !gap.is_empty() && up_to.is_some_and(|mark| mark < gap.end);
		let mut sent = 0;
		// A new checkpoint can move the serving floor past the next unclassified send.
		// Wait for that range unless it was acknowledged or retired before backfill.
		if !waiting || self.next >= gap.end {
			for position in self.next.max(gap.end)..count {
				if data_at(position)? {
					self.pending.push_back((position, now));
					sent += 1;
				}
			}
			self.next = self.next.max(count);
		}

		// A force-close can retire the lane without confirming any pending sends.
		let Some(up_to) = up_to else {
			self.pending = VecDeque::new();
			self.history_pending = false;
			return Ok((sent, 0));
		};
		let up_to = up_to.min(count);
		if self.history_pending && (!waiting || up_to >= self.baseline) {
			// The startup backlog predates this process's first finalized snapshot.
			for position in (gap.end.max(up_to)..self.baseline).rev() {
				if data_at(position)? {
					self.pending.push_front((position, baseline_at));
				}
			}
			self.history_pending = false;
		}

		let mut confirmed = 0;
		while let Some(&(position, _)) =
			self.pending.front().filter(|(position, _)| *position < up_to)
		{
			self.pending.pop_front();
			confirmed += u64::from(position >= self.baseline);
		}
		Ok((sent, confirmed))
	}
}

/// Unknown variant tags may come from a newer runtime. Malformed known variants remain errors.
fn is_data(bytes: &[u8]) -> Option<bool> {
	match ChannelMessage::decode_all(&mut &bytes[..]) {
		Ok(message) => Some(matches!(message, ChannelMessage::Data(_))),
		// The known envelope uses 0 for Data and 1 for Close.
		Err(_) if bytes.first().is_some_and(|tag| *tag > 1) => Some(false),
		Err(_) => None,
	}
}

/// Kept with the archive so payloads are classified before retention deletes them. Only pending
/// positions are retained, not payloads or an ever-growing history of delivered messages.
pub(crate) struct DeliveryMetrics {
	metrics: Arc<Inner>,
	/// None after incomplete history: withdrawn series must stay absent until restart.
	channels: Option<BTreeMap<StreamId, ChannelDelivery>>,
	baseline_at: Option<u64>,
}

impl DeliveryMetrics {
	pub(crate) fn metrics(&self) -> Metrics {
		Metrics(Some(self.metrics.clone()))
	}

	pub(crate) fn observe(
		&mut self,
		counts: impl IntoIterator<Item = (StreamId, u64)>,
		watermarks: Option<&BTreeMap<StreamId, u64>>,
		now: u64,
		backfill: impl Fn(&StreamId) -> Range<u64>,
		payload: impl Fn(&StreamId, u64) -> Option<Vec<u8>>,
	) {
		let Some(channels) = &mut self.channels else { return };
		let baseline_at = self.baseline_at.unwrap_or(now);
		let mut recipients = BTreeMap::<ParaId, Option<(u64, Option<u64>)>>::new();
		for (stream, count) in counts {
			let StreamId::Channel { recipient, .. } = stream else { continue };
			let label = recipient.to_string();
			let labels = [label.as_str()];
			let channel = channels.entry(stream).or_insert_with(|| {
				let baseline = if self.baseline_at.is_none() { count } else { 0 };
				ChannelDelivery {
					baseline,
					next: baseline,
					history_pending: baseline > 0,
					..Default::default()
				}
			});
			// Only a successful snapshot can establish that a lane has retired.
			let up_to = watermarks.map_or(Some(0), |marks| marks.get(&stream).copied());
			let (sent, confirmed) = match channel.observe(
				count,
				up_to,
				now,
				baseline_at,
				|| backfill(&stream),
				|position| payload(&stream, position),
			) {
				Ok(counts) => counts,
				Err(position) => {
					// Metrics never prevent pruning; withhold partial delivery statistics.
					self.metrics.sent.reset();
					self.metrics.confirmed.reset();
					self.metrics.pending.reset();
					self.metrics.oldest_pending.reset();
					self.channels = None;
					log::warn!(
						target: LOG_TARGET,
						"Delivery metrics withdrawn until restart: missing payload or malformed known \
						 variant at {stream:?} position {position}",
					);
					return;
				},
			};
			self.metrics.sent.with_label_values(&labels).inc_by(sent);
			self.metrics.confirmed.with_label_values(&labels).inc_by(confirmed);

			// A recipient's gauges need a complete backlog from every lane.
			let totals = recipients.entry(recipient).or_insert(Some((0, None)));
			if channel.history_pending || channel.next < count {
				*totals = None;
			}
			let Some((pending, oldest)) = totals else { continue };
			*pending += channel.pending.len() as u64;
			if let Some((_, timestamp)) = channel.pending.front() {
				*oldest = Some(oldest.map_or(*timestamp, |old| old.min(*timestamp)));
			}
		}
		self.baseline_at = Some(baseline_at);
		for (recipient, totals) in recipients {
			let label = recipient.to_string();
			let Some((pending, oldest)) = totals else {
				// A seeded channel's unseen backlog must not look like an empty queue.
				let _ = self.metrics.pending.remove_label_values(&[&label]);
				let _ = self.metrics.oldest_pending.remove_label_values(&[&label]);
				continue;
			};
			self.metrics.pending.with_label_values(&[&label]).set(pending);
			self.metrics
				.oldest_pending
				.with_label_values(&[&label])
				.set(oldest.unwrap_or(0));
		}
	}
}
