// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// Cumulus is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Cumulus is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Cumulus. If not, see <https://www.gnu.org/licenses/>.

//! The receiver, inclusion tier only:
//!
//! - [`Receiver::on_root`]: under a source's newest included root, fetch channel data and `Ack`
//!   heads, and rebind every unfinalized endpoint to it.
//! - [`Receiver::inherent_data`]: consume within a [`Budget`], only items already liftable.
//! - `Receiver::note_block`: note an imported block's record.
//! - [`Receiver::assemble`]: one lift per recorded stream, checked with `build_requires_entry`.

use crate::{
	fetch::{fetch_head, fetch_range, RequestError, Rotating, Transport},
	metrics::{FetchKind, Metrics},
	pool::{Binding, HeadRead, SourcePool},
	LOG_TARGET,
};
use codec::DecodeAll;
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{
	build_requires_entry, leaf_hash, ConsumptionRecord, Interval, LiftsBySource, MessagePosition,
	MmrExtensionProof, MmrFrontier, RequiresLift, SourceStreams, StreamId, StreamProof,
	StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::{
	ConsumedStreams, FetchError, InChannelId, LossyRead, MessagingInherentData, OutChannelId,
	RangeResponse, Register,
};
use parking_lot::Mutex;
use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	fmt::Debug,
	hash::Hash as StdHash,
	sync::{
		atomic::{AtomicUsize, Ordering},
		Arc,
	},
};

/// Payload bytes asked for per channel fetch: what a server serves at most.
pub const FETCH_MAX_BYTES: u32 = crate::protocol::MAX_PAYLOAD_BYTES;

/// Payloads buffered per channel beyond its cursor before fetching pauses.
pub const MAX_BUFFERED_PAYLOADS: usize = 4096;

/// Payload bytes buffered per channel beyond its cursor before fetching pauses. A sender that
/// ignores our grant could otherwise send faster than the budget consumes and fill memory.
pub const MAX_BUFFERED_BYTES: u64 = 8 * 1024 * 1024;

/// Limits what the collator offers per block. The runtime trims the offer to its own limits.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
	/// Streams touched per block: channel items and register reads.
	pub max_streams: u32,
	/// Register reads per block.
	pub max_reads: u32,
	/// Payloads per block.
	pub max_payloads: u32,
	/// Payload bytes per block.
	pub max_bytes: u64,
}

impl Default for Budget {
	/// Sized against the benchmarked per-payload and enqueue weights.
	fn default() -> Self {
		Self { max_streams: 16, max_reads: 8, max_payloads: 256, max_bytes: 256 * 1024 }
	}
}

/// What the chain consumes from one source at some block.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SourceWants {
	/// The source's channels to us, with our stored frontier of each.
	pub channels: BTreeMap<InChannelId, MmrFrontier>,
	/// Our channels to the source, with the cursor of the register to read from its `Ack` stream.
	pub registers: BTreeMap<OutChannelId, MessagePosition>,
}

/// The chain's consumption view at a block, per source.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct ChainView {
	/// What is consumed from each source.
	pub sources: BTreeMap<ParaId, SourceWants>,
}

impl ChainView {
	/// Group channels by sender and registers by recipient.
	pub fn new(consumed: ConsumedStreams) -> Self {
		let mut sources: BTreeMap<ParaId, SourceWants> = BTreeMap::new();
		for (id, frontier) in consumed.channels {
			sources.entry(id.sender).or_default().channels.insert(id, frontier);
		}
		for (id, cursor) in consumed.registers {
			sources.entry(id.recipient).or_default().registers.insert(id, cursor);
		}
		Self { sources }
	}
}

/// An unfinalized block's consumption.
struct LiveBlock {
	number: u64,
	record: ConsumptionRecord,
}

struct State<H> {
	finalized: u64,
	sources: BTreeMap<ParaId, SourcePool>,
	live: HashMap<H, LiveBlock>,
}

impl<H: Copy + Eq + StdHash> State<H> {
	fn live_endpoints(&self, source: ParaId) -> impl Iterator<Item = (StreamId, &MmrFrontier)> {
		self.live
			.values()
			.filter_map(move |block| block.record.entries.get(&source))
			.flatten()
			.map(|(stream, interval)| (*stream, &interval.end))
	}

	fn unbound_endpoints(
		&self,
		source: ParaId,
		root: StreamsRoot,
	) -> impl Iterator<Item = (StreamId, &MmrFrontier)> {
		let pool = self.sources.get(&source);
		// Sibling blocks can reach the same leaf count with different peaks.
		let mut seen = BTreeSet::new();
		self.live_endpoints(source)
			.filter(move |(stream, end)| seen.insert((*stream, end.leaf_count(), end.peaks())))
			.filter(move |(stream, end)| !pool.is_some_and(|p| lifts_to(p, stream, end, &root)))
	}
}

/// The receiver side of chain `us`, fetching over `T`. `H` is the chain's block hash.
pub struct Receiver<H, T: ?Sized> {
	us: ParaId,
	budget: Budget,
	transport: Rotating<T>,
	state: Mutex<State<H>>,
	/// Where the next block starts handing out budget.
	rotation: AtomicUsize,
	metrics: Metrics,
}

impl<H, T> Receiver<H, T>
where
	H: Copy + Eq + StdHash + Debug,
	T: Transport + ?Sized,
{
	/// A receiver with an empty pool.
	pub fn new(us: ParaId, budget: Budget, transport: Arc<T>) -> Self {
		Self {
			us,
			budget,
			transport: Rotating::new(transport),
			state: Mutex::new(State {
				finalized: 0,
				sources: BTreeMap::new(),
				live: HashMap::new(),
			}),
			rotation: AtomicUsize::new(0),
			metrics: Metrics::default(),
		}
	}

	/// Record fetch outcomes in the node's shared metrics registry.
	pub fn with_metrics(mut self, metrics: Metrics) -> Self {
		self.metrics = metrics;
		self
	}

	/// The sources of the unfinalized blocks' consumption records, which a resubmission may need
	/// to fetch from.
	pub fn live_sources(&self) -> BTreeSet<ParaId> {
		self.state
			.lock()
			.live
			.values()
			.flat_map(|block| block.record.entries.keys().copied())
			.collect()
	}

	#[cfg(test)]
	pub(crate) fn newest_root(&self, source: &ParaId) -> Option<StreamsRoot> {
		self.state.lock().sources.get(source).and_then(SourcePool::newest_root)
	}

	/// Stop consuming from `source`, so the next block is built without it.
	pub fn forget(&self, source: &ParaId) {
		if let Some(pool) = self.state.lock().sources.get_mut(source) {
			pool.forget();
		}
	}

	/// Whether the record of block `hash` is noted and not final yet.
	#[cfg(test)]
	pub(crate) fn is_live(&self, hash: &H) -> bool {
		self.state.lock().live.contains_key(hash)
	}

	/// A settled root covers the current watches and can prove every live block's endpoint.
	pub fn is_settled(&self, source: &ParaId, root: &StreamsRoot, wants: &SourceWants) -> bool {
		let state = self.state.lock();
		let Some(pool) = state.sources.get(source) else { return false };
		pool.settled &&
			pool.newest_root().as_ref() == Some(root) &&
			wants.registers.keys().all(|id| {
				let stream = id.peer_ack_stream(self.us).1;
				pool.heads.get(&stream).is_some_and(|head| head.under == *root)
			}) && wants.channels.iter().all(|(id, stored)| {
			covers(pool, &id.sender_data_stream(self.us).1, stored.leaf_count())
		}) && state.unbound_endpoints(*source, *root).next().is_none()
	}

	/// `root` is `source`'s newest included root: fetch under it what `wants` names and bind the
	/// live endpoints to it. Under a root already
	/// settled this does nothing; under one whose last round had a failed fetch, it fetches again.
	pub async fn on_root(&self, source: ParaId, root: StreamsRoot, wants: &SourceWants) {
		if self.is_settled(&source, &root, wants) {
			return;
		}
		self.transport.next_round(source);
		self.state.lock().sources.entry(source).or_default().push_root(root);
		log::debug!(target: LOG_TARGET, "New root {root:?} of {source:?}: fetching");
		let started = std::time::Instant::now();
		let mut settled = true;

		for (id, stored) in &wants.channels {
			let stream = id.sender_data_stream(self.us).1;
			let cursor = stored.leaf_count();
			let Some((frontier, mut buffered_bytes)) = self.channel_start(source, &stream, stored)
			else {
				continue;
			};
			let start = frontier.leaf_count();
			let max_bytes =
				if buffer_full(start - cursor, buffered_bytes) { 0 } else { FETCH_MAX_BYTES };
			let mut result =
				self.fetch_from_frontier(source, stream, root, &frontier, max_bytes).await;
			if start > cursor {
				if let Err(error) = &result {
					match self.held_against(source, stream, stored, root, error).await {
						Held::Stale => {
							log::debug!(
								target: LOG_TARGET,
								"{stream:?} of {source:?} under {root:?} is another fork's from \
								 {cursor}: fetching it again",
							);
							// One statement: a guard `drop`ped by hand still makes the future
							// `!Send`.
							self.state
								.lock()
								.sources
								.entry(source)
								.or_default()
								.drop_payloads_from(&stream, cursor);
							buffered_bytes = 0;
							result = self
								.fetch_from_frontier(source, stream, root, stored, FETCH_MAX_BYTES)
								.await;
						},
						// An older root, e.g. after a relay chain reorg: consume only what it
						// commits, and keep the rest for a newer root.
						Held::EndsWithin(count, binding) => {
							let mut state = self.state.lock();
							let pool = state.sources.entry(source).or_default();
							pool.reach.insert(stream, count);
							pool.insert_binding(stream, count, root, binding);
						},
						Held::Unknown => {},
					}
				}
			}
			loop {
				let Ok(response) = result else {
					settled = false;
					break;
				};
				let start = response.frontier.leaf_count();
				let end = start + response.payloads.len() as u64;
				let reach = match response.lift.extension.leaf_count {
					0 => end,
					count => count,
				};
				buffered_bytes += response.payloads.iter().map(|p| p.len() as u64).sum::<u64>();
				let next =
					if start < end && end < reach && !buffer_full(end - cursor, buffered_bytes) {
						extended(&response.frontier, response.payloads.iter())
					} else {
						None
					};
				{
					let mut state = self.state.lock();
					let pool = state.sources.entry(source).or_default();
					pool.insert_payloads(stream, start, response.payloads.into_inner());
					pool.reach.insert(stream, reach);
					pool.insert_binding(stream, end, root, response.lift);
				}
				let Some(next) = next else { break };
				result =
					self.fetch_from_frontier(source, stream, root, &next, FETCH_MAX_BYTES).await;
			}
		}

		for (id, cursor) in &wants.registers {
			let stream = id.peer_ack_stream(self.us).1;
			match self.fetch_head(source, stream, root, cursor.0 == 0).await {
				Ok((head, tree_proof)) => {
					let mut state = self.state.lock();
					state.sources.entry(source).or_default().insert_head(stream, head, tree_proof);
				},
				Err(_) => settled = false,
			}
		}

		let unbound: Vec<_> = self
			.state
			.lock()
			.unbound_endpoints(source, root)
			.map(|(stream, end)| (stream, end.clone()))
			.collect();
		for (stream, endpoint) in unbound {
			settled &= self.fetch_binding(source, stream, &endpoint, root).await;
		}

		let mut state = self.state.lock();
		if let Some(pool) = state.sources.get_mut(&source) {
			// A newer root may have arrived meanwhile; it settles on its own.
			if pool.newest_root() == Some(root) {
				pool.settled = settled;
			}
		}
		log::debug!(
			target: LOG_TARGET,
			"Root {root:?} of {source:?}: fetch {} in {:?}",
			if settled { "settled" } else { "incomplete" },
			started.elapsed(),
		);
	}

	/// The frontier and buffered byte count after the contiguous payloads held from the cursor.
	fn channel_start(
		&self,
		source: ParaId,
		stream: &StreamId,
		stored: &MmrFrontier,
	) -> Option<(MmrFrontier, u64)> {
		let state = self.state.lock();
		let cursor = stored.leaf_count();
		let Some(pool) = state.sources.get(&source) else {
			return Some((stored.clone(), 0));
		};
		let (_, bytes) = pool.buffered(stream, cursor);
		Some((extended(stored, pool.contiguous_from(stream, cursor))?, bytes))
	}

	async fn fetch_from_frontier(
		&self,
		source: ParaId,
		stream: StreamId,
		root: StreamsRoot,
		frontier: &MmrFrontier,
		max_bytes: u32,
	) -> Result<RangeResponse, RequestError> {
		let kind = if max_bytes == 0 {
			FetchKind::Proof
		} else {
			FetchKind::Channel { pending: frontier.leaf_count() == 0 }
		};
		fetch_range(
			&self.transport,
			source,
			stream,
			root,
			MessagePosition(frontier.leaf_count()),
			max_bytes,
			Some(frontier),
			&self.metrics,
			kind,
		)
		.await
	}

	/// How the payloads the pool holds of the channel `stream` from `stored` relate to the stream
	/// under `root`, once the fetch from their end failed with `error`. Only a response that
	/// verifies under `root` tells: one with another frontier where they end, or a head that ends
	/// within them. A peer that refuses or lies proves nothing, so it cannot make the pool drop
	/// payloads that are the stream's.
	async fn held_against(
		&self,
		source: ParaId,
		stream: StreamId,
		stored: &MmrFrontier,
		root: StreamsRoot,
		error: &RequestError,
	) -> Held {
		let beyond_head = match error {
			RequestError::Diverged => return Held::Stale,
			RequestError::Unserved { refusals } => {
				refusals.iter().any(|(_, refusal)| *refusal == FetchError::BeyondHead)
			},
			RequestError::NoPeers => false,
		};
		if !beyond_head {
			return Held::Unknown;
		}
		// The stream may end within the payloads held: compare where its head ends.
		let Ok(head) =
			fetch_head(&self.transport, source, stream, root, &self.metrics, FetchKind::Proof)
				.await
		else {
			return Held::Unknown;
		};
		let mut known = head.frontier;
		if known.try_append(leaf_hash(&head.payload)).is_err() {
			return Held::Unknown;
		}
		let Some(within) = known.leaf_count().checked_sub(stored.leaf_count()) else {
			return Held::Unknown;
		};
		let Ok(within) = usize::try_from(within) else { return Held::Unknown };
		let state = self.state.lock();
		let Some(pool) = state.sources.get(&source) else { return Held::Unknown };
		let held: Vec<_> =
			pool.contiguous_from(&stream, stored.leaf_count()).take(within).collect();
		if held.len() != within {
			return Held::Unknown;
		}
		match extended(stored, held) {
			// The head read is the stream's entry under `root`: the identity extension at its end.
			Some(expected) if expected == known => Held::EndsWithin(
				known.leaf_count(),
				Binding {
					extension: MmrExtensionProof {
						leaf_count: known.leaf_count(),
						connecting_nodes: Default::default(),
					},
					tree_proof: head.tree_proof,
				},
			),
			Some(_) => Held::Stale,
			None => Held::Unknown,
		}
	}

	/// The offer under exactly `eligible`, without the window fallback.
	#[cfg(test)]
	pub(crate) fn inherent_data(
		&self,
		view: &ChainView,
		eligible: &BTreeMap<ParaId, StreamsRoot>,
	) -> MessagingInherentData {
		let rotation = self.rotation.fetch_add(1, Ordering::Relaxed);
		self.plan_locked(&self.state.lock(), view, eligible, rotation)
	}

	fn plan_locked(
		&self,
		state: &State<H>,
		view: &ChainView,
		roots: &BTreeMap<ParaId, StreamsRoot>,
		rotation: usize,
	) -> MessagingInherentData {
		let Budget { max_streams, max_reads, max_payloads, max_bytes } = self.budget;
		let mut data = MessagingInherentData::default();
		let sources: BTreeMap<_, _> = roots
			.iter()
			.filter_map(|(source, root)| Some((*source, (state.sources.get(source)?, root))))
			.collect();

		// Match the runtime's trim order: registers get half the slots first, then channels,
		// then any registers that still fit. Rotate within each list between blocks.
		let registers: Vec<_> = view
			.sources
			.iter()
			.flat_map(|(source, wants)| {
				wants.registers.iter().map(move |(id, cursor)| (*source, *id, *cursor))
			})
			.collect();
		let (first, rest) = registers.split_at(rotation % registers.len().max(1));
		let max_reads = max_reads.min(max_streams) as usize;
		let mut ready = Vec::new();
		for (source, id, cursor) in rest.iter().chain(first) {
			if ready.len() >= max_reads {
				break;
			}
			let stream = id.peer_ack_stream(self.us).1;
			let Some(&(pool, root)) = sources.get(source) else { continue };
			if let Some(head) = ready_head(pool, stream, *cursor, root) {
				ready.push((
					*id,
					LossyRead { frontier: head.frontier.clone(), payload: head.payload.clone() },
				));
			}
		}
		let reserved = ready.len().min(max_streams as usize / 2);
		let mut slots = max_streams as usize - reserved;
		let mut payloads_left = max_payloads as usize;
		let mut bytes_left = max_bytes;

		let channels: Vec<_> = view
			.sources
			.iter()
			.flat_map(|(source, wants)| {
				wants.channels.iter().map(move |(id, stored)| (*source, *id, stored))
			})
			.collect();
		let (first, rest) = channels.split_at(rotation % channels.len().max(1));
		for (source, id, stored) in rest.iter().chain(first) {
			if slots == 0 {
				break;
			}
			let Some(&(pool, root)) = sources.get(source) else { continue };
			let stream = id.sender_data_stream(self.us).1;
			if let Some((count, bytes)) =
				ready_prefix(pool, stream, stored, root, payloads_left, bytes_left)
			{
				let payloads = pool
					.contiguous_from(&stream, stored.leaf_count())
					.take(count)
					.cloned()
					.collect();
				slots -= 1;
				payloads_left -= count;
				bytes_left -= bytes;
				data.channels.insert(*id, payloads);
			}
		}

		data.registers.extend(ready.into_iter().take(reserved + slots));
		data
	}

	/// Apply the same cursor, proof and size checks as a full offer. One stream suffices.
	fn ready_root<'a>(
		&self,
		wants: &SourceWants,
		pool: &SourcePool,
		roots: impl Iterator<Item = &'a StreamsRoot>,
	) -> Option<StreamsRoot> {
		if self.budget.max_streams == 0 {
			return None;
		}
		roots
			.filter(|r| pool.roots.contains(r))
			.find(|root| {
				(self.budget.max_reads > 0 &&
					wants.registers.iter().any(|(id, cursor)| {
						ready_head(pool, id.peer_ack_stream(self.us).1, *cursor, root).is_some()
					})) || wants.channels.iter().any(|(id, stored)| {
					ready_prefix(
						pool,
						id.sender_data_stream(self.us).1,
						stored,
						root,
						self.budget.max_payloads as usize,
						self.budget.max_bytes,
					)
					.is_some()
				})
			})
			.copied()
	}

	/// The messaging inherent for a block whose parent has `view`, the first of its bundle.
	///
	/// Offer only what can be proved locally; background rounds fetch missing bindings. Try older
	/// roots only for a source with buffered work that its preferred root cannot lift.
	pub(crate) async fn author_with_window<Fut>(
		&self,
		view: &ChainView,
		mut roots: BTreeMap<ParaId, StreamsRoot>,
		window: impl Fn(ParaId) -> Fut,
	) -> MessagingInherentData
	where
		Fut: std::future::Future<Output = Result<Vec<StreamsRoot>, String>>,
	{
		let rotation = self.rotation.fetch_add(1, Ordering::Relaxed);
		let (preferred, queries) = {
			let state = self.state.lock();
			let preferred = self.plan_locked(&state, view, &roots, rotation);
			let offered: BTreeSet<_> = preferred
				.channels
				.keys()
				.map(|id| id.sender)
				.chain(preferred.registers.keys().map(|id| id.recipient))
				.collect();
			let queries: Vec<_> = roots
				.iter()
				.filter_map(|(source, newest)| {
					let pool = state.sources.get(source)?;
					if offered.contains(source) || pool.roots.iter().all(|r| r == newest) {
						return None;
					}
					let order = std::iter::once(newest)
						.chain(pool.roots.iter().rev().filter(|r| *r != newest));
					let usable = self.ready_root(&view.sources[source], pool, order)?;
					(usable != *newest).then_some(*source)
				})
				.collect();
			(preferred, queries)
		};
		if queries.is_empty() {
			return preferred;
		}
		let windows = futures::future::join_all(queries.into_iter().map(|source| {
			let read = window(source);
			async move { (source, read.await) }
		}))
		.await;

		// A round can complete while the relay answers. Select again against the current pool.
		let state = self.state.lock();
		for (source, result) in windows {
			let (Ok(eligible), Some(pool)) = (result, state.sources.get(&source)) else { continue };
			let newest = roots[&source];
			let order =
				std::iter::once(&newest).chain(eligible.iter().rev().filter(|r| **r != newest));
			if let Some(root) = self.ready_root(&view.sources[&source], pool, order) {
				roots.insert(source, root);
			}
		}
		self.plan_locked(&state, view, &roots, rotation)
	}

	/// Note an imported block's consumption record.
	pub(crate) fn note_block(&self, hash: H, number: u64, record: ConsumptionRecord) {
		let mut state = self.state.lock();
		if number > state.finalized {
			state.live.insert(hash, LiveBlock { number, record });
		}
	}

	/// Blocks up to `number` are final: drop their consumption and the material only they used.
	/// `finalized` is the view at the finalized block; the pool keeps every payload from the
	/// cursors there, since the best chain may still sit on an earlier fork's cursor.
	pub fn on_finalized(&self, number: u64, finalized: &ChainView) {
		let mut state = self.state.lock();
		if number < state.finalized {
			return;
		}
		state.finalized = number;
		state.live.retain(|_, block| block.number > number);
		for (source, wants) in &finalized.sources {
			if let Some(pool) = state.sources.get_mut(source) {
				for (id, stored) in &wants.channels {
					pool.prune_payloads(&id.sender_data_stream(self.us).1, stored.leaf_count());
				}
			}
		}
		let sources: Vec<ParaId> = state.sources.keys().copied().collect();
		for source in sources {
			let live = state
				.live_endpoints(source)
				.map(|(stream, end)| (stream, end.leaf_count()))
				.collect();
			let cursors = finalized.sources.get(&source).map(|wants| self.cursors(wants));
			if let Some(pool) = state.sources.get_mut(&source) {
				pool.retain_endpoints(&live, &cursors.unwrap_or_default());
				// A forgotten source's payloads served only the blocks built before.
				if pool.forgotten && live.is_empty() {
					pool.payloads.clear();
				}
			}
		}
	}

	/// The leaf count each stream of `wants` is consumed up to: a channel's stored frontier, a
	/// register's read cursor.
	fn cursors(&self, wants: &SourceWants) -> BTreeMap<StreamId, u64> {
		let channels = wants
			.channels
			.iter()
			.map(|(id, stored)| (id.sender_data_stream(self.us).1, stored.leaf_count()));
		let registers = wants
			.registers
			.iter()
			.map(|(id, cursor)| (id.peer_ack_stream(self.us).1, cursor.0));
		channels.chain(registers).collect()
	}

	/// Prefer the newest included root. Query the submission parent's window only for a source
	/// whose sealed consumption cannot be proved under that root.
	pub async fn assemble<Fut>(
		&self,
		records: &[ConsumptionRecord],
		newest: &BTreeMap<ParaId, StreamsRoot>,
		window: impl Fn(ParaId) -> Fut,
	) -> Result<LiftsBySource, String>
	where
		Fut: std::future::Future<Output = Result<Vec<StreamsRoot>, String>>,
	{
		let mut merged: BTreeMap<ParaId, SourceStreams> = BTreeMap::new();
		for record in records {
			for (source, streams) in &record.entries {
				let by_stream = merged.entry(*source).or_default();
				for (stream, interval) in streams {
					by_stream.entry(*stream).or_default().push(interval.clone());
				}
			}
		}
		let window = &window;
		let lifts =
			futures::future::try_join_all(merged.iter().map(|(source, streams)| async move {
				let prove = |pool: &SourcePool, root: &StreamsRoot| {
					streams
						.iter()
						.map(|(stream, intervals)| lift(pool, stream, &intervals.last()?.end, root))
						.collect::<Option<Vec<_>>>()
						.filter(|lifts| build_requires_entry(streams, lifts) == Ok(*root))
				};
				let preferred = newest.get(source);
				let no_lift = || format!("no lift for {source:?} under an included root");
				{
					let state = self.state.lock();
					let pool = state.sources.get(source).ok_or_else(no_lift)?;
					if let Some(lifts) = preferred.and_then(|root| prove(pool, root)) {
						return Ok((*source, lifts));
					}
					if !pool.roots.iter().any(|root| Some(root) != preferred) {
						return Err(no_lift());
					}
				}

				let eligible = window(*source).await?;
				let state = self.state.lock();
				let pool = state.sources.get(source).ok_or_else(no_lift)?;
				let lifts = pool
					.roots
					.iter()
					.rev()
					.filter(|root| eligible.contains(root))
					.find_map(|root| prove(pool, root))
					.ok_or_else(no_lift)?;
				Ok((*source, lifts))
			}))
			.await?;
		LiftsBySource::try_from(lifts.into_iter().collect::<BTreeMap<_, _>>())
			.map_err(|e| format!("{e:?}"))
	}

	#[cfg(test)]
	pub(crate) fn assemble_newest(
		&self,
		records: &[ConsumptionRecord],
		roots: &BTreeMap<ParaId, StreamsRoot>,
	) -> Result<LiftsBySource, String> {
		futures::executor::block_on(
			self.assemble(records, roots, |_| std::future::ready(Ok(Vec::new()))),
		)
	}

	/// Fetch and store the binding of `stream` at `endpoint` under `root`: a proofs-only request
	/// whose response must start from the endpoint.
	async fn fetch_binding(
		&self,
		source: ParaId,
		stream: StreamId,
		endpoint: &MmrFrontier,
		root: StreamsRoot,
	) -> bool {
		let count = endpoint.leaf_count();
		let Ok(response) = self.fetch_from_frontier(source, stream, root, endpoint, 0).await else {
			return false;
		};
		let mut state = self.state.lock();
		state
			.sources
			.entry(source)
			.or_default()
			.insert_binding(stream, count, root, response.lift);
		true
	}

	async fn fetch_head(
		&self,
		source: ParaId,
		stream: StreamId,
		root: StreamsRoot,
		pending: bool,
	) -> Result<(HeadRead, StreamProof), RequestError> {
		let head = fetch_head(
			&self.transport,
			source,
			stream,
			root,
			&self.metrics,
			FetchKind::Register { pending },
		)
		.await?;
		Ok((
			HeadRead { under: root, frontier: head.frontier, payload: head.payload.into_inner() },
			head.tree_proof,
		))
	}
}

/// How held channel payloads relate to the stream under a root.
enum Held {
	/// Another fork's: drop them.
	Stale,
	/// The stream's, but it ends within them at this leaf count, bound there.
	EndsWithin(u64, Binding),
	/// Nothing verified tells.
	Unknown,
}

fn buffer_full(count: u64, bytes: u64) -> bool {
	count >= MAX_BUFFERED_PAYLOADS as u64 || bytes >= MAX_BUFFERED_BYTES
}

/// Whether the pool holds `stream`'s payloads from `cursor` up to what the newest root commits,
/// or enough that fetching pauses.
fn covers(pool: &SourcePool, stream: &StreamId, cursor: u64) -> bool {
	let Some(reach) = pool.reach.get(stream) else { return false };
	let (count, bytes) = pool.buffered(stream, cursor);
	buffer_full(count, bytes) || cursor + count >= *reach
}

/// `frontier` with the leaves of `payloads` appended.
fn extended<'a>(
	frontier: &MmrFrontier,
	payloads: impl IntoIterator<Item = &'a Vec<u8>>,
) -> Option<MmrFrontier> {
	let mut frontier = frontier.clone();
	for payload in payloads {
		frontier.try_append(leaf_hash(payload)).ok()?;
	}
	Some(frontier)
}

fn ready_head<'a>(
	pool: &'a SourcePool,
	stream: StreamId,
	cursor: MessagePosition,
	root: &StreamsRoot,
) -> Option<&'a HeadRead> {
	let head = pool.heads.get(&stream)?;
	if head.frontier.leaf_count() < cursor.0 ||
		Register::decode_all(&mut &head.payload[..]).is_err()
	{
		return None;
	}
	let end = extended(&head.frontier, std::iter::once(&head.payload))?;
	lifts_to(pool, &stream, &end, root).then_some(head)
}

/// Check the actual budget-cut endpoint, including when cached payloads came from a sibling fork.
fn ready_prefix(
	pool: &SourcePool,
	stream: StreamId,
	stored: &MmrFrontier,
	root: &StreamsRoot,
	max_payloads: usize,
	max_bytes: u64,
) -> Option<(usize, u64)> {
	let start = stored.leaf_count();
	let mut bindings = pool.bindings_above(&stream, start, root).peekable();
	bindings.peek()?;
	let buffered_end = start + pool.contiguous_from(&stream, start).count() as u64;
	let (bound, _) = bindings.take_while(|(pos, _)| *pos <= buffered_end).last()?;
	let mut end = stored.clone();
	let mut bytes = 0;
	for payload in pool
		.contiguous_from(&stream, start)
		.take(max_payloads.min((bound - start) as usize))
	{
		let len = payload.len() as u64;
		if bytes + len > max_bytes {
			break;
		}
		end.try_append(leaf_hash(payload)).ok()?;
		bytes += len;
	}
	let count = (end.leaf_count() - start) as usize;
	(count > 0 && lifts_to(pool, &stream, &end, root)).then_some((count, bytes))
}

/// The lift of one stream's reads ending at `end` to `root`, from the pool's material. Only a
/// bundle's first block consumes, so the lift needs no advances.
fn lift(
	pool: &SourcePool,
	stream: &StreamId,
	end: &MmrFrontier,
	root: &StreamsRoot,
) -> Option<RequiresLift> {
	let binding = match pool.binding(stream, end.leaf_count(), root) {
		Some(binding) => binding.clone(),
		None => rebased_binding(pool, stream, end, root)?,
	};
	Some(RequiresLift {
		advances: Vec::new(),
		extension: binding.extension,
		tree_proof: binding.tree_proof,
	})
}

/// Whether the pool's material lifts `stream`'s endpoint `end` to `root`, as the PVF checks it. A
/// lift rebased over payloads of another fork of the source does not.
fn lifts_to(pool: &SourcePool, stream: &StreamId, end: &MmrFrontier, root: &StreamsRoot) -> bool {
	let Some(lift) = lift(pool, stream, end, root) else {
		return false;
	};
	let interval = Interval { start: end.root(), end: end.clone() };
	let streams = SourceStreams::from([(*stream, vec![interval])]);
	build_requires_entry(&streams, &[lift]) == Ok(*root)
}

/// The binding of `stream` at `end` under `root`, computed from a later one and the payloads in
/// between. `create_inherent` may admit only a prefix of a planned channel item, so a block can
/// end before the endpoint the node bound.
fn rebased_binding(
	pool: &SourcePool,
	stream: &StreamId,
	end: &MmrFrontier,
	root: &StreamsRoot,
) -> Option<Binding> {
	let count = end.leaf_count();
	pool.bindings_above(stream, count, root).find_map(|(later, binding)| {
		let wanted = usize::try_from(later - count).ok()?;
		let leaves: Vec<_> =
			pool.contiguous_from(stream, count).take(wanted).map(|p| leaf_hash(p)).collect();
		if leaves.len() != wanted {
			return None;
		}
		let extension = binding.extension.rebase(end, &leaves)?;
		Some(Binding { extension, tree_proof: binding.tree_proof.clone() })
	})
}
