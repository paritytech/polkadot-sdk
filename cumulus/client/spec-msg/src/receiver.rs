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
//! - [`Receiver::on_block`]: note a block's record and fetch the leaves for a read-context gap.
//! - [`Receiver::assemble`]: one lift per recorded stream, checked with `build_requires_entry`.

use crate::{
	fetch::{fetch_head, fetch_range, RequestError, Rotating, Transport},
	pool::{Binding, HeadRead, SourcePool},
	LOG_TARGET,
};
use codec::DecodeAll;
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{
	build_requires_entry, leaf_hash, mmr::SpecMerge, ConsumptionRecord, Interval, LiftsBySource,
	MessagePosition, MmrExtensionProof, MmrFrontier, MmrRoot, RequiresLift, SourceStreams,
	StreamId, StreamProof, StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::{
	ConsumedStreams, FetchError, InChannelId, LossyRead, MessagingInherentData, OutChannelId,
	RangeResponse, Register,
};
use futures::FutureExt;
use mmr_lib::{
	helper::{get_peaks, leaf_index_to_mmr_size},
	MMRStoreReadOps, MMRStoreWriteOps, MMR,
};
use parking_lot::Mutex;
use polkadot_core_primitives::Hash;
use std::{
	cell::RefCell,
	collections::{BTreeMap, BTreeSet, HashMap},
	fmt::Debug,
	hash::Hash as StdHash,
	sync::{
		atomic::{AtomicUsize, Ordering},
		Arc,
	},
	time::Duration,
};

/// Payload bytes asked for per channel fetch: what a server serves at most.
pub const FETCH_MAX_BYTES: u32 = crate::protocol::MAX_PAYLOAD_BYTES;

/// Payloads buffered per channel beyond its cursor before fetching pauses.
pub const MAX_BUFFERED_PAYLOADS: usize = 4096;

/// Payload bytes buffered per channel beyond its cursor before fetching pauses. A sender that
/// ignores our grant could otherwise send faster than the budget consumes and fill memory.
pub const MAX_BUFFERED_BYTES: u64 = 8 * 1024 * 1024;

/// How long building the inherent waits for a missing binding before it drops the item.
pub const INHERENT_FETCH_TIMEOUT: Duration = Duration::from_millis(500);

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
struct LiveBlock<H> {
	number: u64,
	parent: H,
	/// The block is not the first of its bundle: its candidate holds its parent.
	extends_bundle: bool,
	record: ConsumptionRecord,
}

struct State<H> {
	finalized: u64,
	sources: BTreeMap<ParaId, SourcePool>,
	live: HashMap<H, LiveBlock<H>>,
}

impl<H: Copy + Eq + StdHash> State<H> {
	/// The interval of the nearest live block at or above `from`, in `from`'s bundle, that touched
	/// `stream`. Only reads within a candidate are stitched.
	fn nearest(&self, mut from: H, source: &ParaId, stream: &StreamId) -> Option<&Interval> {
		for _ in 0..self.live.len() {
			let block = self.live.get(&from)?;
			let touched = block.record.entries.get(source).and_then(|streams| {
				streams
					.iter()
					.find(|(touched, _)| touched == stream)
					.map(|(_, interval)| interval)
			});
			if touched.is_some() || !block.extends_bundle {
				return touched;
			}
			from = block.parent;
		}
		None
	}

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

/// What a planned item puts in the inherent.
enum Item {
	Channel(InChannelId, Vec<Vec<u8>>),
	Register(OutChannelId, LossyRead),
}

/// One planned inherent item and the endpoint it creates.
struct Planned {
	source: ParaId,
	stream: StreamId,
	item: Item,
	endpoint: MmrFrontier,
	root: StreamsRoot,
}

/// A gap between two reads of a stream, and where its leaves come from.
pub(crate) struct Gap {
	source: ParaId,
	stream: StreamId,
	from: MmrFrontier,
	to_start: MmrRoot,
	to_count: u64,
	under: StreamsRoot,
}

/// The receiver side of chain `us`, fetching over `T`. `H` is the chain's block hash.
pub struct Receiver<H, T: ?Sized> {
	us: ParaId,
	budget: Budget,
	transport: Rotating<T>,
	state: Mutex<State<H>>,
	/// Where the next block starts handing out budget.
	rotation: AtomicUsize,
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
		}
	}

	/// The chain this receiver consumes for.
	pub fn para_id(&self) -> ParaId {
		self.us
	}

	pub(crate) fn live_sources(&self) -> BTreeSet<ParaId> {
		self.state
			.lock()
			.live
			.values()
			.flat_map(|block| block.record.entries.keys().copied())
			.collect()
	}

	/// The newest root seen for `source`.
	pub fn newest_root(&self, source: &ParaId) -> Option<StreamsRoot> {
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

	/// Whether the pool holds the advance of `source`'s `stream` from `from` to `to` leaves.
	#[cfg(test)]
	pub(crate) fn has_advance(
		&self,
		source: &ParaId,
		stream: StreamId,
		from: u64,
		to: u64,
	) -> bool {
		let state = self.state.lock();
		state.sources.get(source).is_some_and(|pool| {
			pool.advances.keys().any(|key| (key.0, key.1, key.2) == (stream, from, to))
		})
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

	/// `root` is `source`'s newest included root: fetch under it what `wants` names, and bind the
	/// live endpoints to it. Under a root already settled this does nothing; under one whose last
	/// round had a failed fetch, it fetches again.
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
			let Some((frontier, max_bytes)) = self.channel_start(source, &stream, stored) else {
				continue;
			};
			let mut start = frontier.leaf_count();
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
							start = cursor;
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
			match result {
				Ok(response) => {
					let end = start + response.payloads.len() as u64;
					let reach = match response.lift.extension.leaf_count {
						0 => end,
						count => count,
					};
					let mut state = self.state.lock();
					let pool = state.sources.entry(source).or_default();
					pool.insert_payloads(stream, start, response.payloads.into_inner());
					pool.reach.insert(stream, reach);
					pool.insert_binding(stream, end, root, response.lift);
				},
				Err(_) => settled = false,
			}
		}

		for id in wants.registers.keys() {
			let stream = id.peer_ack_stream(self.us).1;
			match self.fetch_head(source, stream, root).await {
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

	/// Where the next fetch of the channel `stream` starts: the frontier after the payloads the
	/// pool holds from the cursor, with the payload budget. While the buffer is full the budget is
	/// zero: the fetch only checks that the root's stream still runs through what the pool holds.
	fn channel_start(
		&self,
		source: ParaId,
		stream: &StreamId,
		stored: &MmrFrontier,
	) -> Option<(MmrFrontier, u32)> {
		let state = self.state.lock();
		let cursor = stored.leaf_count();
		let Some(pool) = state.sources.get(&source) else {
			return Some((stored.clone(), FETCH_MAX_BYTES));
		};
		let (count, bytes) = pool.buffered(stream, cursor);
		let max_bytes = if buffer_full(count, bytes) { 0 } else { FETCH_MAX_BYTES };
		Some((extended(stored, pool.contiguous_from(stream, cursor))?, max_bytes))
	}

	/// Fetch `stream` under `root` from `frontier`, with up to `max_bytes` of payloads.
	async fn fetch_from_frontier(
		&self,
		source: ParaId,
		stream: StreamId,
		root: StreamsRoot,
		frontier: &MmrFrontier,
		max_bytes: u32,
	) -> Result<RangeResponse, RequestError> {
		fetch_range(
			&self.transport,
			source,
			stream,
			root,
			MessagePosition(frontier.leaf_count()),
			max_bytes,
			Some(frontier),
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
		let Ok(head) = fetch_head(&self.transport, source, stream, root).await else {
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

	/// The messaging inherent for a block whose parent has `view`. `bundle` holds the records of
	/// the blocks before it in its bundle, oldest first.
	///
	/// The bundle's candidate needs, per source, one root that every stream's last endpoint in
	/// the bundle lifts to. A source's items are planned under its relay parent's included root,
	/// which may be newer than the one an earlier block of the bundle used, and that block may
	/// have been imported after the newer root's round bound the live endpoints. So the earlier
	/// endpoints are bound under the planned root as well, and a source whose earlier endpoints
	/// stay unbound gets no item in this block.
	pub async fn inherent_data(
		&self,
		view: &ChainView,
		eligible: &BTreeMap<ParaId, StreamsRoot>,
		bundle: &[ConsumptionRecord],
	) -> MessagingInherentData {
		let bundle = last_endpoints(bundle);
		let planned = self.plan(view, eligible, &bundle);
		let roots: BTreeMap<ParaId, StreamsRoot> =
			planned.iter().map(|p| (p.source, p.root)).collect();
		let earlier: Vec<_> = bundle
			.into_iter()
			.filter_map(|((source, stream), end)| Some((source, stream, end, *roots.get(&source)?)))
			.collect();
		// A binding at the endpoint, or a later one to rebase from over the pooled payloads: an
		// item the budget cuts short of what the pool holds needs no fetch.
		let liftable =
			|source: &ParaId, stream: &StreamId, end: &MmrFrontier, root: &StreamsRoot| {
				let state = self.state.lock();
				state.sources.get(source).is_some_and(|pool| lifts_to(pool, stream, end, root))
			};
		let bound = |p: &Planned| liftable(&p.source, &p.stream, &p.endpoint, &p.root);
		// Fetch every missing binding at once, under one deadline: authoring waits at most
		// `INHERENT_FETCH_TIMEOUT`, however many items there are and whatever their peers do.
		{
			let missing: Vec<_> = planned
				.iter()
				.filter(|p| !bound(p))
				.map(|p| (p.source, p.stream, p.endpoint.clone(), p.root))
				.chain(
					earlier
						.iter()
						.filter(|(source, stream, end, root)| !liftable(source, stream, end, root))
						.cloned(),
				)
				.collect();
			if !missing.is_empty() {
				let fetches = missing.iter().map(|(source, stream, endpoint, root)| {
					self.fetch_binding(*source, *stream, endpoint, *root)
				});
				futures::select! {
					_ = futures::future::join_all(fetches).fuse() => {},
					_ = futures_timer::Delay::new(INHERENT_FETCH_TIMEOUT).fuse() => {},
				}
			}
		}
		let stuck: std::collections::BTreeSet<ParaId> = earlier
			.iter()
			.filter(|(source, stream, end, root)| !liftable(source, stream, end, root))
			.map(|(source, stream, end, _)| {
				log::debug!(
					target: LOG_TARGET,
					"Not consuming from {source:?}: the bundle's {stream:?} at {} does not lift to \
					 its newest root",
					end.leaf_count(),
				);
				*source
			})
			.collect();
		let planned = planned.into_iter().filter(|p| !stuck.contains(&p.source));
		let mut data = MessagingInherentData::default();
		for p in planned {
			if !bound(&p) {
				log::debug!(
					target: LOG_TARGET,
					"Not consuming {:?} of {:?}: no lift material at {}",
					p.stream,
					p.source,
					p.endpoint.leaf_count(),
				);
				continue;
			}
			match p.item {
				Item::Channel(id, payloads) => {
					data.channels.insert(id, payloads);
				},
				Item::Register(id, read) => {
					data.registers.insert(id, read);
				},
			}
		}
		if !data.is_empty() {
			log::debug!(target: LOG_TARGET, "Messaging inherent: {} streams", data.len());
		}
		data
	}

	/// Choose the items within the budget, from what the pool holds under each source's selected
	/// root, in the runtime's trim order: registers up to half the stream slots, then channels,
	/// then the remaining registers. Both lists start from a position that rotates each block, so
	/// no source's backlog takes every block. A register the bundle read already (`bundle` holds
	/// its streams) is not offered: `create_inherent` reads one once per bundle.
	fn plan(
		&self,
		view: &ChainView,
		eligible: &BTreeMap<ParaId, StreamsRoot>,
		bundle: &BTreeMap<(ParaId, StreamId), MmrFrontier>,
	) -> Vec<Planned> {
		let Budget { max_streams, max_reads, max_payloads, max_bytes } = self.budget;
		let (mut streams, mut payloads, mut bytes) = (0u32, 0u32, 0u64);
		let mut planned = Vec::new();
		let rotation = self.rotation.fetch_add(1, Ordering::Relaxed);
		let state = self.state.lock();
		let selected = |source: &ParaId| Some((state.sources.get(source)?, *eligible.get(source)?));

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
			if bundle.contains_key(&(*source, stream)) {
				continue;
			}
			let Some((pool, root)) = selected(source) else { continue };
			let Some(head) = pool.heads.get(&stream) else { continue };
			// The pallet rejects the block on a head at or below the applied one, and on an
			// undecodable register.
			if head.frontier.leaf_count() < cursor.0 ||
				Register::decode_all(&mut &head.payload[..]).is_err()
			{
				continue;
			}
			let Some(endpoint) = extended(&head.frontier, std::iter::once(&head.payload)) else {
				continue;
			};
			ready.push(Planned {
				source: *source,
				stream,
				item: Item::Register(
					*id,
					LossyRead {
						frontier: head.frontier.clone(),
						payloads: vec![head.payload.clone()],
					},
				),
				endpoint,
				root,
			});
		}
		let mut deferred = ready.split_off(ready.len().min(max_streams as usize / 2));
		streams += ready.len() as u32;
		planned.extend(ready);

		let channels: Vec<_> = view
			.sources
			.iter()
			.flat_map(|(source, wants)| {
				wants.channels.iter().map(move |(id, stored)| (*source, *id, stored))
			})
			.collect();
		let (first, rest) = channels.split_at(rotation % channels.len().max(1));
		for (source, id, stored) in rest.iter().chain(first) {
			if streams >= max_streams {
				break;
			}
			let Some((pool, root)) = selected(source) else { continue };
			let stream = id.sender_data_stream(self.us).1;
			let reach = if pool.newest_root() == Some(root) {
				pool.reach.get(&stream).copied()
			} else {
				pool.bindings_above(&stream, stored.leaf_count(), &root)
					.next()
					.map(|(count, binding)| count.max(binding.extension.leaf_count))
			};
			let reach = reach.map_or(usize::MAX, |reach| {
				usize::try_from(reach.saturating_sub(stored.leaf_count())).unwrap_or(usize::MAX)
			});
			let mut taken = Vec::new();
			for payload in pool.contiguous_from(&stream, stored.leaf_count()).take(reach) {
				let len = payload.len() as u64;
				if payloads >= max_payloads || bytes + len > max_bytes {
					break;
				}
				payloads += 1;
				bytes += len;
				taken.push(payload.clone());
			}
			if taken.is_empty() {
				continue;
			}
			let Some(endpoint) = extended(stored, taken.iter()) else { continue };
			streams += 1;
			planned.push(Planned {
				source: *source,
				stream,
				item: Item::Channel(*id, taken),
				endpoint,
				root,
			});
		}

		deferred.truncate(max_streams.saturating_sub(streams) as usize);
		planned.extend(deferred);
		planned
	}

	/// Note an imported block's consumption record, and fetch the leaves its reads skipped since
	/// an earlier read in its bundle. `extends_bundle`: the block is not the first of its bundle.
	pub async fn on_block(
		&self,
		hash: H,
		parent: H,
		number: u64,
		extends_bundle: bool,
		record: ConsumptionRecord,
	) {
		let gaps = self.note_block(hash, parent, number, extends_bundle, record);
		self.fetch_gaps(gaps).await;
	}

	/// Note an imported block's consumption record; return the gaps its reads skipped since an
	/// earlier read in its bundle, for [`Self::fetch_gaps`]. Reads in different candidates are
	/// never stitched, so no gap spans a bundle boundary.
	pub(crate) fn note_block(
		&self,
		hash: H,
		parent: H,
		number: u64,
		extends_bundle: bool,
		record: ConsumptionRecord,
	) -> Vec<Gap> {
		let mut state = self.state.lock();
		if number <= state.finalized {
			return Vec::new();
		}
		let mut gaps = Vec::new();
		for (source, streams) in record.entries.iter().filter(|_| extends_bundle) {
			for (stream, interval) in streams {
				let Some(previous) = state.nearest(parent, source, stream) else { continue };
				if interval.start == previous.end.root() {
					continue;
				}
				let from = previous.end.clone();
				let to_count = interval.end.leaf_count();
				let Some(pool) = state.sources.get(source) else { continue };
				if pool.advances.contains_key(&(
					*stream,
					from.leaf_count(),
					to_count,
					interval.start.0,
				)) {
					continue;
				}
				// Only a read context the pool fetched has a root to fetch the leaves under.
				let Some(under) = pool.read_under.get(&(*stream, to_count)).copied() else {
					continue;
				};
				gaps.push(Gap {
					source: *source,
					stream: *stream,
					from,
					to_start: interval.start,
					to_count,
					under,
				});
			}
		}
		state.live.insert(hash, LiveBlock { number, parent, extends_bundle, record });
		gaps
	}

	/// Fetch the leaves of `gaps` and keep the advances over them.
	pub(crate) async fn fetch_gaps(&self, gaps: Vec<Gap>) {
		for gap in gaps {
			let key = (gap.stream, gap.from.leaf_count(), gap.to_count, gap.to_start.0);
			let source = gap.source;
			if let Some(extension) = self.fetch_skip_proof(gap).await {
				let mut state = self.state.lock();
				let pool = state.sources.entry(source).or_default();
				pool.advances.insert(key, extension);
			}
		}
	}

	/// The extension from where the previous read ended to the start of the next read, built from
	/// the leaves between them.
	async fn fetch_skip_proof(&self, gap: Gap) -> Option<MmrExtensionProof> {
		let Gap { source, stream, from, to_start, to_count, under } = gap;
		// The next read's own leaf is not part of the gap.
		let read_position = to_count.checked_sub(1)?;
		let mut frontier = from.clone();
		let mut leaves = Vec::new();
		while frontier.leaf_count() < read_position {
			let response = self
				.fetch_from_frontier(source, stream, under, &frontier, FETCH_MAX_BYTES)
				.await
				.ok()?;
			let wanted = (read_position - frontier.leaf_count()) as usize;
			let payloads = &response.payloads[..response.payloads.len().min(wanted)];
			if payloads.is_empty() {
				return None;
			}
			for payload in payloads {
				let leaf = leaf_hash(payload);
				frontier.try_append(leaf).ok()?;
				leaves.push(leaf);
			}
		}
		if frontier.root() != to_start {
			return None;
		}
		skip_proof(&from, &leaves)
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
				.map(|(stream, end)| ((stream, end.leaf_count()), end.clone()))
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
						.map(|(stream, intervals)| lift(pool, stream, intervals, root))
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
	) -> Result<(HeadRead, StreamProof), RequestError> {
		let head = fetch_head(&self.transport, source, stream, root).await?;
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

/// The last endpoint of each stream in `records`, a bundle's in order, by source.
fn last_endpoints(records: &[ConsumptionRecord]) -> BTreeMap<(ParaId, StreamId), MmrFrontier> {
	records
		.iter()
		.flat_map(|record| &record.entries)
		.flat_map(|(source, streams)| {
			streams
				.iter()
				.map(move |(stream, interval)| ((*source, *stream), interval.end.clone()))
		})
		.collect()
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

/// MMR nodes held in memory for [`skip_proof`].
#[derive(Default)]
struct Nodes(RefCell<BTreeMap<u64, Hash>>);

impl MMRStoreReadOps<Hash> for &Nodes {
	fn get_elem(&self, pos: u64) -> mmr_lib::Result<Option<Hash>> {
		Ok(self.0.borrow().get(&pos).copied())
	}
}

impl MMRStoreWriteOps<Hash> for &Nodes {
	fn append(&mut self, pos: u64, elems: Vec<Hash>) -> mmr_lib::Result<()> {
		let mut nodes = self.0.borrow_mut();
		for (i, elem) in elems.into_iter().enumerate() {
			nodes.insert(pos + i as u64, elem);
		}
		Ok(())
	}
}

fn mmr_size(leaf_count: u64) -> u64 {
	if leaf_count == 0 {
		0
	} else {
		leaf_index_to_mmr_size(leaf_count - 1)
	}
}

/// The extension from `from` to the stream after `leaves` are appended, built from `from`'s peaks
/// and the leaves alone.
pub(crate) fn skip_proof(from: &MmrFrontier, leaves: &[Hash]) -> Option<MmrExtensionProof> {
	let to = from.leaf_count() + leaves.len() as u64;
	if leaves.is_empty() {
		return None;
	}
	if from.leaf_count() == 0 {
		let mut frontier = from.clone();
		for leaf in leaves {
			frontier.try_append(*leaf).ok()?;
		}
		return Some(MmrExtensionProof {
			leaf_count: to,
			connecting_nodes: frontier.peaks().to_vec().try_into().ok()?,
		});
	}
	let nodes = Nodes::default();
	let old_size = mmr_size(from.leaf_count());
	nodes
		.0
		.borrow_mut()
		.extend(get_peaks(old_size).into_iter().zip(from.peaks().iter().copied()));
	let mut mmr = MMR::<Hash, SpecMerge, _>::new(old_size, &nodes);
	for leaf in leaves {
		mmr.push(*leaf).ok()?;
	}
	mmr.commit().ok()?;
	let proof = MMR::<Hash, SpecMerge, _>::new(mmr_size(to), &nodes)
		.gen_ancestry_proof(old_size)
		.ok()?;
	Some(MmrExtensionProof {
		leaf_count: to,
		connecting_nodes: proof
			.prev_peaks_proof
			.proof_items()
			.iter()
			.map(|(_, hash)| *hash)
			.collect::<Vec<_>>()
			.try_into()
			.ok()?,
	})
}

/// The lift of one stream's `intervals` to `root`, from the pool's material.
fn lift(
	pool: &SourcePool,
	stream: &StreamId,
	intervals: &[Interval],
	root: &StreamsRoot,
) -> Option<RequiresLift> {
	let advances = intervals
		.windows(2)
		.filter(|pair| pair[1].start != pair[0].end.root())
		.map(|pair| {
			let key =
				(*stream, pair[0].end.leaf_count(), pair[1].end.leaf_count(), pair[1].start.0);
			pool.advances.get(&key).cloned()
		})
		.collect::<Option<Vec<_>>>()?;
	let end = &intervals.last()?.end;
	let binding = match pool.binding(stream, end.leaf_count(), root) {
		Some(binding) => binding.clone(),
		None => rebased_binding(pool, stream, end, root)?,
	};
	Some(RequiresLift { advances, extension: binding.extension, tree_proof: binding.tree_proof })
}

/// Whether the pool's material lifts `stream`'s endpoint `end` to `root`, as the PVF checks it. A
/// lift rebased over payloads of another fork of the source does not.
fn lifts_to(pool: &SourcePool, stream: &StreamId, end: &MmrFrontier, root: &StreamsRoot) -> bool {
	let interval = Interval { start: end.root(), end: end.clone() };
	let Some(lift) = lift(pool, stream, std::slice::from_ref(&interval), root) else {
		return false;
	};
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
