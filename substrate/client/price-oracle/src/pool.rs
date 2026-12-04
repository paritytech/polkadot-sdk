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

//! The reports collected from the oracle nodes.

use parking_lot::RwLock;
use sp_price_oracle::{Anchor, ReportWindow, SignedPriceReport};
use std::{collections::BTreeMap, sync::Arc};

/// Reports collected from the oracle nodes, the latest one per signer.
///
/// Reports enter the pool from two sides: the ones signed by this node, and the ones received
/// from peers and passed the acceptance rules. A report replaces the signer's previous one
/// unless the previous one has a later anchor; at equal anchors the one inserted last
/// wins. Reports leave the pool only by pruning, once their anchor falls out of the report window.
///
/// The pool holds no cryptographic or membership judgement of its own. Whoever inserts a report
/// is responsible for having verified it.
///
/// Cloning yields another handle to the same pool. It is safe to use from several tasks.
#[derive(Clone)]
pub struct ReportPool<Id, Signature> {
	inner: Arc<RwLock<BTreeMap<Id, SignedPriceReport<Id, Signature>>>>,
}

impl<Id: Ord + Clone, Signature: Clone> ReportPool<Id, Signature> {
	/// Create an empty pool.
	pub fn new() -> Self {
		Self { inner: Arc::new(RwLock::new(BTreeMap::new())) }
	}

	/// Store `report` unless the pool holds a report of the same signer with a later anchor.
	/// Returns `true` if the pool changed.
	pub fn insert(&self, report: SignedPriceReport<Id, Signature>) -> bool {
		let mut pool = self.inner.write();
		match pool.get(&report.signer) {
			Some(held) if held.report.anchor > report.report.anchor => false,
			_ => {
				pool.insert(report.signer.clone(), report);
				true
			},
		}
	}

	/// Returns `true` if the report the pool holds of `signer` is not older than `anchor`: its
	/// anchor is equal or later.
	pub fn holds_at_least(&self, signer: &Id, anchor: Anchor) -> bool {
		self.inner.read().get(signer).is_some_and(|held| held.report.anchor >= anchor)
	}

	/// Drop reports anchored outside `window`.
	pub fn prune(&self, window: &ReportWindow) {
		self.inner.write().retain(|_, r| window.contains(r.report.anchor));
	}

	/// The reports to include in a block. Nothing is removed from the pool.
	///
	/// A report is included if its anchor is within `window` and `on_chain` has no newer anchor for
	/// its signer.
	pub fn select(
		&self,
		on_chain: &[(Id, Anchor)],
		window: &ReportWindow,
	) -> Vec<SignedPriceReport<Id, Signature>> {
		let on_chain: BTreeMap<&Id, Anchor> = on_chain.iter().map(|(id, a)| (id, *a)).collect();
		let pool = self.inner.read();
		pool.values()
			.filter(|r| window.contains(r.report.anchor))
			.filter(|r| on_chain.get(&r.signer).map_or(true, |a| r.report.anchor >= *a))
			.cloned()
			.collect()
	}

	/// The number of reports held.
	pub fn len(&self) -> usize {
		self.inner.read().len()
	}

	/// Whether the pool holds no reports.
	pub fn is_empty(&self) -> bool {
		self.inner.read().is_empty()
	}
}

impl<Id: Ord + Clone, Signature: Clone> Default for ReportPool<Id, Signature> {
	fn default() -> Self {
		Self::new()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use sp_price_oracle::PriceReport;

	type Pool = ReportPool<u8, ()>;

	/// A report of `signer` with `anchor`.
	fn report(signer: u8, anchor: Anchor) -> SignedPriceReport<u8, ()> {
		SignedPriceReport { report: PriceReport { anchor, quotes: vec![] }, signer, signature: () }
	}

	fn window(oldest_ms: u64, newest_ms: u64) -> ReportWindow {
		ReportWindow { oldest_ms, newest_ms }
	}

	/// The signer and anchor of each of `reports`.
	fn anchors(reports: &[SignedPriceReport<u8, ()>]) -> Vec<(u8, Anchor)> {
		reports.iter().map(|r| (r.signer, r.report.anchor)).collect()
	}

	fn all(pool: &Pool) -> Vec<SignedPriceReport<u8, ()>> {
		pool.select(&[], &window(0, u64::MAX))
	}

	#[test]
	fn insert_keeps_the_latest_per_signer() {
		let pool = Pool::new();
		assert!(pool.insert(report(1, 1_000)));
		assert!(pool.insert(report(1, 2_000)), "later anchor replaces");
		assert!(pool.insert(report(1, 2_000)), "equal anchor replaces: last wins");
		assert!(!pool.insert(report(1, 1_500)), "earlier anchor is dropped");
		assert!(pool.insert(report(2, 500)));
		assert_eq!(pool.len(), 2);
		assert_eq!(anchors(&all(&pool)), vec![(1, 2_000), (2, 500)]);
	}

	#[test]
	fn holds_at_least_compares_with_the_held_anchor() {
		let pool = Pool::new();
		pool.insert(report(1, 1_000));
		assert!(pool.holds_at_least(&1, 999));
		assert!(pool.holds_at_least(&1, 1_000));
		assert!(!pool.holds_at_least(&1, 1_001));
		assert!(!pool.holds_at_least(&2, 0), "no report of the signer");
	}

	#[test]
	fn prune_drops_reports_outside_the_window() {
		let pool = Pool::new();
		pool.insert(report(1, 999)); // too old
		pool.insert(report(2, 1_000));
		pool.insert(report(3, 5_000));
		pool.insert(report(4, 5_001)); // too far ahead
		pool.prune(&window(1_000, 5_000));
		assert_eq!(anchors(&all(&pool)), vec![(2, 1_000), (3, 5_000)]);
	}

	#[test]
	fn select_skips_what_is_outside_the_window_or_already_on_chain() {
		let pool = Pool::new();
		pool.insert(report(1, 2_000)); // older than the vote on chain: skipped
		pool.insert(report(2, 3_000)); // same anchor as on chain: included, last wins
		pool.insert(report(3, 4_000)); // newer than on chain: included
		pool.insert(report(4, 4_000)); // not on chain: included
		pool.insert(report(5, 999)); // before the window: skipped
		pool.insert(report(6, 5_001)); // after the window: skipped
		let on_chain = [(1, 3_000), (2, 3_000), (3, 3_000)];
		assert_eq!(
			anchors(&pool.select(&on_chain, &window(1_000, 5_000))),
			vec![(2, 3_000), (3, 4_000), (4, 4_000)]
		);
		assert_eq!(pool.len(), 6, "select removes nothing");
	}

	#[test]
	fn clones_share_the_pool() {
		let pool = Pool::new();
		let other = pool.clone();
		other.insert(report(1, 1));
		assert_eq!(pool.len(), 1);
		assert!(!pool.is_empty());
	}
}
