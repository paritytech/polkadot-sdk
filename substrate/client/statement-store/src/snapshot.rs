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

//! Initial set of a single-filter subscription: the matching statements stored before the
//! subscription started, read from the on-disk indexes in bounded batches.

use crate::{
	account_index_key, col, hash_from_index_key, EntryDetails, Error, Expiry, IndexSet, QueryIndex,
	Store, LOG_TARGET,
};
use sp_core::{hexdisplay::HexDisplay, Decode};
use sp_statement_store::{Hash, OptimizedTopicFilter, Result, Statement, MAX_TOPICS};

/// Upper bound on the encoded statements of one batch. A batch becomes one RPC notification, whose
/// hex encoding doubles its size.
const SNAPSHOT_BATCH_RAW_BYTES: usize = 2 * 1024 * 1024;

/// Index entries visited by one [`Store::read_snapshot_batch`] call, so that a filter matching few
/// of the walked entries cannot hold a blocking thread for a whole index set.
const SNAPSHOT_SCAN_BUDGET: usize = 1024;

/// Part of a subscription's initial set.
#[derive(Debug)]
pub struct SnapshotBatch {
	/// SCALE-encoded statements.
	pub statements: Vec<Vec<u8>>,
	/// Whether the initial set is complete; no later batch has statements.
	pub done: bool,
}

/// Position of a subscription in its initial set.
pub struct SnapshotCursor {
	/// Statements admitted at or after this sequence number are delivered live instead.
	watermark: u64,
	/// Index sets walked one after another. A statement in several of them is sent under the
	/// first.
	walked: Vec<IndexSet>,
	position: usize,
	/// Index sets every sent statement also belongs to.
	required: Vec<IndexSet>,
	resume_after: Option<Vec<u8>>,
	pub(crate) batch_raw_bytes: usize,
	pub(crate) scan_budget: usize,
}

impl SnapshotCursor {
	/// The initial set excludes statements carrying a decryption key, hence the "no key" set in
	/// every walk.
	pub(crate) fn new(
		watermark: u64,
		filter: &OptimizedTopicFilter,
		query_index: &QueryIndex,
	) -> Self {
		let (walked, required) = match filter {
			OptimizedTopicFilter::Any => (vec![IndexSet::DecKey(None)], Vec::new()),
			OptimizedTopicFilter::MatchAll(topics) if topics.len() > MAX_TOPICS => {
				(Vec::new(), Vec::new())
			},
			OptimizedTopicFilter::MatchAll(topics) => {
				let mut sets: Vec<IndexSet> = topics.iter().copied().map(IndexSet::Topic).collect();
				sets.push(IndexSet::DecKey(None));
				sets.sort_by_key(|set| set.len(query_index));
				let smallest = sets.remove(0);
				(vec![smallest], sets)
			},
			OptimizedTopicFilter::MatchAny(topics) => {
				let mut topics: Vec<_> = topics.iter().copied().collect();
				topics.sort();
				(topics.into_iter().map(IndexSet::Topic).collect(), vec![IndexSet::DecKey(None)])
			},
		};
		Self {
			watermark,
			walked,
			position: 0,
			required,
			resume_after: None,
			batch_raw_bytes: SNAPSHOT_BATCH_RAW_BYTES,
			scan_budget: SNAPSHOT_SCAN_BUDGET,
		}
	}

	fn finish_walked_set(&mut self) {
		self.position += 1;
		self.resume_after = None;
	}

	fn in_earlier_walked_set(&self, statement: &Statement) -> bool {
		self.walked[..self.position].iter().any(|set| match set {
			IndexSet::Topic(topic) => statement.topics().contains(topic),
			IndexSet::DecKey(key) => statement.decryption_key() == *key,
		})
	}
}

impl Store {
	/// Reads the next part of `cursor`'s initial set. Visits at most `scan_budget` index entries,
	/// so the batch may be empty without being the last one.
	pub(crate) fn read_snapshot_batch(&self, cursor: &mut SnapshotCursor) -> Result<SnapshotBatch> {
		let mut statements = Vec::new();
		let mut batch_bytes = 0;
		let mut budget = cursor.scan_budget;
		while let Some(walked) = cursor.walked.get(cursor.position) {
			let (column, prefix) = (walked.column(), walked.prefix());
			let mut iter = self.db.iter(column).map_err(|e| Error::Db(e.to_string()))?;
			iter.seek(cursor.resume_after.as_deref().unwrap_or(prefix.as_slice()))
				.map_err(|e| Error::Db(e.to_string()))?;
			loop {
				let Some((key, _)) = iter.next().map_err(|e| Error::Db(e.to_string()))? else {
					cursor.finish_walked_set();
					break;
				};
				if !key.starts_with(&prefix) {
					cursor.finish_walked_set();
					break;
				}
				if cursor.resume_after.as_ref() == Some(&key) {
					continue;
				}
				if budget == 0 {
					return Ok(SnapshotBatch { statements, done: false });
				}
				budget -= 1;
				if let Some(encoded) = self.initial_set_statement(cursor, &key)? {
					// Left for the next batch, which re-reads it.
					if !statements.is_empty() &&
						batch_bytes + encoded.len() > cursor.batch_raw_bytes
					{
						return Ok(SnapshotBatch { statements, done: false });
					}
					batch_bytes += encoded.len();
					statements.push(encoded);
				}
				cursor.resume_after = Some(key);
			}
		}
		Ok(SnapshotBatch { statements, done: true })
	}

	/// The encoded statement of the walked index entry `key`, if it belongs to the initial set.
	fn initial_set_statement(
		&self,
		cursor: &SnapshotCursor,
		key: &[u8],
	) -> Result<Option<Vec<u8>>> {
		let Some(hash) = hash_from_index_key(key) else { return Ok(None) };
		if !self.hash_in_all_sets(&hash, &cursor.required)? {
			return Ok(None);
		}
		let Some(encoded) = self.read_statement_encoded(&hash)? else { return Ok(None) };
		let Ok(statement) = Statement::decode(&mut encoded.as_slice()) else {
			log::error!(target: LOG_TARGET, "Corrupt statement {:?}", HexDisplay::from(&hash));
			return Ok(None);
		};
		if cursor.in_earlier_walked_set(&statement) {
			return Ok(None);
		}
		let admitted_before_subscription =
			self.admission_seq(&statement, &hash)?.is_some_and(|seq| seq < cursor.watermark);
		Ok(admitted_before_subscription.then_some(encoded))
	}

	/// `None` when the statement was removed after its body was read.
	fn admission_seq(&self, statement: &Statement, hash: &Hash) -> Result<Option<u64>> {
		let Some(account) = statement.account_id() else {
			log::error!(target: LOG_TARGET, "Unsigned statement {:?}", HexDisplay::from(hash));
			return Ok(None);
		};
		let key = account_index_key(&account, Expiry(statement.expiry()), hash);
		let Some(value) =
			self.db.get(col::INDEX_BY_ACCOUNT, &key).map_err(|e| Error::Db(e.to_string()))?
		else {
			log::debug!(
				target: LOG_TARGET,
				"Missing account index entry for statement {:?}",
				HexDisplay::from(hash)
			);
			return Ok(None);
		};
		match EntryDetails::decode(&mut value.as_slice()) {
			Ok(details) => Ok(Some(details.admission_seq)),
			Err(_) => {
				log::error!(
					target: LOG_TARGET,
					"Corrupt account index entry for statement {:?}",
					HexDisplay::from(hash)
				);
				Ok(None)
			},
		}
	}
}
