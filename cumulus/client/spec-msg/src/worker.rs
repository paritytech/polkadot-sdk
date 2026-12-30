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
//! - **Every imported block:** archive its sends against its parent, during major sync too. Only an
//!   empty archive skips blocks while finality is more than `MAX_FINALITY_LAG` behind, and starts
//!   at the next finalized block.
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
	relay::{finalized_ring, FinalizedRing},
	store::ArchiveStore,
	LOG_TARGET,
};
use codec::{Decode, Encode};
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{
	streams_root::read_streams_root, MessagePosition, MmrFrontier, StreamId, StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::{FetchError, SpecMsgApi};
use cumulus_relay_chain_interface::RelayChainInterface;
use futures::{
	future::{Fuse, FusedFuture},
	select, Future, FutureExt, Stream, StreamExt,
};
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

/// Match the client's forced canonicalization delay. Beyond it, unfinalized states may already have
/// been pruned.
const MAX_FINALITY_LAG: u64 = 4_096;

/// Keep `archive` in step with `client` until the client's notification streams end. Calls the
/// runtime and the store synchronously; spawn it as a blocking task.
pub async fn run_archiver<Block, C, S>(
	client: Arc<C>,
	backend: Arc<impl Backend<Block>>,
	archive: Arc<RwLock<Archive<Block::Hash, S>>>,
	archive_pruning: u64,
	para_id: ParaId,
	relay: Arc<dyn RelayChainInterface>,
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
	Archiver { client, chain: backend.blockchain(), archive, archive_pruning }
		.run(imports, finality, || {
			ring_with_timeout(
				finalized_ring::<Block>(&*relay, para_id),
				Delay::new(Duration::from_secs(10)),
			)
		})
		.await;
}

// A hung relay request must leave room for a later retry.
async fn ring_with_timeout(
	request: impl Future<Output = Option<FinalizedRing>>,
	timeout: impl Future<Output = ()>,
) -> Option<FinalizedRing> {
	select! {
		view = request.fuse() => view,
		_ = timeout.fuse() => {
			log::debug!(
				target: LOG_TARGET,
				"Relay ring lookup timed out, deferring archive pruning"
			);
			None
		},
	}
}

struct Archiver<'a, Block: BlockT, C, S> {
	chain: &'a dyn BlockchainBackend<Block>,
	client: Arc<C>,
	archive: Arc<RwLock<Archive<Block::Hash, S>>>,
	archive_pruning: u64,
}

impl<Block, C, S> Archiver<'_, Block, C, S>
where
	Block: BlockT,
	C: ProvideRuntimeApi<Block>,
	C::Api: SpecMsgApi<Block>,
	S: ArchiveStore,
{
	async fn run<F: Future<Output = Option<FinalizedRing>> + Send>(
		mut self,
		imports: ImportNotifications<Block>,
		finality: FinalityNotifications<Block>,
		lookup: impl Fn() -> F,
	) {
		let mut imports = imports.fuse();
		let mut finality = finality.fuse();
		// A fresh node's best block is genesis. Wait for its first import instead: a warp-synced
		// node would archive genesis and then find every block after it without state, and never
		// seed.
		let mut retry_leaves = true;
		let mut refresh = false;
		let mut ring = None;
		let pending = Fuse::terminated();
		futures::pin_mut!(pending);
		let mut pending_import: Option<sc_client_api::BlockImportNotification<Block>> = None;
		loop {
			if retry_leaves {
				let info = self.chain.info();
				retry_leaves = false;
				if !info.best_number.is_zero() {
					refresh = self.finalize(info.finalized_hash, ring.take());
					let failed = self.follow_heads(&mut pending_import);
					retry_leaves = failed || !refresh;
				}
			}
			if refresh {
				refresh = false;
				let due = self.archive.read().needs_ring(self.archive_pruning);
				match due {
					Ok(true) if pending.is_terminated() => pending.set(lookup().fuse()),
					Ok(false) => pending.set(Fuse::terminated()),
					Err(e) => {
						log::warn!(target: LOG_TARGET, "Archive retention check failed: {e:?}");
						retry_leaves = true;
					},
					_ => {},
				}
			}
			select! {
				view = pending => ring = view,
				import = imports.next() => {
					let Some(import) = import else { return };
					if self.follow(import.hash).is_err() {
						// Keep the first failed import's pin until a retry succeeds.
						pending_import.get_or_insert(import);
						retry_leaves = true;
					}
				},
				finalized = finality.next() => {
					let Some(notification) = finalized else { return };
					refresh = self.finalize(notification.hash, ring.take());
					retry_leaves |= !refresh;
				},
			}
		}
	}

	/// Follow the failed import, if any, and every leaf. Returns whether any of them failed.
	fn follow_heads(
		&mut self,
		pending_import: &mut Option<sc_client_api::BlockImportNotification<Block>>,
	) -> bool {
		*pending_import = pending_import.take().filter(|import| self.follow(import.hash).is_err());
		let leaves = match self.chain.leaves() {
			Ok(leaves) => leaves,
			Err(e) => {
				log::warn!(target: LOG_TARGET, "Cannot enumerate archive heads: {e}");
				return true;
			},
		};
		let mut failed = pending_import.is_some();
		for hash in leaves {
			failed |= self.follow(hash).is_err();
		}
		failed
	}

	fn has_api(&self, hash: Block::Hash) -> Result<bool, sp_api::ApiError> {
		self.client.runtime_api().has_api::<dyn SpecMsgApi<Block>>(hash)
	}

	/// Walk back to archived state, then read the missing blocks parent first. On an empty archive
	/// the same walk finds the first block with the API.
	fn follow(&mut self, target: Block::Hash) -> Result<(), ImportError> {
		if self.archive.read().has_boundary(&target).map_err(|_| ImportError::Retry)? {
			return Ok(());
		}
		let mut checkpoint = None;
		if self.archive.read().is_empty().map_err(|_| ImportError::Retry)? {
			if !self.has_api(target).map_err(|_| ImportError::Retry)? {
				return Ok(());
			}
			let info = self.chain.info();
			let finalized = info.finalized_hash;
			let best = info.best_number.saturated_into::<u64>();
			let lag = best.saturating_sub(info.finalized_number.saturated_into());
			if target != finalized && lag > MAX_FINALITY_LAG {
				// The states back to the finalized block can be pruned. Wait for finality to seed
				// the archive; older messages come from our own peers.
				return Ok(());
			}
			if target != finalized && matches!(self.has_api(finalized), Ok(false)) {
				// Activation can occur independently on siblings above this common ancestor.
				self.import(finalized)?;
				if !self.retain(finalized, None) {
					return Err(ImportError::Retry);
				}
			} else {
				checkpoint = Some(finalized);
			}
		}
		let Ok(anchor) = self.archive.read().anchor() else { return Err(ImportError::Retry) };
		let mut path = Vec::new();
		let mut hash = target;
		loop {
			let Ok(Some(header)) = self.chain.header(hash) else { return Err(ImportError::Retry) };
			if anchor.is_some_and(|at| (*header.number()).saturated_into::<u64>() <= at.number) {
				return Ok(());
			}
			path.push(hash);
			if header.number().is_zero() {
				break;
			}
			hash = *header.parent_hash();
			let stop = match checkpoint {
				Some(finalized) => match self.has_api(hash) {
					Ok(has_api) => !has_api,
					// Seeding establishes an anchor. Restart the walk against that boundary.
					Err(e) if state_unavailable(&e) && self.seed(finalized) => {
						return self.follow(target)
					},
					Err(e) if state_unavailable(&e) => return Err(ImportError::Retry),
					Err(e) => {
						log::warn!(
							target: LOG_TARGET,
							"Cannot build the spec-msg archive: runtime version at {hash:?} \
							 unavailable: {e}",
						);
						return Err(ImportError::Retry);
					},
				},
				None => {
					self.archive.read().has_boundary(&hash).map_err(|_| ImportError::Retry)? ||
						(anchor.is_none() &&
							self.archive
								.read()
								.is_origin_parent(&hash, (*header.number()).saturated_into()))
				},
			};
			if stop {
				break;
			}
		}
		path.into_iter().rev().try_for_each(|hash| self.import(hash))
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
		let number = *header.number();
		let read_error = |operation: &str, e: sp_api::ApiError| {
			if state_unavailable(&e) {
				log::warn!(target: LOG_TARGET, "State of #{number} {hash:?} unavailable: {e}");
				ImportError::Pruned
			} else {
				log::warn!(target: LOG_TARGET, "{operation} at {hash:?} failed: {e}");
				ImportError::Retry
			}
		};
		let sends = if self.has_api(hash).map_err(|e| read_error("Runtime version lookup", e))? {
			self.client
				.runtime_api()
				.outbound_messages(hash)
				.map_err(|e| read_error("outbound_messages", e))?
		} else {
			Vec::new()
		};
		let committed = read_streams_root(header.digest());
		let sent: usize = sends.iter().map(|(_, payloads)| payloads.len()).sum();
		let result = self.archive.write().import_block(
			hash,
			*header.parent_hash(),
			number.saturated_into(),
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
				"Archived block #{number} {hash:?}: {sent} sends, committing {committed:?}",
			);
		}
		Ok(())
	}

	/// Only missing runtime state on a finalized walk permits replacing the checkpoint.
	fn finalize(&mut self, hash: Block::Hash, ring: Option<FinalizedRing>) -> bool {
		match self.follow(hash) {
			Ok(()) => {},
			Err(ImportError::Pruned) if self.seed(hash) => return self.retain(hash, None),
			Err(_) => return false,
		}
		let known = self.archive.read().has_boundary(&hash);
		match known {
			Ok(true) => self.retain(hash, ring.as_ref()),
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
	fn retain(&self, finalized: Block::Hash, ring: Option<&FinalizedRing>) -> bool {
		let watermarks = self.watermarks(finalized);
		let result =
			self.archive
				.write()
				.retain(finalized, watermarks.as_ref(), self.archive_pruning, ring);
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
/// Where every peer refuses, it starts over from the lowest leaf one still holds. Only a peer's
/// first floor counts, and only if it advances the range, so a bad peer cannot hold up the others.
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
	let mut floors = BTreeMap::new();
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
			Err(RequestError::Unserved { refusals }) => {
				for (peer, error) in refusals {
					if let FetchError::OutsideHorizon { lowest } = error {
						floors.entry(peer).or_insert(lowest.0);
					}
				}
				at = *floors.values().filter(|floor| (at + 1..end).contains(floor)).min()?;
				(frontier, payloads) = (None, Vec::new());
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
		};
		futures::executor::block_on(async {
			let run = worker
				.run(imports, finality, || async { panic!("fresh archive queried the relay") });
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
		};
		assert!(worker.finalize(first, None));
		*client.read_error.lock() = Some((missing, true));
		assert!(matches!(worker.follow(missing), Err(ImportError::Pruned)));
		assert_eq!(worker.archive.read().anchor().unwrap().unwrap().hash, first);

		chain.insert(hash, next, None, None, NewBlockState::Final, true).unwrap();
		*client.read_error.lock() = Some((missing, false));
		assert!(!worker.finalize(hash, None));
		assert!(worker.archive.read().contains(&first));
		*client.read_error.lock() = Some((missing, true));
		assert!(worker.finalize(hash, None));
		let reopened = Archive::open(store);
		assert_eq!(reopened.anchor().unwrap().unwrap().hash, hash);
		assert!(!reopened.contains(&first));
	}

	#[test]
	fn an_empty_archive_waits_for_finality_during_a_sync() {
		let chain = Blockchain::<Block>::new();
		let mut parent = Default::default();
		let mut insert = |number, state| {
			let mut header = Header::new_from_number(number);
			header.parent_hash = parent;
			parent = header.hash();
			chain.insert(parent, header, None, None, state, true).unwrap();
			parent
		};
		insert(0, NewBlockState::Final);
		let synced: Vec<_> = (1..=MAX_FINALITY_LAG + 1)
			.map(|number| insert(number, NewBlockState::Best))
			.collect();
		let mut worker = Archiver {
			chain: &chain,
			client: Arc::new(Runtime::default()),
			archive: Arc::new(RwLock::new(Archive::open(crate::MemoryStore::default()))),
			archive_pruning: ARCHIVE_PRUNING,
		};
		assert!(worker.follow(*synced.last().unwrap()).is_ok());
		assert!(worker.archive.read().is_empty().unwrap());

		let finalized = insert(MAX_FINALITY_LAG + 2, NewBlockState::Final);
		let above = [3, 4].map(|n| insert(MAX_FINALITY_LAG + n, NewBlockState::Best));
		assert!(worker.finalize(finalized, None));
		assert_eq!(worker.archive.read().anchor().unwrap().unwrap().hash, finalized);
		// The next import archives the blocks skipped above the finalized one.
		assert!(worker.follow(above[1]).is_ok());
		assert!(above.iter().all(|hash| worker.archive.read().contains(hash)));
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
		};
		let (tx, imports) = tracing_unbounded("archive-imports", 8);
		let (_final_tx, finality) = tracing_unbounded("archive-finality", 8);
		drop(tx);
		futures::executor::block_on(
			worker.run(imports, finality, || async { panic!("fresh archive queried the relay") }),
		);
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
		};

		client.acks.lock().insert(hash, [(lane, MessagePosition(1))].into());
		assert!(worker.seed(hash));
		assert_eq!(archive.read().backfill_range(&stream), 0..3);
		assert!(worker.finalize(hash, None));
		assert_eq!(archive.read().backfill_range(&stream), 1..3);

		let mut next = Header::new_from_number(1);
		next.parent_hash = hash;
		let finalized = next.hash();
		chain.insert(finalized, next, None, None, NewBlockState::Final, true).unwrap();
		assert!(worker.finalize(finalized, None));
		assert_eq!(archive.read().backfill_range(&stream), 1..3);
		client.acks.lock().insert(finalized, BTreeMap::new());
		assert!(worker.finalize(finalized, None));
		assert!(archive.read().backfill_range(&stream).is_empty());
	}

	#[test]
	fn a_pending_ring_lookup_allows_imports_finality_and_channel_pruning() {
		use sc_client_api::{FinalityNotification, FinalizeSummary};
		let chain = Blockchain::<Block>::new();
		let client = Arc::new(Runtime::default());
		let archive = Arc::new(RwLock::new(Archive::open(crate::MemoryStore::default())));
		let lane = OutChannelId { recipient: 2000.into(), domain: 0, num: 1 };
		let stream = lane.data_stream();
		let sends = vec![(stream, payloads(1, 2))];
		let root = Model::default().send(&sends);
		let mut first = Header::new_from_number(0);
		first.digest.push(DigestItem::Consensus(SPMS_ENGINE_ID, root.encode()));
		client.sends.lock().insert(first.hash(), sends);
		let mut second = Header::new_from_number(1);
		second.parent_hash = first.hash();
		let mut third = Header::new_from_number(2);
		third.parent_hash = second.hash();
		for h in [&first, &second, &third] {
			chain
				.insert(h.hash(), h.clone(), None, None, NewBlockState::Final, true)
				.unwrap();
		}
		let worker = Archiver {
			chain: &chain,
			client: client.clone(),
			archive: archive.clone(),
			archive_pruning: 1,
		};
		let (tx, imports) = tracing_unbounded("archive-imports", 8);
		let (final_tx, finality) = tracing_unbounded("archive-finality", 8);
		let (unpin, _unpins) = tracing_unbounded("archive-unpin", 8);
		let (reply, answers) = async_channel::unbounded();
		let (expire, timeout) = async_channel::unbounded();
		let requests = std::cell::Cell::new(0);
		futures::executor::block_on(async {
			let run = worker.run(imports, finality, || {
				requests.set(requests.get() + 1);
				ring_with_timeout(async { answers.recv().await.unwrap() }, async {
					timeout.recv().await.unwrap()
				})
			});
			futures::pin_mut!(run);
			assert!(futures::poll!(&mut run).is_pending());
			assert_eq!(requests.get(), 1);
			let mut next = Header::new_from_number(3);
			next.parent_hash = third.hash();
			let hash = next.hash();
			chain
				.insert(hash, next.clone(), None, None, NewBlockState::Final, true)
				.unwrap();
			tx.unbounded_send(BlockImportNotification::new(
				hash,
				sp_consensus::BlockOrigin::NetworkBroadcast,
				next.clone(),
				true,
				None,
				unpin.clone(),
			))
			.unwrap();
			assert!(futures::poll!(&mut run).is_pending());
			assert!(archive.read().contains(&hash));
			client.acks.lock().insert(hash, [(lane, MessagePosition(1))].into());
			let finalize = || {
				final_tx
					.unbounded_send(FinalityNotification::from_summary(
						FinalizeSummary {
							header: next.clone(),
							finalized: vec![hash],
							stale_blocks: vec![],
						},
						unpin.clone(),
					))
					.unwrap()
			};
			finalize();
			assert!(futures::poll!(&mut run).is_pending());
			assert_eq!(requests.get(), 1);
			assert_eq!(archive.read().anchor().unwrap().unwrap().hash, hash);
			assert_eq!(
				archive.read().serve_messages(&messages(stream, 0, root, 0), 0),
				Err(FetchError::OutsideHorizon { lowest: MessagePosition(1) })
			);
			assert!(archive.read().contains(&first.hash()));
			expire.try_send(()).unwrap();
			assert!(futures::poll!(&mut run).is_pending());
			finalize();
			assert!(futures::poll!(&mut run).is_pending());
			assert_eq!(requests.get(), 2);
			assert!(archive.read().contains(&first.hash()));
			reply.try_send(Some(FinalizedRing { covered: 3, roots: vec![root] })).unwrap();
			assert!(futures::poll!(&mut run).is_pending());
			finalize();
			assert!(futures::poll!(&mut run).is_pending());
			assert!(!archive.read().contains(&first.hash()));
			assert!(!archive.read().contains(&second.hash()));
			assert!(archive.read().contains(&third.hash()));
			assert_eq!(requests.get(), 2);
		});
	}

	#[test]
	fn the_worker_applies_the_configured_archive_window() -> Result<(), crate::ArchiveError> {
		let chain = Blockchain::<Block>::new();
		let mut worker = Archiver {
			chain: &chain,
			client: Arc::new(Runtime::default()),
			archive: Arc::new(RwLock::new(Archive::open(crate::MemoryStore::default()))),
			archive_pruning: 1,
		};
		let first = Hash::repeat_byte(1);
		let second = Hash::repeat_byte(2);
		worker.archive.write().import_block(first, Hash::zero(), 1, vec![], None)?;
		worker.archive.write().import_block(second, first, 2, vec![], None)?;
		assert!(worker.retain(second, crate::tests::EMPTY_RING));
		assert!(worker.archive.read().contains(&first));
		worker.archive_pruning = 0;
		assert!(worker.retain(second, crate::tests::EMPTY_RING));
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

		assert!(worker.retain(finalized, crate::tests::EMPTY_RING));
		let request = messages(stream, 0, root, u32::MAX);
		assert_eq!(
			crate::tests::payloads_of(archive.read().serve_messages(&request, u32::MAX).unwrap())
				.len(),
			5
		);

		client.acks.lock().insert(finalized, [(lane, MessagePosition(2))].into());
		assert!(worker.retain(finalized, crate::tests::EMPTY_RING));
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
