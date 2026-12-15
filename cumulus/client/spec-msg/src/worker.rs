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

//! The archiver: keeps the [`Archive`] current.
//!
//! - **Every imported block:** archive its sends against its parent, during major sync too.
//! - **First start:** replay from the first block whose runtime has `SpecMsgApi`. If that block's
//!   state is pruned (warp sync, or spec-msg enabled late), seed the archive at the newest
//!   finalized block instead: each stream is then served from its leaf count there, until
//!   [`run_backfill`] backfills what it owes below from the own chain's peers.
//! - **Finality:** recover across pruned state from a finalized checkpoint, then apply retention
//!   with the sender runtime's applied ACKs at that block.

use crate::{
	archive::{Archive, MAX_LEAVES_PER_RESPONSE},
	fetch::{self, RequestError, Rotating, Transport},
	metrics::{FetchKind, Metrics},
	protocol::MAX_PAYLOAD_BYTES,
	store::ArchiveStore,
	LOG_TARGET,
};
use codec::{Decode, Encode};
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{
	streams_root::read_streams_root, MessagePosition, MmrFrontier, StreamId, StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::{FetchError, SpecMsgApi};
use futures::{select, Future, FutureExt, Stream, StreamExt};
use futures_timer::Delay;
use parking_lot::RwLock;
use sc_client_api::{Backend, BlockchainEvents, FinalityNotifications, ImportNotifications};
use sp_api::{ApiExt, ProvideRuntimeApi};
use sp_blockchain::Backend as BlockchainBackend;
use sp_runtime::{
	traits::{Block as BlockT, Header as HeaderT, Zero},
	SaturatedConversion,
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

/// How many blocks behind the finalized one the archive keeps by default. The window must outlast
/// the relay parent of any sealed block a collator may still resubmit.
pub const ARCHIVE_PRUNING: u64 = 45_000;

/// Keep `archive` in step with `client` until the client's notification streams end. Calls the
/// runtime and the store synchronously; spawn it as a blocking task.
pub async fn run_archiver<Block, C, S>(
	client: Arc<C>,
	backend: Arc<impl Backend<Block>>,
	archive: Arc<RwLock<Archive<Block::Hash, S>>>,
	archive_pruning: u64,
) where
	Block: BlockT,
	C: ProvideRuntimeApi<Block> + BlockchainEvents<Block> + Send + Sync + 'static,
	C::Api: SpecMsgApi<Block>,
	S: ArchiveStore,
{
	// Subscribe during major sync too. Each notification holds a pin on its block’s state
	// until the notification is dropped or the pin cache evicts it.
	let imports = client.every_import_notification_stream();
	let finality = client.finality_notification_stream();
	Archiver { client, chain: backend.blockchain(), archive, archive_pruning, stuck_at: None }
		.run(imports, finality)
		.await;
}

struct Archiver<'a, Block: BlockT, C, S> {
	chain: &'a dyn BlockchainBackend<Block>,
	client: Arc<C>,
	archive: Arc<RwLock<Archive<Block::Hash, S>>>,
	archive_pruning: u64,
	/// The block whose unavailable state was last reported.
	stuck_at: Option<Block::Hash>,
}

impl<Block, C, S> Archiver<'_, Block, C, S>
where
	Block: BlockT,
	C: ProvideRuntimeApi<Block>,
	C::Api: SpecMsgApi<Block>,
	S: ArchiveStore,
{
	async fn run(
		mut self,
		imports: ImportNotifications<Block>,
		finality: FinalityNotifications<Block>,
	) {
		let mut imports = imports.fuse();
		let mut finality = finality.fuse();
		// A fresh node's best block is genesis. Wait for its first import instead: a warp-synced
		// node would archive genesis and then find every block after it without state, and never
		// seed.
		let mut retry_leaves = true;
		let mut pending_import: Option<sc_client_api::BlockImportNotification<Block>> = None;
		loop {
			if retry_leaves {
				let info = self.chain.info();
				retry_leaves = false;
				if !info.best_number.is_zero() {
					retry_leaves |= !self.finalize(info.finalized_hash);
					if let Some(import) = pending_import.take() {
						if self.follow(import.hash).is_err() {
							pending_import = Some(import);
							retry_leaves = true;
						}
					}
					match self.chain.leaves() {
						Ok(leaves) => {
							for hash in leaves {
								if self.follow(hash).is_err() {
									retry_leaves = true;
								}
							}
						},
						Err(e) => {
							log::warn!(target: LOG_TARGET, "Cannot enumerate archive heads: {e}");
							retry_leaves = true;
						},
					}
				}
			}
			select! {
				import = imports.next() => match import {
					Some(import) => {
						if self.follow(import.hash).is_err() {
							// Keep the first failed import's pin until a retry succeeds.
							pending_import.get_or_insert(import);
							retry_leaves = true;
						}
					},
					None => return,
				},
				finalized = finality.next() => match finalized {
					Some(notification) => retry_leaves |= !self.finalize(notification.hash),
					None => return,
				},
			}
		}
	}

	fn has_api(&self, hash: Block::Hash) -> Result<bool, sp_api::ApiError> {
		self.client.runtime_api().has_api::<dyn SpecMsgApi<Block>>(hash)
	}

	/// Walk back to archived state, then read the missing blocks parent first.
	fn follow(&mut self, target: Block::Hash) -> Result<(), ImportError> {
		match self.archive.read().has_boundary(&target) {
			Ok(true) => return Ok(()),
			Ok(false) => {},
			Err(_) => return Err(ImportError::Retry),
		}
		let empty = self.archive.read().is_empty().map_err(|_| ImportError::Retry)?;
		let origin = if empty {
			match self.has_api(target) {
				Ok(true) => {},
				Ok(false) => return Ok(()),
				Err(_) => return Err(ImportError::Retry),
			}
			let finalized = self.chain.info().finalized_hash;
			if target != finalized && matches!(self.has_api(finalized), Ok(false)) {
				// Activation can occur independently on siblings above this common ancestor.
				self.import(finalized)?;
				if !self.retain(finalized) {
					return Err(ImportError::Retry);
				}
				None
			} else {
				match self.find_origin(target) {
					Some(Origin::Start(hash)) => Some(hash),
					Some(Origin::Pruned) if self.seed(finalized) => None,
					_ => return Err(ImportError::Retry),
				}
			}
		} else {
			None
		};
		let Ok(anchor) = self.archive.read().anchor() else { return Err(ImportError::Retry) };
		let mut path = Vec::new();
		let mut hash = target;
		loop {
			match self.archive.read().has_boundary(&hash) {
				Ok(true) => break,
				Ok(false) => {},
				Err(_) => return Err(ImportError::Retry),
			}
			let Ok(Some(header)) = self.chain.header(hash) else { return Err(ImportError::Retry) };
			if anchor.is_some_and(|at| (*header.number()).saturated_into::<u64>() <= at.number) {
				return Ok(());
			}
			path.push(hash);
			if Some(hash) == origin || header.number().is_zero() {
				break;
			}
			hash = *header.parent_hash();
			if anchor.is_none() &&
				self.archive.read().is_origin_parent(&hash, (*header.number()).saturated_into())
			{
				break;
			}
		}
		path.into_iter().rev().try_for_each(|hash| self.import(hash))
	}

	/// Where the run of API-bearing blocks that ends at `target` starts, or `None` if `target` has
	/// no API or a runtime version cannot be read.
	fn find_origin(&mut self, target: Block::Hash) -> Option<Origin<Block::Hash>> {
		let mut origin = target;
		loop {
			let header = self.chain.header(origin).ok().flatten()?;
			if header.number().is_zero() {
				return Some(Origin::Start(origin));
			}
			let parent = *header.parent_hash();
			match self.has_api(parent) {
				Ok(true) => origin = parent,
				Ok(false) => return Some(Origin::Start(origin)),
				Err(e) if state_unavailable(&e) => return Some(Origin::Pruned),
				Err(e) => {
					log::warn!(
						target: LOG_TARGET,
						"Cannot build the spec-msg archive: runtime version at {parent:?} \
						 unavailable: {e}",
					);
					return None;
				},
			}
		}
	}

	/// Checkpoint at a finalized block whose state is available.
	fn seed(&mut self, hash: Block::Hash) -> bool {
		let Ok(Some(header)) = self.chain.header(hash) else {
			log::warn!(target: LOG_TARGET, "Missing header {hash:?}");
			return false;
		};
		let frontiers = match self.client.runtime_api().outbound_frontiers(hash) {
			Ok(frontiers) => frontiers,
			Err(e) => {
				log::warn!(target: LOG_TARGET, "outbound_frontiers at {hash:?} failed: {e}");
				return false;
			},
		};
		let streams = frontiers.len();
		let result = self.archive.write().seed(
			hash,
			*header.parent_hash(),
			(*header.number()).saturated_into(),
			frontiers,
			read_streams_root(header.digest()),
		);
		if let Err(e) = result {
			log::warn!(target: LOG_TARGET, "Seeding the archive at {hash:?} failed: {e:?}");
			return false;
		}
		log::info!(
			target: LOG_TARGET,
			"Checkpointed the archive at finalized block #{} ({hash:?}) with {streams} streams",
			header.number(),
		);
		true
	}

	/// Archive one block.
	fn import(&mut self, hash: Block::Hash) -> Result<(), ImportError> {
		let Ok(Some(header)) = self.chain.header(hash) else {
			log::warn!(target: LOG_TARGET, "Missing header {hash:?}");
			return Err(ImportError::Retry);
		};
		let sends = match self.has_api(hash) {
			Ok(true) => match self.client.runtime_api().outbound_messages(hash) {
				Ok(sends) => sends,
				Err(e) if state_unavailable(&e) => {
					self.unavailable(hash, &e);
					return Err(ImportError::Pruned);
				},
				Err(e) => {
					log::warn!(target: LOG_TARGET, "outbound_messages at {hash:?} failed: {e}");
					return Err(ImportError::Retry);
				},
			},
			Ok(false) => Vec::new(),
			Err(e) if state_unavailable(&e) => {
				self.unavailable(hash, &e);
				return Err(ImportError::Pruned);
			},
			Err(e) => {
				log::warn!(target: LOG_TARGET, "Runtime version at {hash:?} unavailable: {e}");
				return Err(ImportError::Retry);
			},
		};
		let committed = read_streams_root(header.digest());
		let sent: usize = sends.iter().map(|(_, payloads)| payloads.len()).sum();
		let result = self.archive.write().import_block(
			hash,
			*header.parent_hash(),
			(*header.number()).saturated_into(),
			sends,
			committed,
		);
		if let Err(e) = result {
			log::warn!(target: LOG_TARGET, "Archiving {hash:?} failed: {e:?}");
			return Err(ImportError::Retry);
		}
		if sent > 0 {
			log::debug!(
				target: LOG_TARGET,
				"Archived block #{} {hash:?}: {sent} sends, committing {committed:?}",
				header.number(),
			);
		}
		Ok(())
	}

	/// Report unavailable state once per blocked branch tip.
	fn unavailable(&mut self, hash: Block::Hash, e: &sp_api::ApiError) {
		if self.stuck_at.replace(hash) == Some(hash) {
			log::debug!(target: LOG_TARGET, "State of {hash:?} still unavailable: {e}");
			return;
		}
		let number = self.chain.number(hash).ok().flatten().map(|n| n.to_string());
		log::error!(
			target: LOG_TARGET,
			"Cannot archive this branch: state unavailable at block #{} ({hash:?}): {e}",
			number.as_deref().unwrap_or("?"),
		);
	}

	/// Only missing runtime state on a finalized walk permits replacing the checkpoint.
	fn finalize(&mut self, hash: Block::Hash) -> bool {
		match self.follow(hash) {
			Ok(()) => {},
			Err(ImportError::Pruned) if self.seed(hash) => {},
			Err(_) => return false,
		}
		let known = self.archive.read().has_boundary(&hash);
		match known {
			Ok(true) => self.retain(hash),
			Ok(false) => true,
			Err(_) => false,
		}
	}

	fn watermarks(&self, finalized: Block::Hash) -> Option<BTreeMap<StreamId, u64>> {
		match self.client.runtime_api().outbound_up_to(finalized) {
			Ok(acks) => {
				Some(acks.into_iter().map(|(lane, pos)| (lane.data_stream(), pos.0)).collect())
			},
			Err(error) => {
				if !matches!(self.has_api(finalized), Ok(false)) {
					log::warn!(target: LOG_TARGET, "outbound_up_to at {finalized:?} failed: {error}");
				}
				None
			},
		}
	}

	/// Apply retention at `finalized`, if archived.
	fn retain(&self, finalized: Block::Hash) -> bool {
		let watermarks = self.watermarks(finalized);
		let result =
			self.archive
				.write()
				.retain(finalized, watermarks.as_ref(), self.archive_pruning);
		if let Err(e) = result {
			log::warn!(target: LOG_TARGET, "Archive retention failed: {e:?}");
			return false;
		}
		true
	}
}

enum ImportError {
	Pruned,
	Retry,
}

/// Where the archive starts on an empty store.
enum Origin<H> {
	/// The first block of the run of API-bearing blocks.
	Start(H),
	/// The run starts below the oldest block whose state is kept.
	Pruned,
}

/// Whether a runtime call failed because the block's state is gone, e.g. pruned.
fn state_unavailable(error: &sp_api::ApiError) -> bool {
	matches!(error, sp_api::ApiError::UnknownBlock(_))
}

/// Fetch missing history from our own peers for a seeded archive.
pub async fn run_backfill<Block, C, S, T>(
	client: Arc<C>,
	archive: Arc<RwLock<Archive<Block::Hash, S>>>,
	us: ParaId,
	transport: Arc<T>,
) where
	Block: BlockT,
	C: BlockchainEvents<Block>,
	S: ArchiveStore,
	T: Transport + ?Sized,
{
	let finality = client.finality_notification_stream();
	backfill_loop(&archive, us, &Rotating::new(transport), finality, || {
		Delay::new(Duration::from_secs(10))
	})
	.await
}

pub(crate) async fn backfill_loop<H, S, T, F>(
	archive: &RwLock<Archive<H, S>>,
	us: ParaId,
	transport: &Rotating<T>,
	finality: impl Stream + Unpin,
	retry: impl Fn() -> F,
) where
	H: Encode + Decode + Copy + Eq + std::fmt::Debug,
	S: ArchiveStore,
	T: Transport + ?Sized,
	F: Future,
{
	let mut finality = finality.fuse();
	while !finality.is_done() {
		// The archiver may install a checkpoint after the last finality notification.
		let anchor = archive.read().anchor();
		if let Ok(Some(at)) = anchor {
			backfill(archive, &at.hash, us, transport).await;
		}
		select! {
			_ = finality.next() => {},
			_ = retry().fuse() => {},
		}
		while let Some(Some(_)) = finality.next().now_or_never() {}
	}
}

/// Fetch one batch per seeded stream under the finalized root, working backwards from the
/// serving floor to the retained floor. A failed batch waits for the next round.
pub(crate) async fn backfill<H, S, T>(
	archive: &RwLock<Archive<H, S>>,
	finalized: &H,
	us: ParaId,
	transport: &Rotating<T>,
) where
	H: Encode + Decode + Copy + Eq + std::fmt::Debug,
	S: ArchiveStore,
	T: Transport + ?Sized,
{
	let (served, metrics) = {
		let archive = archive.read();
		(archive.served_at(finalized), archive.metrics())
	};
	let Some((under, streams)) = served else { return };
	for stream in streams {
		let range = archive.read().backfill_range(&stream);
		if range.is_empty() {
			continue;
		}
		let floor = range.end;
		// Each batch must end at the stored peaks so it can be verified and committed alone.
		let start = range.start.max(floor.saturating_sub(MAX_LEAVES_PER_RESPONSE));
		let Some((frontier, payloads)) =
			fetch_range(transport, us, stream, under, start, floor, &metrics).await
		else {
			log::debug!(target: LOG_TARGET, "No own peer served {stream:?} below {floor}");
			continue;
		};
		let mut archive = archive.write();
		if archive.backfill_range(&stream) != range {
			continue;
		}
		match archive.backfill(stream, &frontier, &payloads) {
			Ok(()) => log::info!(
				target: LOG_TARGET,
				"Backfilled {stream:?} from {} up to {floor}",
				frontier.leaf_count(),
			),
			Err(e) => log::warn!(target: LOG_TARGET, "Backfilling {stream:?} failed: {e:?}"),
		}
	}
	transport.next_round(us);
}

/// `stream`'s leaves from `start` up to `end` under `under`, with the frontier before the first.
/// If every peer has pruned below `start`, it starts from the lowest leaf one still holds.
async fn fetch_range<T: Transport + ?Sized>(
	transport: &T,
	us: ParaId,
	stream: StreamId,
	under: StreamsRoot,
	start: u64,
	end: u64,
	metrics: &Metrics,
) -> Option<(MmrFrontier, Vec<Vec<u8>>)> {
	let (mut at, mut frontier, mut payloads) = (start, None, Vec::new());
	while at < end {
		match fetch::fetch_range(
			transport,
			us,
			stream,
			under,
			MessagePosition(at),
			MAX_PAYLOAD_BYTES,
			None,
			metrics,
			FetchKind::Backfill,
		)
		.await
		{
			Ok(response) => {
				let taken = response.payloads.len().min((end - at) as usize);
				if taken == 0 {
					return None;
				}
				frontier.get_or_insert(response.frontier);
				payloads.extend(response.payloads.into_iter().take(taken));
				at += taken as u64;
			},
			Err(RequestError::Unserved { refusals }) if frontier.is_none() => {
				let lowest = refusals
					.iter()
					.filter_map(|(_, error)| match error {
						FetchError::OutsideHorizon { lowest } => Some(lowest.0),
						_ => None,
					})
					.min()?;
				if lowest <= at || lowest >= end {
					return None;
				}
				at = lowest;
			},
			Err(_) => return None,
		}
	}
	Some((frontier?, payloads))
}

#[cfg(test)]
mod tests {
	use super::*;

	use crate::tests::{channel, messages, payloads, Model};
	use cumulus_primitives_spec_messaging::{ConsumptionRecord, SPMS_ENGINE_ID};
	use cumulus_primitives_spec_messaging_protocol::{
		verify_messages, ConsumedStreams, OutChannelId,
	};
	use parking_lot::Mutex;
	use polkadot_core_primitives::Hash;
	use sc_client_api::{in_mem::Blockchain, BlockImportNotification, NewBlockState};
	use sc_utils::mpsc::tracing_unbounded;
	use sp_runtime::{generic::DigestItem, testing::Header};

	type Block = sp_runtime::generic::Block<Header, sp_runtime::OpaqueExtrinsic>;
	type Sends = Vec<(StreamId, Vec<Vec<u8>>)>;
	type Acks = BTreeMap<OutChannelId, MessagePosition>;

	#[derive(Clone, Default)]
	struct Runtime {
		sends: Arc<Mutex<BTreeMap<Hash, Sends>>>,
		acks: Arc<Mutex<BTreeMap<Hash, Acks>>>,
		read_error: Arc<Mutex<Option<(Hash, bool)>>>,
		frontiers: Vec<(StreamId, MmrFrontier)>,
	}

	sp_api::mock_impl_runtime_apis! {
		impl SpecMsgApi<Block> for Runtime {
			#[advanced]
			fn outbound_messages(&self, at: Hash) -> Result<Sends, sp_api::ApiError> {
				if let Some((hash, pruned)) = *self.read_error.lock() {
					if hash == at {
						let error = if pruned {
							sp_blockchain::Error::UnknownBlock("state discarded".into())
						} else {
							sp_blockchain::Error::Backend("read failed".into())
						};
						return Err(error.into());
					}
				}
				Ok(self.sends.lock().get(&at).cloned().unwrap_or_default())
			}
			fn outbound_frontiers(&self) -> Vec<(StreamId, MmrFrontier)> { self.frontiers.clone() }
			#[advanced]
			fn outbound_up_to(&self, at: Hash) -> Result<Acks, sp_api::ApiError> {
				self.acks.lock().get(&at).cloned().ok_or_else(|| {
					sp_blockchain::Error::UnknownBlock(format!("{at:?}")).into()
				})
			}
			fn consumed_streams() -> ConsumedStreams { unreachable!() }
			fn consumption_record() -> ConsumptionRecord { unreachable!() }
		}
	}

	impl ProvideRuntimeApi<Block> for Runtime {
		type Api = Self;
		fn runtime_api(&self) -> sp_api::ApiRef<'_, Self> {
			self.clone().into()
		}
	}

	#[test]
	fn worker_serves_never_best_siblings_from_startup_and_notifications() {
		let chain = Blockchain::<Block>::new();
		let runtime = Arc::new(Runtime::default());
		let archive = Arc::new(RwLock::new(Archive::open(crate::MemoryStore::default())));
		let genesis = Header::new_from_number(0);
		chain
			.insert(genesis.hash(), genesis.clone(), None, None, NewBlockState::Final, true)
			.unwrap();
		let stream = channel(2000);
		let insert = |tag, state| {
			let sends = vec![(stream, payloads(tag, 1))];
			let root = Model::default().send(&sends);
			let mut header = Header::new_from_number(1);
			header.parent_hash = genesis.hash();
			header.digest.push(DigestItem::Consensus(SPMS_ENGINE_ID, root.encode()));
			runtime.sends.lock().insert(header.hash(), sends);
			chain.insert(header.hash(), header.clone(), None, None, state, true).unwrap();
			(header, root)
		};
		let (_, best) = insert(1, NewBlockState::Best);
		let (_, startup) = insert(2, NewBlockState::Normal);
		let (tx, imports) = tracing_unbounded("archive-imports", 8);
		let (_final_tx, finality) = tracing_unbounded("archive-finality", 8);
		let (unpin, mut unpins) = tracing_unbounded("archive-unpin", 8);
		let worker = Archiver {
			chain: &chain,
			client: runtime.clone(),
			archive: archive.clone(),
			archive_pruning: ARCHIVE_PRUNING,
			stuck_at: None,
		};
		futures::executor::block_on(async {
			let run = worker.run(imports, finality);
			futures::pin_mut!(run);
			assert!(futures::poll!(&mut run).is_pending());
			let (header, live) = insert(3, NewBlockState::Normal);
			let hash = header.hash();
			*runtime.read_error.lock() = Some((hash, false));
			tx.unbounded_send(BlockImportNotification::new(
				header.hash(),
				sp_consensus::BlockOrigin::NetworkBroadcast,
				header,
				false,
				None,
				unpin.clone(),
			))
			.unwrap();
			assert!(futures::poll!(&mut run).is_pending());
			assert!(futures::poll!(unpins.next()).is_pending());
			assert!(!archive.read().contains(&hash));
			*runtime.read_error.lock() = None;
			let (wake, _) = insert(4, NewBlockState::Normal);
			tx.unbounded_send(BlockImportNotification::new(
				wake.hash(),
				sp_consensus::BlockOrigin::NetworkBroadcast,
				wake,
				false,
				None,
				unpin,
			))
			.unwrap();
			assert!(futures::poll!(&mut run).is_pending());
			assert!(archive.read().contains(&hash));
			let mut released = std::iter::from_fn(|| unpins.next().now_or_never().flatten());
			assert!(released.any(|message| {
				matches!(message, sc_client_api::UnpinWorkerMessage::Unpin(at) if at == hash)
			}));
			drop(tx);
			run.await;
			for (tag, root) in [(1, best), (2, startup), (3, live)] {
				let request = messages(stream, 0, root, u32::MAX);
				let response = archive.read().serve_messages(&request, u32::MAX).unwrap();
				verify_messages(&request, &response).unwrap();
				assert_eq!(crate::tests::payloads_of(response), payloads(tag, 1));
			}
		});
	}

	#[test]
	fn only_pruned_finalized_ancestry_replaces_a_populated_checkpoint() {
		let chain = Blockchain::<Block>::new();
		let genesis = Header::new_from_number(0);
		let first = genesis.hash();
		chain.insert(first, genesis, None, None, NewBlockState::Final, true).unwrap();
		let mut gap = Header::new_from_number(1);
		gap.parent_hash = first;
		let missing = gap.hash();
		chain.insert(missing, gap, None, None, NewBlockState::Best, true).unwrap();
		let mut next = Header::new_from_number(2);
		next.parent_hash = missing;
		let hash = next.hash();

		let store = Arc::new(crate::MemoryStore::default());
		let client = Arc::new(Runtime::default());
		let archive = Arc::new(RwLock::new(Archive::open(store.clone())));
		let mut worker = Archiver {
			chain: &chain,
			client: client.clone(),
			archive,
			archive_pruning: ARCHIVE_PRUNING,
			stuck_at: None,
		};
		assert!(worker.finalize(first));
		*client.read_error.lock() = Some((missing, true));
		assert!(matches!(worker.follow(missing), Err(ImportError::Pruned)));
		assert_eq!(worker.archive.read().anchor().unwrap().unwrap().hash, first);

		chain.insert(hash, next, None, None, NewBlockState::Final, true).unwrap();
		*client.read_error.lock() = Some((missing, false));
		assert!(!worker.finalize(hash));
		assert!(worker.archive.read().contains(&first));
		*client.read_error.lock() = Some((missing, true));
		assert!(worker.finalize(hash));
		let reopened = Archive::open(store);
		assert_eq!(reopened.anchor().unwrap().unwrap().hash, hash);
		assert!(!reopened.contains(&first));
	}

	#[test]
	fn startup_recovers_a_pruned_gap_before_the_first_archived_finality() {
		let chain = Blockchain::<Block>::new();
		let store = Arc::new(crate::MemoryStore::default());
		let mut first = Header::new_from_number(0);
		let stream = channel(2000);
		let leaves = payloads(1, 2);
		let mut model = Model::default();
		let sends = vec![(stream, leaves[..1].to_vec())];
		let old_root = model.send(&sends);
		first.digest.push(DigestItem::Consensus(SPMS_ENGINE_ID, old_root.encode()));
		Archive::open(store.clone())
			.import_block(first.hash(), first.parent_hash, 0, sends, Some(old_root))
			.unwrap();
		let mut gap = Header::new_from_number(1);
		gap.parent_hash = first.hash();
		chain
			.insert(first.hash(), first, None, None, NewBlockState::Final, true)
			.unwrap();
		let root = model.send(&[(stream, leaves[1..].to_vec())]);
		gap.digest.push(DigestItem::Consensus(SPMS_ENGINE_ID, root.encode()));
		let missing = gap.hash();
		chain.insert(missing, gap, None, None, NewBlockState::Best, true).unwrap();
		let mut finalized = Header::new_from_number(2);
		finalized.parent_hash = missing;
		let hash = finalized.hash();
		chain.insert(hash, finalized, None, None, NewBlockState::Final, true).unwrap();

		let client = Arc::new(Runtime {
			frontiers: vec![(stream, crate::tests::frontier_at(&leaves, leaves.len()))],
			..Default::default()
		});
		*client.read_error.lock() = Some((missing, true));
		let archive = Arc::new(RwLock::new(Archive::open(store)));
		let worker = Archiver {
			chain: &chain,
			client,
			archive: archive.clone(),
			archive_pruning: ARCHIVE_PRUNING,
			stuck_at: None,
		};
		let (tx, imports) = tracing_unbounded("archive-imports", 8);
		let (_final_tx, finality) = tracing_unbounded("archive-finality", 8);
		drop(tx);
		futures::executor::block_on(worker.run(imports, finality));
		let archive = archive.read();
		assert_eq!(archive.served_at(&hash), Some((root, vec![stream])));
		assert_eq!(archive.backfill_range(&stream), 0..2);
		assert!(matches!(
			archive.serve_messages(&messages(stream, 0, old_root, 0), 0),
			Err(FetchError::UnknownRoot)
		));
	}

	#[test]
	fn only_a_successful_finalized_read_stops_backfill() {
		let chain = Blockchain::<Block>::new();
		let genesis = Header::new_from_number(0);
		let hash = genesis.hash();
		chain.insert(hash, genesis, None, None, NewBlockState::Final, true).unwrap();
		let lane = OutChannelId { recipient: 2000.into(), domain: 0, num: 0 };
		let stream = lane.data_stream();
		let frontier = crate::tests::frontier_at(&payloads(1, 3), 3);
		let client =
			Arc::new(Runtime { frontiers: vec![(stream, frontier)], ..Default::default() });
		let archive = Arc::new(RwLock::new(Archive::open(crate::MemoryStore::default())));
		let mut worker = Archiver {
			chain: &chain,
			client: client.clone(),
			archive: archive.clone(),
			archive_pruning: ARCHIVE_PRUNING,
			stuck_at: None,
		};

		client.acks.lock().insert(hash, [(lane, MessagePosition(1))].into());
		assert!(worker.seed(hash));
		assert_eq!(archive.read().backfill_range(&stream), 0..3);
		assert!(worker.finalize(hash));
		assert_eq!(archive.read().backfill_range(&stream), 1..3);

		let mut next = Header::new_from_number(1);
		next.parent_hash = hash;
		let finalized = next.hash();
		chain.insert(finalized, next, None, None, NewBlockState::Final, true).unwrap();
		assert!(worker.finalize(finalized));
		assert_eq!(archive.read().backfill_range(&stream), 1..3);
		client.acks.lock().insert(finalized, BTreeMap::new());
		assert!(worker.finalize(finalized));
		assert!(archive.read().backfill_range(&stream).is_empty());
	}

	#[test]
	fn the_worker_applies_the_configured_archive_window() -> Result<(), crate::ArchiveError> {
		let chain = Blockchain::<Block>::new();
		let mut worker = Archiver {
			chain: &chain,
			client: Arc::new(Runtime::default()),
			archive: Arc::new(RwLock::new(Archive::open(crate::MemoryStore::default()))),
			archive_pruning: 1,
			stuck_at: None,
		};
		let first = Hash::repeat_byte(1);
		let second = Hash::repeat_byte(2);
		worker.archive.write().import_block(first, Hash::zero(), 1, vec![], None)?;
		worker.archive.write().import_block(second, first, 2, vec![], None)?;
		assert!(worker.retain(second));
		assert!(worker.archive.read().contains(&first));
		worker.archive_pruning = 0;
		assert!(worker.retain(second));
		assert!(!worker.archive.read().contains(&first));
		Ok(())
	}

	#[test]
	fn retention_uses_only_the_ack_at_the_finalized_sender_block() {
		let chain = Blockchain::<Block>::new();
		let client = Arc::new(Runtime::default());
		let archive = Arc::new(RwLock::new(Archive::open(crate::MemoryStore::default())));
		let worker = Archiver {
			chain: &chain,
			client: client.clone(),
			archive: archive.clone(),
			archive_pruning: ARCHIVE_PRUNING,
			stuck_at: None,
		};
		let lane = OutChannelId { recipient: 2000.into(), domain: 0, num: 1 };
		let stream = lane.data_stream();
		let finalized = Hash::repeat_byte(1);
		let best = Hash::repeat_byte(2);
		let sends = vec![(stream, payloads(1, 5))];
		let root = Model::default().send(&sends);
		archive
			.write()
			.import_block(finalized, Hash::zero(), 1, sends, Some(root))
			.unwrap();
		archive.write().import_block(best, finalized, 2, vec![], None).unwrap();
		client.acks.lock().insert(best, [(lane, MessagePosition(5))].into());

		assert!(worker.retain(finalized));
		let request = messages(stream, 0, root, u32::MAX);
		assert_eq!(
			crate::tests::payloads_of(archive.read().serve_messages(&request, u32::MAX).unwrap())
				.len(),
			5
		);

		client.acks.lock().insert(finalized, [(lane, MessagePosition(2))].into());
		assert!(worker.retain(finalized));
		assert_eq!(
			archive.read().serve_messages(&request, u32::MAX),
			Err(FetchError::OutsideHorizon { lowest: MessagePosition(2) })
		);
		let request = messages(stream, 2, root, u32::MAX);
		let reply = archive.read().serve_messages(&request, u32::MAX).unwrap();
		verify_messages(&request, &reply).unwrap();
		assert_eq!(crate::tests::payloads_of(reply), payloads(1, 5)[2..]);
	}

	#[test]
	fn pruned_state_is_told_apart_from_other_runtime_call_failures() {
		// What a runtime call at a block whose state the database discarded fails with.
		let pruned: sp_api::ApiError =
			sp_blockchain::Error::UnknownBlock("State already discarded for 0x01".into()).into();
		assert!(state_unavailable(&pruned));
		let other: sp_api::ApiError = sp_blockchain::Error::Backend("io".into()).into();
		assert!(!state_unavailable(&other));
	}
}
