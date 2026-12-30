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

//! The inclusion-tier receiver.
//!
//! - [`Receiver::on_root`] fetches channel data and `Ack` heads under the newest included root.
//! - `Receiver::author_with_window` offers only locally provable items within the [`Budget`].
//! - [`Receiver::assemble`] checks each source's lifts with `build_requires_entry`.
//! - `Receiver::fetch_missing_lifts` proves an already built block again after its lifts left the
//!   cache.

use crate::{
	fetch::{fetch_head, fetch_lift, fetch_range, RequestError, Rotating, Transport},
	metrics::{FetchKind, Metrics},
	pool::{Binding, HeadRead, SourcePool},
	LOG_TARGET,
};
use codec::DecodeAll;
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{
	build_requires_entry, leaf_hash, ConsumptionRecord, Interval, LiftsBySource, MessagePosition,
	MmrFrontier, RequiresLift, SourceStreams, StreamId, StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::{
	ConsumedStreams, FetchError, InChannelId, LossyRead, MessagingInherentData, OutChannelId,
	RangeResponse, Register,
};
use futures::{pin_mut, select_biased, stream::FuturesUnordered, Future, FutureExt, StreamExt};
use parking_lot::Mutex;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::{
		atomic::{AtomicUsize, Ordering},
		Arc,
	},
};

/// Payload bytes asked for per channel fetch: what a server serves at most.
pub const FETCH_MAX_BYTES: u32 = crate::protocol::MAX_PAYLOAD_BYTES;

/// Payloads buffered per channel beyond its cursor before fetching pauses.
pub const MAX_BUFFERED_PAYLOADS: usize = 4096;

/// Limit buffered bytes per channel when fetching outpaces consumption.
pub const MAX_BUFFERED_BYTES: u64 = 8 * 1024 * 1024;

/// Limits what the collator offers per block. The runtime trims the offer to its own limits.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
	/// Streams touched per block: channel items and register reads.
	pub max_streams: u32,
	/// Payloads per channel item. The runtime admits a few per item, so a limit shared by the
	/// channels would let one backlog crowd out the rest.
	pub max_payloads: u32,
	/// Payload bytes per channel item.
	pub max_bytes: u64,
}

impl Default for Budget {
	fn default() -> Self {
		Self { max_streams: 16, max_payloads: 256, max_bytes: 256 * 1024 }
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

struct State {
	sources: BTreeMap<ParaId, SourcePool>,
}

/// The receiver side of chain `us`, fetching over `T`.
pub struct Receiver<T: ?Sized> {
	us: ParaId,
	budget: Budget,
	transport: Rotating<T>,
	state: Mutex<State>,
	/// Where the next block starts handing out budget.
	rotation: AtomicUsize,
	metrics: Metrics,
}

impl<T> Receiver<T>
where
	T: Transport + ?Sized,
{
	/// A receiver with an empty pool.
	pub fn new(us: ParaId, budget: Budget, transport: Arc<T>) -> Self {
		Self {
			us,
			budget,
			transport: Rotating::new(transport),
			state: Mutex::new(State { sources: BTreeMap::new() }),
			rotation: AtomicUsize::new(0),
			metrics: Metrics::default(),
		}
	}

	/// Record fetch outcomes in the node's shared metrics registry.
	pub fn with_metrics(mut self, metrics: Metrics) -> Self {
		self.metrics = metrics;
		self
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

	/// A settled root covers the current watches.
	pub fn is_settled(&self, source: &ParaId, root: &StreamsRoot, wants: &SourceWants) -> bool {
		let state = self.state.lock();
		let Some(pool) = state.sources.get(source) else { return false };
		!pool.forgotten &&
			pool.newest_root().as_ref() == Some(root) &&
			wants.registers.keys().all(|id| {
				let stream = id.peer_ack_stream(self.us).1;
				pool.heads.get(&stream).is_some_and(|by_root| by_root.contains_key(&root.0))
			}) && wants
			.channels
			.iter()
			.all(|(id, stored)| covers(pool, id.sender_data_stream(self.us).1, stored, root))
	}

	/// Fetch under `source`'s newest included root what `wants` names. Does nothing if
	/// `is_settled` already holds.
	pub async fn on_root(&self, source: ParaId, root: StreamsRoot, wants: &SourceWants) {
		if self.is_settled(&source, &root, wants) {
			return;
		}
		self.transport.next_round(source);
		let cached = self.state.lock().sources.entry(source).or_default().push_root(root);
		log::debug!(target: LOG_TARGET, "New root {root:?} of {source:?}: fetching");
		let started = std::time::Instant::now();

		for (id, stored) in &wants.channels {
			let stream = id.sender_data_stream(self.us).1;
			let cursor = stored.leaf_count();
			let Some((frontier, mut buffered_bytes)) =
				self.channel_start(source, &stream, stored, cached.then_some(root))
			else {
				continue;
			};
			let start = frontier.leaf_count();
			let max_bytes =
				if buffer_full(start - cursor, buffered_bytes) { 0 } else { FETCH_MAX_BYTES };
			let mut result =
				self.fetch_from_frontier(source, stream, root, &frontier, max_bytes).await;
			let diverged = matches!(result, Err(RequestError::Diverged));
			let beyond = matches!(&result, Err(RequestError::Unserved { refusals })
				if refusals.iter().any(|(_, refusal)| *refusal == FetchError::BeyondHead));
			// Held payloads may be another fork's, or run past an older root's head: fetch again
			// from the cursor.
			if start > cursor && (diverged || beyond) {
				log::debug!(
					target: LOG_TARGET,
					"{stream:?} of {source:?} under {root:?} does not run through the held \
					 payloads from {cursor}: fetching it again",
				);
				result =
					self.fetch_from_frontier(source, stream, root, stored, FETCH_MAX_BYTES).await;
				// Insertion replaces the tail. Only proven divergence can discard it on failure.
				if result.is_ok() {
					buffered_bytes = 0;
				} else if diverged {
					self.state
						.lock()
						.sources
						.entry(source)
						.or_default()
						.drop_payloads_from(&stream, cursor);
				}
			}
			while let Ok(response) = result {
				let start = response.frontier.leaf_count();
				let end = start + response.payloads.len() as u64;
				let reach = response.lift.extension.leaf_count;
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
					pool.reach.insert(stream, cursor..reach);
					pool.insert_binding(stream, end, root, response.lift);
				}
				let Some(next) = next else { break };
				result =
					self.fetch_from_frontier(source, stream, root, &next, FETCH_MAX_BYTES).await;
			}
		}

		for (id, cursor) in &wants.registers {
			let stream = id.peer_ack_stream(self.us).1;
			let kind = FetchKind::Register { pending: cursor.0 == 0 };
			if let Ok(head) =
				fetch_head(&self.transport, source, stream, root, &self.metrics, kind).await
			{
				let mut state = self.state.lock();
				state.sources.entry(source).or_default().insert_head(stream, root, head);
			}
		}

		log::debug!(
			target: LOG_TARGET,
			"Root {root:?} of {source:?}: fetch {} in {:?}",
			if self.is_settled(&source, &root, wants) { "settled" } else { "incomplete" },
			started.elapsed(),
		);
	}

	/// Skip a returning root only if the buffered payloads still prove its full channel head.
	fn channel_start(
		&self,
		source: ParaId,
		stream: &StreamId,
		stored: &MmrFrontier,
		cached: Option<StreamsRoot>,
	) -> Option<(MmrFrontier, u64)> {
		let mut state = self.state.lock();
		let cursor = stored.leaf_count();
		let Some(pool) = state.sources.get_mut(&source) else {
			return Some((stored.clone(), 0));
		};
		pool.trim_consumed(stream, cursor);
		let head = cached.and_then(|root| {
			pool.bindings_above(stream, cursor, &root)
				.find_map(|(at, b)| (at == b.extension.leaf_count).then_some((root, at)))
		});
		let mut frontier = stored.clone();
		let mut bytes = 0;
		let mut held = pool.contiguous_from(stream, cursor);
		for payload in held.by_ref() {
			frontier.try_append(leaf_hash(payload)).ok()?;
			bytes += payload.len() as u64;
			if let Some((root, end)) = head {
				if frontier.leaf_count() == end && lifts_to(pool, stream, &frontier, &root) {
					drop(held);
					pool.reach.insert(*stream, cursor..end);
					return None;
				}
			}
		}
		Some((frontier, bytes))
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

	/// The offer under exactly `eligible`, without the window fallback.
	#[cfg(test)]
	pub(crate) fn inherent_data(
		&self,
		view: &ChainView,
		eligible: &BTreeMap<ParaId, StreamsRoot>,
	) -> MessagingInherentData {
		let rotation = self.rotation.fetch_add(1, Ordering::Relaxed);
		self.plan_locked(&mut self.state.lock(), view, eligible, rotation)
	}

	fn plan_locked(
		&self,
		state: &mut State,
		view: &ChainView,
		roots: &BTreeMap<ParaId, StreamsRoot>,
		rotation: usize,
	) -> MessagingInherentData {
		let Budget { max_streams, max_payloads, max_bytes } = self.budget;
		let max_streams = max_streams as usize;
		let mut data = MessagingInherentData::default();
		let source = |id| Some((state.sources.get(&id)?, roots.get(&id)?));
		// Match the runtime's trim order: registers get half the slots first, then channels,
		// then any registers that still fit. Rotate within each list between blocks.
		let registers: Vec<_> = view.sources.values().flat_map(|w| &w.registers).collect();
		let ready: Vec<_> = rotated(&registers, rotation)
			.filter_map(|&(id, cursor)| {
				let (src, stream) = id.peer_ack_stream(self.us);
				let (pool, root) = source(src)?;
				let head = ready_head(pool, stream, *cursor, root)?;
				Some((
					*id,
					LossyRead { frontier: head.frontier.clone(), payload: head.payload.clone() },
				))
			})
			.take(max_streams)
			.collect();
		let reserved = ready.len().min(max_streams / 2);
		let mut slots = max_streams - reserved;

		let channels: Vec<_> = view.sources.values().flat_map(|w| &w.channels).collect();
		for &(id, stored) in rotated(&channels, rotation) {
			if slots == 0 {
				break;
			}
			let (src, stream) = id.sender_data_stream(self.us);
			let (Some(pool), Some(root)) = (state.sources.get_mut(&src), roots.get(&src)) else {
				continue;
			};
			if let Some(count) =
				ready_prefix(pool, stream, stored, root, max_payloads as usize, max_bytes)
			{
				let start = stored.leaf_count();
				let payloads = pool.contiguous_from(&stream, start).take(count).cloned().collect();
				pool.keep_leaves(stream, *root, start..start + count as u64);
				slots -= 1;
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
				wants.registers.iter().any(|(id, cursor)| {
					ready_head(pool, id.peer_ack_stream(self.us).1, *cursor, root).is_some()
				}) || wants.channels.iter().any(|(id, stored)| {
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
			let mut state = self.state.lock();
			let preferred = self.plan_locked(&mut state, view, &roots, rotation);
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
		let mut state = self.state.lock();
		for (source, result) in windows {
			let (Ok(eligible), Some(pool)) = (result, state.sources.get(&source)) else { continue };
			let newest = roots[&source];
			let order =
				std::iter::once(&newest).chain(eligible.iter().rev().filter(|r| **r != newest));
			if let Some(root) = self.ready_root(&view.sources[&source], pool, order) {
				roots.insert(source, root);
			}
		}
		self.plan_locked(&mut state, view, &roots, rotation)
	}

	/// Drop the material that blocks built on `finalized`, the view at the finalized block, can no
	/// longer use. Payloads from the cursors there on stay, up to the buffer limit, since the best
	/// chain may still sit on an earlier fork's cursor.
	pub fn on_finalized(&self, finalized: &ChainView) {
		let mut state = self.state.lock();
		for (source, pool) in state.sources.iter_mut() {
			let wants = finalized.sources.get(source);
			for (id, stored) in wants.iter().flat_map(|wants| &wants.channels) {
				pool.prune_payloads(&id.sender_data_stream(self.us).1, stored.leaf_count());
			}
			pool.retain_endpoints(&wants.map(|wants| self.cursors(wants)).unwrap_or_default());
			// A forgotten source's payloads served only the blocks built before.
			if pool.forgotten {
				pool.payloads.clear();
				pool.leaves.clear();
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
	/// whose consumption cannot be proved under that root.
	pub async fn assemble<Fut>(
		&self,
		records: &[ConsumptionRecord],
		newest: &BTreeMap<ParaId, StreamsRoot>,
		window: impl Fn(ParaId) -> Fut,
	) -> Result<LiftsBySource, String>
	where
		Fut: std::future::Future<Output = Result<Vec<StreamsRoot>, String>>,
	{
		self.assemble_with_fetched(records, newest, window, &BTreeMap::new()).await
	}

	pub(crate) async fn assemble_with_fetched<Fut>(
		&self,
		records: &[ConsumptionRecord],
		newest: &BTreeMap<ParaId, StreamsRoot>,
		window: impl Fn(ParaId) -> Fut,
		fetched: &BTreeMap<ParaId, SourcePool>,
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
				let prove = |pool: Option<&SourcePool>, root: &StreamsRoot| {
					streams
						.iter()
						.map(|(stream, intervals)| {
							let end = &intervals.last()?.end;
							fetched
								.get(source)
								.and_then(|p| lift(p, stream, end, root))
								.or_else(|| lift(pool?, stream, end, root))
						})
						.collect::<Option<Vec<_>>>()
						.filter(|lifts| build_requires_entry(streams, lifts) == Ok(*root))
				};
				let preferred = newest.get(source);
				let no_lift = || format!("no lift for {source:?} under an included root");
				{
					let state = self.state.lock();
					let pool = state.sources.get(source);
					if let Some(lifts) = preferred.and_then(|root| prove(pool, root)) {
						return Ok((*source, lifts));
					}
					let pool = pool.ok_or_else(no_lift)?;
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
					.find_map(|root| prove(Some(pool), root))
					.ok_or_else(no_lift)?;
				Ok((*source, lifts))
			}))
			.await?;
		LiftsBySource::try_from(lifts.into_iter().collect::<BTreeMap<_, _>>())
			.map_err(|e| format!("{e:?}"))
	}

	/// Request, without payloads, the lifts of `records` that the pool cannot prove under `roots`.
	/// Keep them local to the submission: its roots may never enter the receiver's cache.
	pub(crate) async fn fetch_missing_lifts(
		&self,
		records: &[ConsumptionRecord],
		roots: &BTreeMap<ParaId, StreamsRoot>,
		deadline: impl Future<Output = ()>,
	) -> BTreeMap<ParaId, SourcePool> {
		let mut requests = FuturesUnordered::new();
		{
			let state = self.state.lock();
			for (source, streams) in records.iter().flat_map(|record| &record.entries) {
				let Some(root) = roots.get(source) else { continue };
				let pool = state.sources.get(source);
				for (stream, Interval { end, .. }) in streams {
					if pool.is_some_and(|pool| lifts_to(pool, stream, end, root)) {
						continue;
					}
					requests.push(async move {
						let lift = fetch_lift(
							&self.transport,
							*source,
							*stream,
							*root,
							end,
							&self.metrics,
						)
						.await;
						(*source, *root, *stream, end.leaf_count(), lift)
					});
				}
			}
		}
		let deadline = deadline.fuse();
		pin_mut!(deadline);
		let mut fetched = BTreeMap::<ParaId, SourcePool>::new();
		loop {
			// Replies first: the task may get here past the deadline with replies waiting.
			let reply = select_biased! {
				reply = requests.next() => reply,
				_ = deadline => None,
			};
			let Some((source, root, stream, count, lift)) = reply else { break };
			if let Some(lift) = lift {
				let pool = fetched.entry(source).or_default();
				pool.insert_binding(stream, count, root, lift);
			}
		}
		fetched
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
}

fn rotated<T>(items: &[T], offset: usize) -> impl Iterator<Item = &T> {
	let (first, rest) = items.split_at(offset % items.len().max(1));
	rest.iter().chain(first)
}

pub(crate) fn buffer_full(count: u64, bytes: u64) -> bool {
	count >= MAX_BUFFERED_PAYLOADS as u64 || bytes >= MAX_BUFFERED_BYTES
}

/// Whether the channel has reached the committed head or filled its buffer.
fn covers(pool: &SourcePool, stream: StreamId, stored: &MmrFrontier, root: &StreamsRoot) -> bool {
	let Some(reach) = pool.reach.get(&stream) else { return false };
	let cursor = stored.leaf_count();
	let (count, bytes) = pool.buffered(&stream, cursor);
	if !buffer_full(count, bytes) && cursor + count < reach.end {
		return false;
	}
	// A rollback can expose payloads from a sender fork the last fetch did not check.
	cursor >= reach.start ||
		ready_prefix(pool, stream, stored, root, count as usize, bytes).is_some()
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
	let head = pool.heads.get(&stream)?.get(&root.0)?;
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
) -> Option<usize> {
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
	(count > 0 && lifts_to(pool, &stream, &end, root)).then_some(count)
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

/// The binding of `stream` at `end` under `root`, computed from a later one and the leaves in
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
		let leaves: Vec<_> =
			(count..later).map(|at| pool.leaf(stream, at, root)).collect::<Option<_>>()?;
		let extension = binding.extension.rebase(end, &leaves)?;
		Some(Binding { extension, tree_proof: binding.tree_proof.clone() })
	})
}
