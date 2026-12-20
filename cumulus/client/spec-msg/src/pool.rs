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

use cumulus_primitives_spec_messaging::{MmrExtensionProof, MmrFrontier, StreamId, StreamsRoot};
use cumulus_primitives_spec_messaging_protocol::HeadResponse;
pub use cumulus_primitives_spec_messaging_protocol::Lift as Binding;
use polkadot_core_primitives::Hash;
use std::{
	collections::{BTreeMap, BTreeSet, VecDeque},
	ops::{Bound, Range},
};

/// Source roots kept per source, newest last. Lifts target the newest root the material covers.
/// An older root can still prove a sealed candidate's consumption while its lift remains cached
/// and the root remains in the relay window.
pub const ROOTS_KEPT: usize = 8;

/// A verified head read of an `Ack` stream: what one register read carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadRead {
	/// The root the head was read under.
	pub under: StreamsRoot,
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
	/// The newest head read per `Ack` stream.
	pub(crate) heads: BTreeMap<StreamId, HeadRead>,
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
				self.heads.retain(|_, head| head.under != old);
				for by_root in self.bindings.values_mut() {
					by_root.remove(&old.0);
				}
			}
		}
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

	/// Drop the payloads of `stream` below `cursor`: consumed on a finalized block.
	pub fn prune_payloads(&mut self, stream: &StreamId, cursor: u64) {
		if let Some(stored) = self.payloads.get_mut(stream) {
			*stored = stored.split_off(&cursor);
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
		let head =
			HeadRead { under, frontier: response.frontier, payload: response.payload.into_inner() };
		let count = head.end_count();
		self.insert_binding(
			stream,
			count,
			head.under,
			Binding {
				extension: MmrExtensionProof {
					leaf_count: count,
					connecting_nodes: Default::default(),
				},
				tree_proof: response.tree_proof,
			},
		);
		self.heads.insert(stream, head);
	}

	/// Keep the bindings that `live` still names, plus those of the newest head reads. `live` holds
	/// `(stream, leaf count)` endpoints of unfinalized blocks, and `finalized` each stream's cursor
	/// at the finalized block.
	///
	/// Bindings above the finalized cursor stay under every kept root: a block built but not yet
	/// noted as live, or one the runtime cut (lifted by rebasing a later binding), may need them.
	///
	/// Drop a lane's payloads, reach, head and bindings once a later lane in the same direction and
	/// domain is finalized, the lane itself is not, and no live block names it. A full queue can
	/// hide a live lane, so absence alone proves nothing.
	pub fn retain_endpoints(
		&mut self,
		live: &BTreeSet<(StreamId, u64)>,
		finalized: &BTreeMap<StreamId, u64>,
	) {
		// A live block may still rebase a lift on the tail.
		let keep_stream = |stream: &StreamId| {
			let mut last = *stream;
			match &mut last {
				StreamId::Channel { num, .. } | StreamId::Ack { num, .. } => *num = u16::MAX,
			}
			finalized.range(*stream..=last).next().is_none_or(|(id, _)| id == stream) ||
				live.range((*stream, 0)..=(*stream, u64::MAX)).next().is_some()
		};
		self.payloads.retain(|stream, _| keep_stream(stream));
		self.reach.retain(|stream, _| keep_stream(stream));
		self.heads.retain(|stream, _| keep_stream(stream));

		let heads: BTreeSet<_> =
			self.heads.iter().map(|(stream, head)| (*stream, head.end_count())).collect();
		self.bindings.retain(|key @ (stream, count), _| match finalized.get(stream) {
			Some(cursor) => count > cursor || live.contains(key) || heads.contains(key),
			None => keep_stream(stream),
		});
	}
}
