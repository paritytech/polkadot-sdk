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

//! The receiver caches verified channel payloads, `Ack` heads and lift proofs per source.

use crate::receiver::buffer_full;
use cumulus_primitives_spec_messaging::{
	leaf_hash, MmrExtensionProof, MmrFrontier, StreamId, StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::HeadResponse;
pub use cumulus_primitives_spec_messaging_protocol::Lift as Binding;
use polkadot_core_primitives::Hash;
use std::{
	collections::{BTreeMap, BTreeSet, VecDeque},
	ops::{Bound, Range},
};

/// Source roots kept per source, newest last. Lifts target the newest root the material covers.
/// An older root can still prove a block's consumption while its lift remains cached and the root
/// remains in the relay window.
pub const ROOTS_KEPT: usize = 8;

/// A verified head read of an `Ack` stream: what one register read carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadRead {
	/// The stream just before the head leaf; its leaf count is the head's position.
	pub frontier: MmrFrontier,
	/// The head payload: an encoded `Register`.
	pub payload: Vec<u8>,
}

impl HeadRead {
	/// The leaf count of the read's context: the head included.
	pub fn end_count(&self) -> u64 {
		self.frontier.leaf_count() + 1
	}
}

/// One source's verified material.
#[derive(Default, Debug)]
pub struct SourcePool {
	/// Roots material was fetched under, newest last.
	pub(crate) roots: VecDeque<StreamsRoot>,
	/// Channel payloads, by stream and position.
	pub(crate) payloads: BTreeMap<StreamId, BTreeMap<u64, Vec<u8>>>,
	/// Head reads by `Ack` stream and root hash. A block can use an older root than the newest.
	pub(crate) heads: BTreeMap<StreamId, BTreeMap<Hash, HeadRead>>,
	/// Leaf hashes of the offered payloads by channel stream, root hash and position. A block the
	/// runtime cut still lifts under its root after another fork replaced the payloads.
	pub(crate) leaves: BTreeMap<StreamId, BTreeMap<Hash, BTreeMap<u64, Hash>>>,
	/// Bindings by `(stream, leaf count)` and root hash.
	pub(crate) bindings: BTreeMap<(StreamId, u64), BTreeMap<Hash, Binding>>,
	/// Per channel, the receiver cursor at fetch time through to the newest root's leaf count.
	pub(crate) reach: BTreeMap<StreamId, Range<u64>>,
	/// The relay chain has no root for the source: nothing new is planned from it. Its roots,
	/// bindings and payloads stay, for blocks already built: a cut one lifts by rebasing over the
	/// payloads.
	pub(crate) forgotten: bool,
}

impl SourcePool {
	/// Stop feeding new consumption from this source.
	pub fn forget(&mut self) {
		self.heads.clear();
		self.reach.clear();
		self.forgotten = true;
	}

	pub fn newest_root(&self) -> Option<StreamsRoot> {
		self.roots.back().copied()
	}

	/// Make `root` the newest and report whether it was already cached.
	pub fn push_root(&mut self, root: StreamsRoot) -> bool {
		self.forgotten = false;
		if self.newest_root() == Some(root) {
			return true;
		}
		let previous = self.roots.iter().position(|r| *r == root);
		if let Some(index) = previous {
			self.roots.remove(index);
		}
		self.roots.push_back(root);
		self.reach.clear();
		while self.roots.len() > ROOTS_KEPT {
			if let Some(old) = self.roots.pop_front() {
				for by_root in self.heads.values_mut() {
					by_root.remove(&old.0);
				}
				for by_root in self.leaves.values_mut() {
					by_root.remove(&old.0);
				}
				for by_root in self.bindings.values_mut() {
					by_root.remove(&old.0);
				}
			}
		}
		self.heads.retain(|_, by_root| !by_root.is_empty());
		self.bindings.retain(|_, by_root| !by_root.is_empty());
		previous.is_some()
	}

	pub fn insert_payloads(&mut self, stream: StreamId, start: u64, payloads: Vec<Vec<u8>>) {
		let stored = self.payloads.entry(stream).or_default();
		// After a rollback, filling a gap can make another fork's tail look contiguous.
		stored.split_off(&start);
		for (i, payload) in payloads.into_iter().enumerate() {
			stored.insert(start + i as u64, payload);
		}
	}

	/// Keep the leaf hashes that a block built on this offer under `root` can need for its lift,
	/// wherever the runtime cuts it.
	pub fn keep_leaves(&mut self, stream: StreamId, root: StreamsRoot, offered: Range<u64>) {
		let Some((bound, _)) = self.bindings_above(&stream, offered.end - 1, &root).next() else {
			return;
		};
		let leaves: Vec<_> = (offered.start..bound)
			.filter_map(|at| Some((at, self.leaf(&stream, at, &root)?)))
			.collect();
		self.leaves.entry(stream).or_default().entry(root.0).or_default().extend(leaves);
	}

	/// The leaf hash at `at` under `root`, from the held payload if none was kept. That payload can
	/// be another fork's.
	pub fn leaf(&self, stream: &StreamId, at: u64, root: &StreamsRoot) -> Option<Hash> {
		let kept = self.leaves.get(stream).and_then(|by_root| by_root.get(&root.0)?.get(&at));
		kept.copied()
			.or_else(|| self.payloads.get(stream)?.get(&at).map(|payload| leaf_hash(payload)))
	}

	/// The count and total bytes of the payloads of `stream` held contiguously from `from`.
	pub fn buffered(&self, stream: &StreamId, from: u64) -> (u64, u64) {
		self.contiguous_from(stream, from)
			.fold((0, 0), |(count, bytes), payload| (count + 1, bytes + payload.len() as u64))
	}

	/// The payloads of `stream` from `from` on, as long as they are contiguous.
	pub fn contiguous_from(&self, stream: &StreamId, from: u64) -> impl Iterator<Item = &Vec<u8>> {
		self.payloads
			.get(stream)
			.into_iter()
			.flat_map(move |stored| stored.range(from..))
			.zip(from..)
			.take_while(|((position, _), expected)| **position == *expected)
			.map(|((_, payload), _)| payload)
	}

	/// Drop the payloads of `stream` below `cursor`, and their hashes.
	pub fn prune_payloads(&mut self, stream: &StreamId, cursor: u64) {
		for leaves in
			self.leaves.get_mut(stream).into_iter().flat_map(|by_root| by_root.values_mut())
		{
			*leaves = leaves.split_off(&cursor);
		}
		if let Some(stored) = self.payloads.get_mut(stream) {
			*stored = stored.split_off(&cursor);
		}
	}

	/// Keep only the newest payloads of `stream` below `cursor`, up to the buffer limit, as
	/// finality can stall. A rollback past them fetches again.
	pub fn trim_consumed(&mut self, stream: &StreamId, cursor: u64) {
		let Some(stored) = self.payloads.get(stream) else { return };
		let (mut count, mut bytes) = (0, 0);
		let oldest = stored.range(..cursor).rev().find(|(_, payload)| {
			count += 1;
			bytes += payload.len() as u64;
			buffer_full(count, bytes)
		});
		if let Some((&oldest, _)) = oldest {
			self.prune_payloads(stream, oldest);
		}
	}

	/// Drop the payloads of `stream` from `from` on: another fork's.
	pub fn drop_payloads_from(&mut self, stream: &StreamId, from: u64) {
		if let Some(stored) = self.payloads.get_mut(stream) {
			stored.split_off(&from);
		}
	}

	pub fn insert_binding(
		&mut self,
		stream: StreamId,
		count: u64,
		root: StreamsRoot,
		binding: Binding,
	) {
		self.bindings.entry((stream, count)).or_default().insert(root.0, binding);
	}

	pub fn binding(&self, stream: &StreamId, count: u64, root: &StreamsRoot) -> Option<&Binding> {
		self.bindings.get(&(*stream, count)).and_then(|by_root| by_root.get(&root.0))
	}

	/// The bindings of `stream` above `count` under `root`, by leaf count, lowest first.
	pub fn bindings_above(
		&self,
		stream: &StreamId,
		count: u64,
		root: &StreamsRoot,
	) -> impl Iterator<Item = (u64, &Binding)> {
		let root = root.0;
		self.bindings
			.range((Bound::Excluded((*stream, count)), Bound::Included((*stream, u64::MAX))))
			.filter_map(move |((_, later), by_root)| Some((*later, by_root.get(&root)?)))
	}

	/// The head is the last leaf under this root, so its lift needs no extension nodes.
	pub fn insert_head(&mut self, stream: StreamId, under: StreamsRoot, response: HeadResponse) {
		let head = HeadRead { frontier: response.frontier, payload: response.payload.into_inner() };
		let count = head.end_count();
		self.insert_binding(
			stream,
			count,
			under,
			Binding {
				extension: MmrExtensionProof {
					leaf_count: count,
					connecting_nodes: Default::default(),
				},
				tree_proof: response.tree_proof,
			},
		);
		self.heads.entry(stream).or_default().insert(under.0, head);
	}

	/// Keep the bindings above each stream's cursor at the finalized block, `finalized`, under
	/// every kept root, plus those of the kept head reads. A block built on the finalized one may
	/// need them, directly or by rebasing a later binding where the runtime cut its offer.
	///
	/// Drop a lane's payloads, reach, head and bindings once a later lane in the same direction and
	/// domain is finalized and the lane itself is not. A full queue can hide a live lane, so
	/// absence alone proves nothing.
	pub fn retain_endpoints(&mut self, finalized: &BTreeMap<StreamId, u64>) {
		let keep_stream = |stream: &StreamId| {
			let mut last = *stream;
			match &mut last {
				StreamId::Channel { num, .. } | StreamId::Ack { num, .. } => *num = u16::MAX,
			}
			finalized.range(*stream..=last).next().is_none_or(|(id, _)| id == stream)
		};
		self.payloads.retain(|stream, _| keep_stream(stream));
		self.leaves.retain(|stream, _| keep_stream(stream));
		self.reach.retain(|stream, _| keep_stream(stream));
		self.heads.retain(|stream, _| keep_stream(stream));

		let heads: BTreeSet<_> = self
			.heads
			.iter()
			.flat_map(|(stream, by_root)| by_root.values().map(|head| (*stream, head.end_count())))
			.collect();
		self.bindings.retain(|key @ (stream, count), _| match finalized.get(stream) {
			Some(cursor) => count > cursor || heads.contains(key),
			None => keep_stream(stream),
		});
	}
}
