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

//! Sibling scheduling parents.
//!
//! The scheduling parent (SP) comes from the relay best-block stream, but a relay fork at its
//! height can make a sibling the block validators build on, dropping every segment advertised
//! under ours. A sibling is any imported relay head validators would still accept as SP for the
//! production slot (see `is_scheduling_parent_valid` in the collator protocol).
//!
//! After a segment's main submission the sibling task asks [`SiblingResolver`] for the siblings
//! sharing its internal scheduling parent, and submits the segment again under each one's header
//! chain. The signed scheduling info commits to the internal scheduling parent only, so it stays
//! valid.

use crate::{collators::RelayHeader, LOG_TARGET};
use cumulus_primitives_aura::Slot;
use cumulus_primitives_core::SchedulingProof;
use cumulus_relay_chain_interface::RelayChainInterface;
use futures::{
	stream::{Fuse, FusedStream},
	FutureExt, Stream, StreamExt,
};
use polkadot_primitives::{Block as RelayBlock, BlockId, Hash as RelayHash};
use sp_runtime::traits::Header as HeaderT;
use sp_timestamp::Timestamp;
use std::{
	collections::{BTreeMap, HashMap, HashSet},
	pin::Pin,
	time::{Duration, Instant},
};

/// Maximum number of sibling scheduling parents (SPs) that one segment is resubmitted under.
const MAX_SIBLING_SCHEDULING_PARENTS: usize = 2;

/// Extra sibling SPs that are checked when earlier ones fail the checks in
/// [`SiblingResolver::check_sibling`].
const MAX_REJECTED_SIBLINGS: usize = 2;

/// BABE slots kept in [`RecentImports`]; enough for the slot before the production slot, the
/// production slot, and parents a few slots back.
const RECENT_SLOTS: usize = 4;

/// Time kept free before the production slot ends for a sibling rebuild to reach validators;
/// assumes rebuilding and advertising one segment takes well under it.
const SIBLING_SUBMISSION_MARGIN: Duration = Duration::from_secs(1);

/// A relay header's BABE claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Claim {
	relay_slot: Slot,
	/// A primary claim outweighs a secondary one in BABE fork choice.
	is_primary: bool,
}

impl Claim {
	/// `None` if the header carries no decodable BABE pre-digest.
	fn of(header: &RelayHeader) -> Option<Self> {
		let pre_digest = sc_consensus_babe::find_pre_digest::<RelayBlock>(header).ok()?;
		Some(Self {
			relay_slot: pre_digest.slot(),
			is_primary: matches!(pre_digest, sc_consensus_babe::PreDigest::Primary(_)),
		})
	}
}

/// An imported relay head; its claim is decoded once, on arrival.
struct ImportedHeader {
	header: RelayHeader,
	claim: Claim,
}

/// Why validators accept a relay head as SP, as in `is_scheduling_parent_valid`. Best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SiblingKind {
	/// Parent of a head at the production slot.
	ParentOfLeaf,
	/// Head from the slot before the production slot, with a primary claim.
	PrimaryLeaf,
	/// Same, with a secondary claim and no primary head on the same parent.
	SecondaryLeaf,
}

/// Recently imported relay heads by BABE slot and hash, including those that never became best.
#[derive(Default)]
struct RecentImports {
	by_slot: BTreeMap<Slot, BTreeMap<RelayHash, ImportedHeader>>,
}

impl RecentImports {
	/// Record `header`; one without a BABE claim, or older than every kept slot, is ignored.
	fn insert(&mut self, header: RelayHeader) {
		let Some(claim) = Claim::of(&header) else { return };
		let full = self.by_slot.len() >= RECENT_SLOTS;
		if full &&
			self.by_slot
				.first_key_value()
				.is_some_and(|(oldest, _)| claim.relay_slot < *oldest)
		{
			return;
		}

		self.by_slot
			.entry(claim.relay_slot)
			.or_default()
			.entry(header.hash())
			.or_insert(ImportedHeader { header, claim });

		while self.by_slot.len() > RECENT_SLOTS {
			self.by_slot.pop_first();
		}
	}

	fn entries(&self) -> impl Iterator<Item = (&RelayHash, &ImportedHeader)> {
		self.by_slot.values().flatten()
	}

	fn header(&self, hash: &RelayHash) -> Option<&RelayHeader> {
		self.by_slot
			.values()
			.find_map(|at_slot| at_slot.get(hash))
			.map(|entry| &entry.header)
	}

	/// Sibling SPs of `chosen` for `production_slot`, best first.
	fn siblings_of(&self, chosen: &RelayHeader, production_slot: Slot) -> Vec<RelayHeader> {
		let Some(chosen_claim) = Claim::of(chosen) else { return Vec::new() };
		let chosen_hash = chosen.hash();
		let leaf_slot = (*production_slot).checked_sub(1).map(Slot::from);
		// Heads that have a child at the production slot.
		let parents_of_leaves: HashSet<RelayHash> = self
			.by_slot
			.get(&production_slot)
			.into_iter()
			.flat_map(BTreeMap::values)
			.map(|entry| *entry.header.parent_hash())
			.collect();
		// Parents with a primary child; a secondary child of these loses BABE fork choice. The
		// chosen head may not be recorded, so it is added by hand.
		let mut parents_with_primary_child: HashSet<RelayHash> = self
			.entries()
			.filter(|(_, entry)| entry.claim.is_primary)
			.map(|(_, entry)| *entry.header.parent_hash())
			.collect();
		if chosen_claim.is_primary {
			parents_with_primary_child.insert(*chosen.parent_hash());
		}

		let kind = |hash: &RelayHash, entry: &ImportedHeader| {
			if parents_of_leaves.contains(hash) {
				return Some(SiblingKind::ParentOfLeaf);
			}
			if Some(entry.claim.relay_slot) != leaf_slot {
				return None;
			}
			if entry.claim.is_primary {
				return Some(SiblingKind::PrimaryLeaf);
			}
			(!parents_with_primary_child.contains(entry.header.parent_hash()))
				.then_some(SiblingKind::SecondaryLeaf)
		};

		let mut siblings: Vec<_> = self
			.entries()
			// Only a head at the chosen height reaches the internal scheduling parent.
			.filter(|(hash, entry)| **hash != chosen_hash && entry.header.number == chosen.number)
			.filter_map(|(hash, entry)| Some((kind(hash, entry)?, entry)))
			.collect();
		// A primary parent of a leaf goes before a secondary one.
		siblings.sort_by_key(|(kind, entry)| (*kind, !entry.claim.is_primary));
		siblings.into_iter().map(|(_, entry)| entry.header.clone()).collect()
	}
}

/// When submissions under a sibling of `slot`'s SP stop being started: the slot's wall-clock end,
/// after which validators reject the sibling, less [`SIBLING_SUBMISSION_MARGIN`].
pub(crate) fn sibling_deadline(slot: Slot, slot_duration: Duration) -> Instant {
	sibling_deadline_at(slot, slot_duration, Timestamp::current().as_duration(), Instant::now())
}

/// [`sibling_deadline`] with the wall clock and monotonic clock read by the caller.
fn sibling_deadline_at(slot: Slot, slot_duration: Duration, now: Duration, at: Instant) -> Instant {
	let end_ms = (*slot).saturating_add(1).saturating_mul(slot_duration.as_millis() as u64);
	let left = Duration::from_millis(end_ms).saturating_sub(now);
	at + left.saturating_sub(SIBLING_SUBMISSION_MARGIN)
}

/// The slot inputs for finding a segment's sibling SPs.
#[derive(Clone)]
pub(crate) struct SiblingParams {
	pub relay_production_slot: Slot,
	pub max_relay_parent_session_age: u32,
	/// From [`sibling_deadline`].
	pub valid_until: Instant,
}

/// The outcome of checking one sibling SP.
enum SiblingCheck {
	/// The header chain to submit under.
	Accepted(Vec<RelayHeader>),
	/// The sibling cannot carry the segment.
	Rejected,
	/// A relay lookup failed, so the result is not final.
	LookupFailed,
}

/// Finds a segment's sibling SPs from the relay heads it has seen imported.
pub(crate) struct SiblingResolver<RelayClient> {
	relay_client: RelayClient,
	/// All imported heads, including siblings that never become best.
	imports: Fuse<Pin<Box<dyn Stream<Item = RelayHeader> + Send>>>,
	recent: RecentImports,
	memo: SlotMemo,
}

/// Lookups for one production slot.
#[derive(Default)]
struct SlotMemo {
	relay_slot: Slot,
	/// Accepted chains per chosen SP and internal scheduling parent, shared by every core.
	chains: HashMap<(RelayHash, RelayHash), Vec<Vec<RelayHeader>>>,
}

impl<RelayClient: RelayChainInterface + 'static> SiblingResolver<RelayClient> {
	/// Unsubscribed until [`Self::ensure_subscribed`].
	pub(crate) fn new(relay_client: RelayClient) -> Self {
		let stream: Pin<Box<dyn Stream<Item = RelayHeader> + Send>> =
			Box::pin(futures::stream::empty());
		let mut imports = stream.fuse();
		imports.next().now_or_never();
		Self { relay_client, imports, recent: Default::default(), memo: Default::default() }
	}

	/// A resolver reading imports from `imports`.
	#[cfg(test)]
	pub(crate) fn with_imports(
		relay_client: RelayClient,
		imports: Pin<Box<dyn Stream<Item = RelayHeader> + Send>>,
	) -> Self {
		Self { imports: imports.fuse(), ..Self::new(relay_client) }
	}

	/// How many imported heads are recorded.
	#[cfg(test)]
	pub(crate) fn recorded(&self) -> usize {
		self.recent.entries().count()
	}

	/// Subscribe to relay imports if not subscribed, or if the subscription ended.
	pub(crate) async fn ensure_subscribed(&mut self) {
		if !self.imports.is_terminated() {
			return;
		}
		match self.relay_client.import_notification_stream().await {
			Ok(imports) => self.imports = imports.fuse(),
			Err(err) => tracing::warn!(
				target: LOG_TARGET,
				?err,
				"Failed to subscribe to relay imports; sibling scheduling parents are missed.",
			),
		}
	}

	/// Record the next imported head; pending forever while unsubscribed.
	pub(crate) async fn absorb_next(&mut self) {
		match self.imports.next().await {
			Some(header) => self.recent.insert(header),
			None => futures::future::pending().await,
		}
	}

	/// Record every import already waiting. Never blocks.
	fn absorb_pending_imports(&mut self) {
		while let Some(Some(header)) = self.imports.next().now_or_never() {
			self.recent.insert(header);
		}
	}

	/// Header chains of up to [`MAX_SIBLING_SCHEDULING_PARENTS`] siblings that can carry the
	/// segment proved by `proof`, best first. Each chain is newest first, as
	/// [`SchedulingProof::header_chain`]. Empty at `relay_parent_offset == 0`, where there is no
	/// chain to swap. Relay lookups are bounded by `params.valid_until`.
	///
	/// Cached per slot and SP: the cores of a slot chain on each other, so they must all go to the
	/// same siblings. A sibling imported after the first core's call is missed.
	pub(crate) async fn resolve(
		&mut self,
		proof: &SchedulingProof,
		params: &SiblingParams,
	) -> Vec<Vec<RelayHeader>> {
		self.absorb_pending_imports();
		let Some(chosen) = proof.header_chain.first() else {
			return Vec::new();
		};

		if self.memo.relay_slot != params.relay_production_slot {
			self.memo = SlotMemo { relay_slot: params.relay_production_slot, ..Default::default() };
		}
		let key = (chosen.hash(), proof.internal_scheduling_parent_header.hash());
		if let Some(chains) = self.memo.chains.get(&key) {
			return chains.clone();
		}

		let deadline = tokio::time::Instant::from_std(params.valid_until);
		let Ok((chains, complete)) =
			tokio::time::timeout_at(deadline, self.find_chains(chosen, proof, params)).await
		else {
			return Vec::new();
		};
		if complete {
			self.memo.chains.insert(key, chains.clone());
		}
		chains
	}

	/// The accepted chains, and whether every check was final.
	async fn find_chains(
		&mut self,
		chosen: &RelayHeader,
		proof: &SchedulingProof,
		params: &SiblingParams,
	) -> (Vec<Vec<RelayHeader>>, bool) {
		let siblings = self.recent.siblings_of(chosen, params.relay_production_slot);
		let mut chains = Vec::new();
		let mut complete = true;
		for sibling in siblings.iter().take(MAX_SIBLING_SCHEDULING_PARENTS + MAX_REJECTED_SIBLINGS)
		{
			if chains.len() >= MAX_SIBLING_SCHEDULING_PARENTS {
				break;
			}
			match self.check_sibling(proof, params, sibling.clone()).await {
				SiblingCheck::Accepted(chain) => chains.push(chain),
				SiblingCheck::Rejected => {},
				SiblingCheck::LookupFailed => complete = false,
			}
		}

		let accepted: Vec<_> = chains.iter().filter_map(|c| c.first()).map(|h| h.hash()).collect();
		tracing::debug!(
			target: LOG_TARGET,
			scheduling_parent = ?proof.scheduling_parent(),
			siblings = siblings.len(),
			?accepted,
			"Sibling scheduling parents resolved.",
		);
		(chains, complete)
	}

	/// Accepted if `sibling` walks back to `proof`'s internal scheduling parent within the session
	/// age limit. Cores are not checked: collation-generation rejects a segment whose core the
	/// sibling does not assign.
	async fn check_sibling(
		&mut self,
		proof: &SchedulingProof,
		params: &SiblingParams,
		sibling: RelayHeader,
	) -> SiblingCheck {
		let sibling_hash = sibling.hash();
		let reject = |reason: &str| {
			tracing::debug!(target: LOG_TARGET, ?sibling_hash, reason, "Sibling SP rejected.");
			SiblingCheck::Rejected
		};

		let offset = proof.header_chain.len();
		let mut header_chain = Vec::with_capacity(offset);
		// Bounds the fresh relay parent only: a chain crossing more epoch changes than the chosen
		// one can push a resubmitted part past the limit, failing that rebuild.
		let mut session_age = 0;
		let mut current = sibling;
		loop {
			if sc_consensus_babe::contains_epoch_change::<RelayBlock>(&current) {
				session_age += 1;
			}
			if session_age > params.max_relay_parent_session_age {
				return reject("session age");
			}
			let parent = *current.parent_hash();
			header_chain.push(current);
			if header_chain.len() == offset {
				break;
			}
			current = match self.header(parent).await {
				Some(header) => header,
				None => {
					tracing::debug!(target: LOG_TARGET, ?sibling_hash, "Sibling header missing.");
					return SiblingCheck::LookupFailed;
				},
			};
		}

		// A sibling forked below the internal scheduling parent cannot carry the executed blocks.
		let parent = header_chain.last().map(|header| *header.parent_hash());
		if parent != Some(proof.internal_scheduling_parent_header.hash()) {
			return reject("internal scheduling parent");
		}
		SiblingCheck::Accepted(header_chain)
	}

	async fn header(&mut self, hash: RelayHash) -> Option<RelayHeader> {
		if let Some(header) = self.recent.header(&hash) {
			return Some(header.clone());
		}
		self.relay_client.header(BlockId::Hash(hash)).await.ok().flatten()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::collators::slot_based::tests::{
		babe_epoch_change_digest_item, relay_header_primary_with_slot, relay_header_with_slot,
		TestRelayClient,
	};

	/// `header` with a distinct state root: a same-slot twin on the same parent.
	fn twin(header: &RelayHeader, tag: u8) -> RelayHeader {
		let mut twin = header.clone();
		twin.state_root = [tag; 32].into();
		twin
	}

	fn imports(headers: &[&RelayHeader]) -> RecentImports {
		let mut imports = RecentImports::default();
		for header in headers {
			imports.insert((*header).clone());
		}
		imports
	}

	/// Deduplicated by hash and bounded in slots; a head older than every kept slot, or without a
	/// BABE claim, is never recorded.
	#[test]
	fn recent_imports_dedup_and_stay_bounded() {
		let mut imports = RecentImports::default();
		for slot in 1..=(RECENT_SLOTS as u64 + 1) {
			let header = relay_header_with_slot(slot as u32, Default::default(), slot);
			imports.insert(header.clone());
			imports.insert(header);
		}
		assert_eq!(imports.by_slot.len(), RECENT_SLOTS);
		assert!(!imports.by_slot.contains_key(&Slot::from(1)));
		assert!(imports.by_slot.values().all(|at_slot| at_slot.len() == 1));

		imports.insert(relay_header_with_slot(1, Default::default(), 1));
		assert!(!imports.by_slot.contains_key(&Slot::from(1)));

		let mut no_claim = relay_header_with_slot(9, Default::default(), 9);
		no_claim.digest.logs.clear();
		imports.insert(no_claim);
		assert!(!imports.by_slot.contains_key(&Slot::from(9)));
	}

	/// Siblings as `is_scheduling_parent_valid` admits them: a head from `production_slot - 1`,
	/// or the parent of a head at `production_slot`. A secondary next to a primary is dropped
	/// unless extended; extended, then primary, then slot and hash.
	#[test]
	fn siblings_mirror_scheduling_parent_validity() {
		let production_slot = Slot::from(10);
		let leaf_slot = 9;

		let primary = relay_header_primary_with_slot(7, Default::default(), leaf_slot);
		let secondary = relay_header_with_slot(7, Default::default(), leaf_slot);
		let other_primary = twin(&primary, 9);
		let other_secondary = twin(&secondary, 11);
		let mut imports = imports(&[&primary, &secondary, &other_primary, &other_secondary]);

		// Both secondaries lose to the primaries on their parent, whichever is picked. Ties go by
		// slot, then hash.
		let mut primaries = vec![primary.clone(), other_primary.clone()];
		primaries.sort_by_key(|header| header.hash());
		assert_eq!(imports.siblings_of(&primary, production_slot), vec![other_primary.clone()]);
		assert_eq!(imports.siblings_of(&secondary, production_slot), primaries);

		// Neither a leaf at `production_slot - 1` nor extended.
		imports.insert(relay_header_with_slot(7, Default::default(), 0));
		assert_eq!(imports.siblings_of(&primary, production_slot), vec![other_primary.clone()]);

		// A child at `production_slot` lifts a losing secondary over the weight filter, first.
		imports.insert(relay_header_with_slot(8, secondary.hash(), *production_slot));
		let expected = vec![secondary.clone(), other_primary.clone()];
		assert_eq!(imports.siblings_of(&primary, production_slot), expected);

		// A child of the pick itself changes nothing.
		imports.insert(relay_header_with_slot(8, primary.hash(), *production_slot));
		assert_eq!(imports.siblings_of(&primary, production_slot), expected);

		// No primary on its parent, so it is kept; it sorts last.
		let cross_fork = relay_header_with_slot(7, [3u8; 32].into(), leaf_slot);
		imports.insert(cross_fork.clone());
		let expected = vec![secondary.clone(), other_primary.clone(), cross_fork.clone()];
		assert_eq!(imports.siblings_of(&primary, production_slot), expected);

		// An older head is admitted once a child at `production_slot` is imported.
		let off_slot = relay_header_primary_with_slot(7, Default::default(), 3);
		imports.insert(off_slot.clone());
		assert!(!imports.siblings_of(&primary, production_slot).contains(&off_slot));
		imports.insert(relay_header_with_slot(8, off_slot.hash(), *production_slot));
		let mut expected = expected;
		expected.insert(0, off_slot);
		assert_eq!(imports.siblings_of(&primary, production_slot), expected);

		// A child at another slot does not extend its parent.
		let stale = relay_header_primary_with_slot(7, [5u8; 32].into(), 4);
		imports.insert(stale.clone());
		imports.insert(relay_header_with_slot(8, stale.hash(), 6));
		assert!(!imports.siblings_of(&primary, production_slot).contains(&stale));
	}

	#[test]
	fn sibling_deadline_keeps_a_margin_before_slot_end() {
		let slot_duration = Duration::from_secs(6);
		let at = Instant::now();
		let now = Duration::from_millis(100 * 6_000 + 2_000);
		let deadline = |slot| sibling_deadline_at(Slot::from(slot), slot_duration, now, at);
		assert_eq!(deadline(99), at);
		assert_eq!(deadline(100), at + Duration::from_secs(4) - SIBLING_SUBMISSION_MARGIN);
		assert_eq!(deadline(101), at + Duration::from_secs(10) - SIBLING_SUBMISSION_MARGIN);
	}

	/// Internal scheduling parent `isp` at height 10 and slot 100, with production slot 102.
	struct Fixture {
		headers: Vec<RelayHeader>,
		isp: RelayHeader,
		max_session_age: u32,
	}

	impl Fixture {
		fn new() -> Self {
			let isp = relay_header_with_slot(10, Default::default(), 100);
			Self { headers: vec![isp.clone()], isp, max_session_age: 0 }
		}

		/// Make `header` known to the relay client.
		fn add(&mut self, header: &RelayHeader) {
			self.headers.push(header.clone());
		}

		/// A proof with `chain` (newest first) over the fixture's internal scheduling parent.
		fn proof(&self, chain: Vec<RelayHeader>) -> SchedulingProof {
			SchedulingProof::new(chain, self.isp.clone(), None)
		}

		/// Resolve `proof`'s siblings, with `imports` seen imported first.
		async fn resolve(
			&self,
			proof: &SchedulingProof,
			imports: &[&RelayHeader],
		) -> Vec<Vec<RelayHeader>> {
			let client =
				TestRelayClient::new(self.headers.iter().map(|h| (h.hash(), h.clone())).collect());
			let (tx, rx) = futures::channel::mpsc::unbounded();
			let mut resolver = SiblingResolver::with_imports(client, Box::pin(rx));
			for header in imports {
				tx.unbounded_send((*header).clone()).expect("receiver is alive; qed");
			}
			resolver.resolve(proof, &self.params()).await
		}

		/// Production slot 102, with a deadline far ahead.
		fn params(&self) -> SiblingParams {
			SiblingParams {
				relay_production_slot: Slot::from(102),
				max_relay_parent_session_age: self.max_session_age,
				valid_until: Instant::now() + Duration::from_secs(60),
			}
		}
	}

	/// Only a sibling on the same internal scheduling parent is kept, at most
	/// [`MAX_SIBLING_SCHEDULING_PARENTS`], and none at `relay_parent_offset == 0`.
	#[tokio::test]
	async fn sibling_chains_filter_and_cap() {
		let mut fx = Fixture::new();
		let chosen = relay_header_with_slot(11, fx.isp.hash(), 101);
		let sibling = twin(&chosen, 7);
		let other_base = relay_header_with_slot(10, [1u8; 32].into(), 100);
		let forked = relay_header_with_slot(11, other_base.hash(), 101);
		fx.add(&sibling);
		fx.add(&forked);
		let proof = fx.proof(vec![chosen.clone()]);

		let all = [&chosen, &forked, &sibling];
		assert_eq!(fx.resolve(&proof, &all).await, vec![vec![sibling.clone()]]);
		assert!(fx.resolve(&fx.proof(vec![]), &all).await.is_empty());

		let mut accepted: Vec<_> = (20..23).map(|tag| twin(&chosen, tag)).collect();
		accepted.sort_by_key(|header| header.hash());
		for header in &accepted {
			fx.add(header);
		}
		let expected: Vec<_> = accepted
			.iter()
			.take(MAX_SIBLING_SCHEDULING_PARENTS)
			.map(|h| vec![h.clone()])
			.collect();
		let imports: Vec<_> = accepted.iter().collect();
		assert_eq!(fx.resolve(&proof, &imports).await, expected);
	}

	/// At offset 2 the chain is newest first and ends above the internal scheduling parent; a
	/// sibling forked above it, on another parent, is kept too.
	#[tokio::test]
	async fn sibling_chains_at_offset_two() {
		let mut fx = Fixture::new();
		let mid = relay_header_with_slot(11, fx.isp.hash(), 100);
		let chosen = relay_header_with_slot(12, mid.hash(), 101);
		let twin_sibling = twin(&chosen, 7);
		let other_mid = twin(&mid, 8);
		let cousin = relay_header_with_slot(12, other_mid.hash(), 101);
		fx.add(&mid);
		fx.add(&other_mid);
		fx.add(&twin_sibling);
		fx.add(&cousin);
		let proof = fx.proof(vec![chosen, mid.clone()]);

		let mut expected = vec![vec![twin_sibling.clone(), mid], vec![cousin.clone(), other_mid]];
		expected.sort_by_key(|chain| chain[0].hash());
		assert_eq!(fx.resolve(&proof, &[&twin_sibling, &cousin]).await, expected);
	}

	/// At most `MAX_SIBLING_SCHEDULING_PARENTS + MAX_REJECTED_SIBLINGS` siblings are checked.
	#[tokio::test]
	async fn sibling_chains_bound_rejections() {
		let mut fx = Fixture::new();
		let chosen = relay_header_with_slot(11, fx.isp.hash(), 101);
		// Primaries sort first, so these are checked before `good`; another parent keeps them
		// from outweighing it, and fails them at the internal scheduling parent.
		let primary = relay_header_primary_with_slot(11, [9u8; 32].into(), 101);
		let checked = MAX_SIBLING_SCHEDULING_PARENTS + MAX_REJECTED_SIBLINGS;
		let rejected: Vec<_> = (0..checked as u8).map(|tag| twin(&primary, tag)).collect();
		let good = twin(&chosen, 9);
		fx.add(&good);
		let proof = fx.proof(vec![chosen]);

		let within: Vec<_> = rejected[..checked - 1].iter().chain([&good]).collect();
		assert_eq!(fx.resolve(&proof, &within).await, vec![vec![good.clone()]]);
		let past: Vec<_> = rejected.iter().chain([&good]).collect();
		assert!(fx.resolve(&proof, &past).await.is_empty());
	}

	/// A sibling whose chain to the internal scheduling parent starts a new session is rejected
	/// beyond `max_relay_parent_session_age`.
	#[tokio::test]
	async fn sibling_chains_bound_session_age() {
		let mut fx = Fixture::new();
		let chosen = relay_header_with_slot(11, fx.isp.hash(), 101);
		let mut new_session = twin(&chosen, 7);
		new_session.digest.push(babe_epoch_change_digest_item());
		fx.add(&new_session);
		let proof = fx.proof(vec![chosen]);

		assert!(fx.resolve(&proof, &[&new_session]).await.is_empty());
		fx.max_session_age = 1;
		assert_eq!(fx.resolve(&proof, &[&new_session]).await, vec![vec![new_session]]);
	}
}
