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

//! The receiver's ties to the own chain and the relay chain.
//!
//! - [`run_receiver`]: per relay best block, pass each source's newest included root to
//!   [`Receiver::on_root`] until it settles, one round per source at a time; prune on finality. The
//!   loop never waits on the network.
//! - [`provider`]: the collator's [`SpecMsgProvider`].
//!
//! Idle without `SpecMsgApi` or `ParachainHost` v17.

use crate::{
	fetch::Transport,
	receiver::{ChainView, Receiver, SourceWants},
	relay::{answered_newest_included_provides, recent_provides, relay_has_api},
	LOG_TARGET,
};
use cumulus_client_collator::service::{SpecMsgInputs, SpecMsgProvider};
use cumulus_primitives_core::{CumulusDigestItem, ParaId};
use cumulus_primitives_spec_messaging::{ConsumptionRecord, StreamsRoot};
use cumulus_primitives_spec_messaging_protocol::{MessagingInherentData, SpecMsgApi};
use cumulus_relay_chain_interface::{PHash, RelayChainInterface};
use futures::{select, stream::FuturesUnordered, Stream, StreamExt};
use futures_timer::Delay;
use sc_client_api::BlockchainEvents;
use sp_api::{ApiExt, ProvideRuntimeApi};
use sp_blockchain::HeaderBackend;
use sp_runtime::traits::{Block as BlockT, Header as HeaderT};
use std::{
	collections::{BTreeMap, HashSet},
	marker::PhantomData,
	sync::Arc,
	time::Duration,
};

/// How long a submission waits for lifts missing from the pool. The collator submits one segment
/// at a time, so a slow peer must not hold up the next block.
const LIFT_FETCH_TIMEOUT: Duration = Duration::from_secs(1);

/// The consumption view at `at`, or `None` if its runtime has no `SpecMsgApi`. `Err` if the
/// runtime cannot be asked.
pub fn chain_view<Block, C>(client: &C, at: Block::Hash) -> Result<Option<ChainView>, ()>
where
	Block: BlockT,
	C: ProvideRuntimeApi<Block>,
	C::Api: SpecMsgApi<Block>,
{
	let api = client.runtime_api();
	let failed = |e| log::warn!(target: LOG_TARGET, "Consumption view at {at:?} failed: {e}");
	if !api.has_api::<dyn SpecMsgApi<Block>>(at).map_err(failed)? {
		return Ok(None);
	}
	api.consumed_streams(at)
		.map(|consumed| Some(ChainView::new(consumed)))
		.map_err(failed)
}

/// The consumption record of block `at`; empty if its runtime has no `SpecMsgApi`.
pub fn consumption_record<Block, C>(
	client: &C,
	at: Block::Hash,
) -> Result<ConsumptionRecord, String>
where
	Block: BlockT,
	C: ProvideRuntimeApi<Block>,
	C::Api: SpecMsgApi<Block>,
{
	let api = client.runtime_api();
	if !api.has_api::<dyn SpecMsgApi<Block>>(at).map_err(|e| e.to_string())? {
		return Ok(ConsumptionRecord::default());
	}
	api.consumption_record(at).map_err(|e| e.to_string())
}

/// What the receiver loop reads from the own chain and the relay chain.
#[async_trait::async_trait]
pub(crate) trait Chains: Send + Sync {
	/// The consumption view at the own chain's best block; `None` without `SpecMsgApi`.
	fn view(&self) -> Option<ChainView>;

	/// `source`'s newest included root as of relay block `head`. `Ok(None)` is the relay runtime
	/// answering that it has none; `Err` when it did not answer, e.g. the call failed or the
	/// runtime lacks the API.
	async fn root(&self, head: PHash, source: ParaId) -> Result<Option<StreamsRoot>, ()>;

	async fn recent_provides(&self, at: PHash, source: ParaId) -> Result<Vec<StreamsRoot>, String>;
}

/// [`Chains`] read from the node's client and relay chain interface.
struct ClientChains<Block, C> {
	client: Arc<C>,
	relay: Arc<dyn RelayChainInterface>,
	_block: PhantomData<fn() -> Block>,
}

#[async_trait::async_trait]
impl<Block, C> Chains for ClientChains<Block, C>
where
	Block: BlockT,
	C: ProvideRuntimeApi<Block> + HeaderBackend<Block> + Send + Sync,
	C::Api: SpecMsgApi<Block>,
{
	fn view(&self) -> Option<ChainView> {
		chain_view(&*self.client, self.client.info().best_hash).ok().flatten()
	}

	async fn root(&self, head: PHash, source: ParaId) -> Result<Option<StreamsRoot>, ()> {
		if !relay_has_api(&*self.relay, head).await {
			return Err(());
		}
		answered_newest_included_provides(&*self.relay, head, source).await
	}

	async fn recent_provides(&self, at: PHash, source: ParaId) -> Result<Vec<StreamsRoot>, String> {
		recent_provides(&*self.relay, at, source).await
	}
}

/// Keep `receiver` fed from `client` and `relay` until a notification stream ends.
pub async fn run_receiver<Block, C, T>(
	client: Arc<C>,
	relay: Arc<dyn RelayChainInterface>,
	receiver: Arc<Receiver<T>>,
) where
	Block: BlockT,
	C: ProvideRuntimeApi<Block> + BlockchainEvents<Block> + HeaderBackend<Block> + Send + Sync,
	C::Api: SpecMsgApi<Block>,
	T: Transport + ?Sized,
{
	let heads = match relay.new_best_notification_stream().await {
		Ok(stream) => stream.map(|header| header.hash()),
		Err(e) => {
			log::error!(target: LOG_TARGET, "No relay best-block stream; receiver stopped: {e}");
			return;
		},
	};
	let finality = client.finality_notification_stream().map({
		let client = client.clone();
		move |finalized| chain_view(&*client, finalized.hash).ok().flatten().unwrap_or_default()
	});
	let chains = ClientChains { client, relay, _block: PhantomData };
	drive(&chains, &receiver, heads, finality).await
}

/// The receiver loop over `heads` (relay best blocks) and `finality` (the finalized block's
/// view), until one of them ends.
///
/// Nothing in it waits on the network. Each source's round runs beside the loop, one at a time
/// per source; a source still busy when a newer relay block arrives gets one more round, on the
/// newest, once done. A source whose peers stall thus delays only its own rounds, never another
/// source's or finality.
pub(crate) async fn drive<T, S>(
	chains: &S,
	receiver: &Receiver<T>,
	heads: impl Stream<Item = PHash> + Unpin,
	finality: impl Stream<Item = ChainView> + Unpin,
) where
	T: Transport + ?Sized,
	S: Chains + ?Sized,
{
	let (mut heads, mut finality) = (heads.fuse(), finality.fuse());
	let mut newest = None;
	let mut running = HashSet::new();
	let mut rounds = FuturesUnordered::new();
	let watched = || chains.view().unwrap_or_default();
	let round = |source: ParaId, head: PHash, wants: SourceWants| async move {
		match chains.root(head, source).await {
			Ok(Some(root)) => receiver.on_root(source, root, &wants).await,
			Ok(None) => receiver.forget(&source),
			Err(()) => {},
		}
		(source, head)
	};
	loop {
		select! {
			head = heads.next() => {
				let Some(head) = head else { return };
				newest = Some(head);
				for (source, wants) in watched().sources {
					if running.insert(source) {
						rounds.push(round(source, head, wants));
					}
				}
			},
			finalized = finality.next() => {
				let Some(view) = finalized else { return };
				receiver.on_finalized(&view);
			},
			(source, ran_on) = rounds.select_next_some() => {
				running.remove(&source);
				let Some(head) = newest.filter(|head| *head != ran_on) else { continue };
				if let Some(wants) = watched().sources.remove(&source) {
					running.insert(source);
					rounds.push(round(source, head, wants));
				}
			},
		}
	}
}

async fn included_roots(
	chains: &impl Chains,
	at: PHash,
	sources: impl IntoIterator<Item = ParaId>,
) -> BTreeMap<ParaId, StreamsRoot> {
	futures::future::join_all(
		sources
			.into_iter()
			.map(|source| async move { Some((source, chains.root(at, source).await.ok()??)) }),
	)
	.await
	.into_iter()
	.flatten()
	.collect()
}

async fn authoring_data<T: Transport + ?Sized>(
	chains: &impl Chains,
	receiver: &Receiver<T>,
	at: PHash,
	view: &ChainView,
) -> MessagingInherentData {
	let roots = included_roots(chains, at, view.sources.keys().copied()).await;
	let data = receiver
		.author_with_window(view, roots, |source| chains.recent_provides(at, source))
		.await;
	if !data.is_empty() {
		log::debug!(target: LOG_TARGET, "Messaging inherent: {} streams", data.len());
	}
	data
}

/// Whether a block built on `parent` starts a bundle, the only block of it that may consume.
fn starts_bundle<Block, C>(client: &C, parent: Block::Hash) -> Result<bool, String>
where
	Block: BlockT,
	C: HeaderBackend<Block>,
{
	let header = client
		.header(parent)
		.map_err(|e| e.to_string())?
		.ok_or_else(|| format!("no header of {parent:?}"))?;
	Ok(CumulusDigestItem::is_last_block_in_core(header.digest()) != Some(false))
}

struct Provider<Block: BlockT, C, T: ?Sized> {
	chains: ClientChains<Block, C>,
	receiver: Arc<Receiver<T>>,
}

/// The Aura provider for inherent data and collation lifts.
pub fn provider<Block, C, T>(
	client: Arc<C>,
	relay: Arc<dyn RelayChainInterface>,
	receiver: Arc<Receiver<T>>,
) -> Arc<dyn SpecMsgProvider<Block>>
where
	Block: BlockT,
	C: ProvideRuntimeApi<Block> + HeaderBackend<Block> + Send + Sync + 'static,
	C::Api: SpecMsgApi<Block>,
	T: Transport + ?Sized + 'static,
{
	Arc::new(Provider { chains: ClientChains { client, relay, _block: PhantomData }, receiver })
}

#[async_trait::async_trait]
impl<Block, C, T> SpecMsgProvider<Block> for Provider<Block, C, T>
where
	Block: BlockT,
	C: ProvideRuntimeApi<Block> + HeaderBackend<Block> + Send + Sync,
	C::Api: SpecMsgApi<Block>,
	T: Transport + ?Sized,
{
	async fn inherent_data(&self, parent: Block::Hash, at: PHash) -> MessagingInherentData {
		match starts_bundle(&*self.chains.client, parent) {
			Ok(true) => {},
			Ok(false) => return MessagingInherentData::default(),
			Err(e) => {
				log::warn!(target: LOG_TARGET, "Bundle of a block on {parent:?} unknown: {e}");
				return MessagingInherentData::default();
			},
		}
		let Ok(Some(view)) = chain_view(&*self.chains.client, parent) else {
			return MessagingInherentData::default();
		};
		authoring_data(&self.chains, &self.receiver, at, &view).await
	}

	async fn assemble(&self, blocks: &[Block], at: PHash) -> Result<SpecMsgInputs, String> {
		assemble_submission(blocks, at, &self.receiver, &self.chains, |hash| {
			consumption_record(&*self.chains.client, hash)
		})
		.await
	}
}

async fn assemble_submission<Block: BlockT, T: Transport + ?Sized>(
	blocks: &[Block],
	at: PHash,
	receiver: &Receiver<T>,
	chains: &impl Chains,
	record_at: impl Fn(Block::Hash) -> Result<ConsumptionRecord, String>,
) -> Result<SpecMsgInputs, String> {
	let records = blocks
		.iter()
		.map(|block| record_at(block.header().hash()))
		.collect::<Result<Vec<_>, _>>()?;
	let sources: std::collections::BTreeSet<_> =
		records.iter().flat_map(|record| record.entries.keys().copied()).collect();
	let mut roots = included_roots(chains, at, sources.iter().copied()).await;
	let window = |source| chains.recent_provides(at, source);
	let lifts = match receiver.assemble(&records, &roots, window).await {
		Ok(lifts) => lifts,
		Err(error) => {
			log::debug!(target: LOG_TARGET, "Fetching missing lifts at {at:?}: {error}");
			// An offboarding source has no newest root, which stops new consumption. The relay
			// chain still accepts its recent roots for blocks that already consumed.
			let unlisted = sources.iter().filter(|source| !roots.contains_key(source));
			let last = futures::future::join_all(unlisted.map(|source| async move {
				Some((*source, *window(*source).await.ok()?.last()?))
			}))
			.await;
			roots.extend(last.into_iter().flatten());
			let fetched = receiver
				.fetch_missing_lifts(&records, &roots, Delay::new(LIFT_FETCH_TIMEOUT))
				.await;
			receiver.assemble_with_fetched(&records, &roots, window, &fetched).await?
		},
	};
	Ok(SpecMsgInputs { records, lifts })
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		protocol,
		tests::{channel, frontier_at, import, payloads, Model, TestArchive},
		Archive, Budget, MemoryStore,
	};
	use codec::Decode;
	use cumulus_primitives_spec_messaging::{Interval, MessagePosition, MmrFrontier, StreamId};
	use cumulus_primitives_spec_messaging_protocol::{
		ConsumedStreams, InChannelId, MessagesRequest, OutChannelId,
	};
	use futures::{
		channel::{mpsc, oneshot},
		executor::LocalPool,
		task::LocalSpawnExt,
	};
	use parking_lot::{Mutex, RwLock};
	use sc_network::PeerId;
	use std::sync::atomic::{AtomicBool, Ordering};

	const US: u32 = 2000;

	fn stalled() -> ParaId {
		1000.into()
	}

	fn live() -> ParaId {
		1001.into()
	}

	fn head(n: u8) -> PHash {
		PHash::repeat_byte(n)
	}

	/// A source chain's collator.
	struct Source {
		peer: PeerId,
		archive: RwLock<TestArchive>,
		model: RwLock<Model>,
		number: RwLock<u64>,
		/// While set, each request waits until released, as on a peer that accepts requests and
		/// never answers them.
		hold: AtomicBool,
		held: Mutex<Vec<oneshot::Sender<()>>>,
		/// Every request, in order.
		log: Mutex<Vec<MessagesRequest>>,
	}

	impl Source {
		fn new() -> Self {
			Self {
				peer: PeerId::random(),
				archive: RwLock::new(Archive::open(Arc::new(MemoryStore::default()))),
				model: RwLock::new(Model::default()),
				number: RwLock::new(0),
				hold: AtomicBool::new(false),
				held: Mutex::new(Vec::new()),
				log: Mutex::new(Vec::new()),
			}
		}

		/// Author the next block with `sends`; return its root.
		fn author(&self, sends: Vec<(StreamId, Vec<Vec<u8>>)>) -> StreamsRoot {
			let mut number = self.number.write();
			*number += 1;
			import(&mut self.archive.write(), &mut self.model.write(), *number, sends)
		}

		/// Let every held request through.
		fn release(&self) {
			self.held.lock().clear();
		}

		/// The roots the requests so far were made under.
		fn unders(&self) -> Vec<StreamsRoot> {
			self.log.lock().iter().map(MessagesRequest::under).collect()
		}
	}

	/// The two sources' collators.
	struct Peers(BTreeMap<ParaId, Source>);

	#[async_trait::async_trait]
	impl Transport for Peers {
		fn peers(&self, source: ParaId) -> Vec<PeerId> {
			self.0.get(&source).map(|source| vec![source.peer]).unwrap_or_default()
		}

		async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
			let source = self.0.values().find(|source| source.peer == peer).ok_or("unknown")?;
			source.log.lock().push(MessagesRequest::decode(&mut &request[..]).unwrap());
			if source.hold.load(Ordering::SeqCst) {
				let (release, released) = oneshot::channel();
				source.held.lock().push(release);
				let _ = released.await;
			}
			protocol::answer(&source.archive.read(), &request).ok_or_else(|| "refused".into())
		}
	}

	/// The chains as the test sets them: a channel from each source and a register of our
	/// channel to it, and the sources' roots per relay head.
	struct TestChains {
		view: ChainView,
		view_override: Mutex<Option<ChainView>>,
		roots: Mutex<BTreeMap<(PHash, ParaId), StreamsRoot>>,
		windows: Mutex<BTreeMap<(PHash, ParaId), Vec<StreamsRoot>>>,
		window_reads: Mutex<Vec<(PHash, ParaId)>>,
		/// While set, the relay chain gives no answer.
		failing: AtomicBool,
	}

	#[async_trait::async_trait]
	impl Chains for TestChains {
		fn view(&self) -> Option<ChainView> {
			Some(self.view_override.lock().clone().unwrap_or_else(|| self.view.clone()))
		}

		async fn root(&self, head: PHash, source: ParaId) -> Result<Option<StreamsRoot>, ()> {
			if self.failing.load(Ordering::SeqCst) {
				return Err(());
			}
			Ok(self.roots.lock().get(&(head, source)).copied())
		}

		async fn recent_provides(
			&self,
			at: PHash,
			source: ParaId,
		) -> Result<Vec<StreamsRoot>, String> {
			self.window_reads.lock().push((at, source));
			if self.failing.load(Ordering::SeqCst) {
				return Err("window unavailable".into());
			}
			Ok(self.windows.lock().get(&(at, source)).cloned().unwrap_or_default())
		}
	}

	/// [`drive`] on a local pool, fed by the test.
	struct Harness {
		pool: LocalPool,
		peers: Arc<Peers>,
		chains: Arc<TestChains>,
		receiver: Arc<Receiver<Peers>>,
		heads: mpsc::UnboundedSender<PHash>,
		/// Held so the loop keeps running: it ends with the finality stream.
		_finality: mpsc::UnboundedSender<ChainView>,
	}

	impl Harness {
		fn new() -> Self {
			Self::with_budget(Budget::default())
		}

		fn with_budget(budget: Budget) -> Self {
			let sources = [stalled(), live()];
			let consumed = ConsumedStreams {
				channels: BTreeMap::from([(
					InChannelId { sender: live(), domain: 0, num: 0 },
					MmrFrontier::new(),
				)]),
				registers: BTreeMap::from([(
					OutChannelId { recipient: stalled(), domain: 0, num: 0 },
					MessagePosition(0),
				)]),
			};
			let chains = Arc::new(TestChains {
				view: ChainView::new(consumed),
				view_override: Mutex::new(None),
				roots: Mutex::new(BTreeMap::new()),
				windows: Mutex::default(),
				window_reads: Mutex::default(),
				failing: AtomicBool::new(false),
			});
			let peers = Arc::new(Peers(sources.iter().map(|id| (*id, Source::new())).collect()));
			let receiver = Arc::new(Receiver::new(US.into(), budget, peers.clone()));
			let (heads, heads_rx) = mpsc::unbounded();
			let (finality, finality_rx) = mpsc::unbounded();
			let pool = LocalPool::new();
			let (driven_chains, driven_receiver) = (chains.clone(), receiver.clone());
			pool.spawner()
				.spawn_local(async move {
					drive(&*driven_chains, &*driven_receiver, heads_rx, finality_rx).await
				})
				.unwrap();
			Self { pool, peers, chains, receiver, heads, _finality: finality }
		}

		fn source(&self, id: ParaId) -> &Source {
			&self.peers.0[&id]
		}

		fn wants(&self, id: ParaId) -> &SourceWants {
			&self.chains.view.sources[&id]
		}

		/// Relay block `n` becomes best, with `roots` as the sources' newest included roots; run
		/// until nothing can progress.
		fn relay_block(&mut self, n: u8, roots: &[(ParaId, StreamsRoot)]) {
			for (source, root) in roots {
				self.chains.roots.lock().insert((head(n), *source), *root);
			}
			self.heads.unbounded_send(head(n)).unwrap();
			self.pool.run_until_stalled();
		}
	}

	#[test]
	fn authoring_and_assembly_use_the_root_at_their_relay_parent() {
		use cumulus_primitives_spec_messaging::build_requires;
		use futures::executor::block_on;
		let mut h = Harness::new();
		let header = |number, parent, tag| {
			polkadot_primitives::Header::new(
				number,
				Default::default(),
				head(tag),
				parent,
				Default::default(),
			)
			.hash()
		};
		let left_parent = header(8, head(0), 1);
		let right_parent = header(8, head(0), 2);
		let later = header(9, right_parent, 3);
		let left = h.source(live()).author(vec![(channel(US), payloads(1, 4))]);
		let right = h.source(live()).author(vec![(channel(US), payloads(2, 2))]);
		// Sibling relay parents include different heights of the same source. Best is right.
		for (parent, root) in [(left_parent, left), (right_parent, right)] {
			h.chains.roots.lock().insert((parent, live()), root);
			h.heads.unbounded_send(parent).unwrap();
			h.pool.run_until_stalled();
		}
		let chains = h.chains.clone();
		let receiver = h.receiver.clone();
		let roots_at = |parent| block_on(included_roots(&*chains, parent, [live()]));
		let id = InChannelId { sender: live(), domain: 0, num: 0 };
		let offer = |roots: &BTreeMap<_, _>| receiver.inherent_data(&chains.view, roots);
		let roots = roots_at(left_parent);
		let data = offer(&roots);
		assert_eq!(data.channels[&id], payloads(1, 4));
		let end = frontier_at(&data.channels[&id], 4);
		let record = ConsumptionRecord {
			entries: BTreeMap::from([(
				live(),
				vec![(channel(US), Interval { start: MmrFrontier::new().root(), end })],
			)]),
		};
		let records = [record];
		let assemble_at = |parent| {
			block_on(receiver.assemble(&records, &roots_at(parent), |source| {
				chains.recent_provides(parent, source)
			}))
		};
		for (parent, expected) in [(left_parent, left), (right_parent, right)] {
			let lifts = assemble_at(parent).unwrap();
			assert_eq!(
				build_requires(&records, &lifts).unwrap().unwrap().get(live()),
				Some(&expected)
			);
		}
		assert_eq!(offer(&roots_at(right_parent)).channels[&id].len(), 6);

		let next = h.source(live()).author(vec![(channel(US), payloads(3, 1))]);
		h.chains.roots.lock().insert((later, live()), next);
		h.source(live()).hold.store(true, Ordering::SeqCst);
		h.heads.unbounded_send(later).unwrap();
		h.pool.run_until_stalled();
		assert!(!h.source(live()).held.lock().is_empty());
		assert!(chains.window_reads.lock().is_empty(), "both newest roots lifted locally");
		assert!(
			assemble_at(later).is_err(),
			"cached roots outside the window cannot lift an attempt"
		);
		chains.windows.lock().insert((later, live()), vec![left, right, next]);
		let requests = h.source(live()).log.lock().len();
		let lifts = assemble_at(later).unwrap();
		assert_eq!(build_requires(&records, &lifts).unwrap().unwrap().get(live()), Some(&right));
		let other_fork = header(9, left_parent, 4);
		chains.roots.lock().insert((other_fork, live()), next);
		chains.windows.lock().insert((other_fork, live()), vec![left, next]);
		let lifts = assemble_at(other_fork).unwrap();
		assert_eq!(build_requires(&records, &lifts).unwrap().unwrap().get(live()), Some(&left));
		assert_eq!(h.source(live()).log.lock().len(), requests);
		assert_eq!(
			*chains.window_reads.lock(),
			vec![(later, live()), (later, live()), (other_fork, live())]
		);
		let newest = roots_at(later);
		chains.failing.store(true, Ordering::SeqCst);
		assert!(
			block_on(
				receiver
					.assemble(&records, &newest, |source| chains.recent_provides(later, source))
			)
			.is_err(),
			"a failed window read cannot authorize a cached root"
		);
		chains.failing.store(false, Ordering::SeqCst);

		let offboarding = head(4);
		assert!(offer(&roots_at(offboarding)).is_empty());
		chains.windows.lock().insert((offboarding, live()), vec![left]);
		let lifts = assemble_at(offboarding).unwrap();
		assert_eq!(build_requires(&records, &lifts).unwrap().unwrap().get(live()), Some(&left));
		h.chains.failing.store(true, Ordering::SeqCst);
		let unavailable = roots_at(left_parent);
		assert!(offer(&unavailable).is_empty());
		assert!(h.receiver.assemble_newest(&records, &unavailable).is_err());
		assert!(h.receiver.assemble_newest(&[], &unavailable).unwrap().is_empty());
	}

	#[test]
	fn authoring_uses_cached_work_only_within_the_parents_window() {
		use cumulus_primitives_spec_messaging::build_requires;
		use futures::{executor::block_on, FutureExt};

		let mut h = Harness::with_budget(Budget { max_streams: 1, ..Budget::default() });
		let id = InChannelId { sender: stalled(), domain: 0, num: 0 };
		let other = InChannelId { sender: live(), ..id };
		let mut view = ChainView::new(ConsumedStreams {
			channels: BTreeMap::from([(id, MmrFrontier::new()), (other, MmrFrontier::new())]),
			registers: BTreeMap::new(),
		});
		*h.chains.view_override.lock() = Some(view.clone());
		let payloads = payloads(1, 3);
		let older = h.source(stalled()).author(vec![(channel(US), payloads[..1].to_vec())]);
		h.relay_block(0, &[(stalled(), older)]);
		let x = h.source(stalled()).author(vec![(channel(US), payloads[1..].to_vec())]);
		let z = h.source(live()).author(vec![(channel(US), vec![vec![42]])]);
		h.relay_block(1, &[(stalled(), x), (live(), z)]);
		// A reorg makes the local observation order differ from the later relay window.
		h.relay_block(3, &[(stalled(), older), (live(), z)]);
		let y = h.source(stalled()).author(vec![(channel(US), vec![vec![99]])]);
		h.source(stalled()).hold.store(true, Ordering::SeqCst);
		h.relay_block(2, &[(stalled(), y), (live(), z)]);
		assert!(!h.source(stalled()).held.lock().is_empty());
		let chains = &*h.chains;
		let requests = || (h.source(stalled()).log.lock().len(), h.source(live()).log.lock().len());
		let before = requests();
		let offer = |view: &ChainView| {
			authoring_data(chains, &h.receiver, head(2), view)
				.now_or_never()
				.expect("authoring must finish while the source peer is held")
		};
		chains.windows.lock().insert((head(2), stalled()), vec![older, x, y]);

		// Isolate the older-root offer and assemble exactly the endpoint returned for it.
		let mut one = view.clone();
		one.sources.remove(&live());
		let newest = block_on(authoring_data(chains, &h.receiver, head(1), &one));
		assert_eq!(newest.channels.get(&id), Some(&payloads));
		assert!(chains.window_reads.lock().is_empty(), "newest already lifts");
		let data = offer(&one);
		assert_eq!(data.channels.get(&id), Some(&payloads));
		assert_eq!(*chains.window_reads.lock(), [(head(2), stalled())]);
		let end = frontier_at(&data.channels[&id], data.channels[&id].len());
		let records = [ConsumptionRecord {
			entries: BTreeMap::from([(
				stalled(),
				vec![(
					channel(US),
					Interval { start: MmrFrontier::new().root(), end: end.clone() },
				)],
			)]),
		}];
		let roots = block_on(included_roots(chains, head(2), [stalled()]));
		let lifts = block_on(
			h.receiver
				.assemble(&records, &roots, |source| chains.recent_provides(head(2), source)),
		)
		.unwrap();
		assert_eq!(build_requires(&records, &lifts).unwrap().unwrap().get(stalled()), Some(&x));

		chains.windows.lock().insert((head(2), stalled()), vec![y]);
		let data = offer(&view);
		assert_eq!(data.channels, BTreeMap::from([(other, vec![vec![42]])]));
		let roots = block_on(included_roots(chains, head(2), view.sources.keys().copied()));
		let failed = block_on(h.receiver.author_with_window(&view, roots, |_| {
			std::future::ready(Err("window unavailable".into()))
		}));
		assert_eq!(failed.channels, data.channels);
		chains.window_reads.lock().clear();
		chains.windows.lock().insert((head(2), stalled()), vec![older, x, y]);
		view.sources.get_mut(&stalled()).unwrap().channels.insert(id, end);
		assert_eq!(offer(&view).channels, data.channels);
		assert!(
			chains.window_reads.lock().is_empty(),
			"idle and locally bound sources need no window"
		);
		chains.roots.lock().remove(&(head(2), stalled()));
		assert!(offer(&one).is_empty(), "an offboarding source cannot start new work");
		assert!(chains.window_reads.lock().is_empty());
		assert_eq!(requests(), before, "authoring and assembly must not fetch from a peer");
	}

	#[test]
	fn a_sealed_block_fetches_the_lifts_its_cache_lost() -> Result<(), crate::ArchiveError> {
		use crate::tests::{ack, messages};
		use codec::Encode;
		use cumulus_primitives_spec_messaging::{build_requires, leaf_hash};
		use cumulus_primitives_spec_messaging_protocol::{Register, RegisterStatus};
		use futures::executor::block_on;
		use sp_runtime::{generic::Block, testing::Header, OpaqueExtrinsic};

		const WINDOW: u8 = 128;
		let retry = WINDOW + 2;
		let h = Harness::new();
		let para = stalled();
		let source = h.source(para);
		let stream = ack(US);
		let mut roots = Vec::new();
		for n in 1..=retry {
			let send = if n <= 3 {
				let register = Register {
					up_to: MessagePosition(0),
					status: RegisterStatus::Open { max_message_size: 1024 + u32::from(n) },
				};
				(stream, vec![register.encode()])
			} else {
				(channel(US), payloads(n, 1))
			};
			roots.push(source.author(vec![send]));
		}

		// Keep the first lift cached across eviction from the relay window.
		let fresh = || Receiver::new(US.into(), Budget::default(), h.peers.clone());
		let warm = fresh();
		let first = roots[0];
		block_on(warm.on_root(para, first, h.wants(para)));
		let data = warm.inherent_data(&h.chains.view, &[(para, first)].into());
		let read = &data.registers[&OutChannelId { recipient: para, domain: 0, num: 0 }];
		let start = read.frontier.root();
		let mut end = read.frontier.clone();
		end.append(leaf_hash(&read.payload));
		assert_eq!(end.leaf_count(), 1);
		let record =
			ConsumptionRecord { entries: [(para, vec![(stream, Interval { start, end })])].into() };
		let sealed = [Block::<Header, OpaqueExtrinsic> {
			header: Header::new_from_number(1),
			extrinsics: Vec::new(),
		}];
		let hash = sealed[0].header.hash();
		let submit = |receiver: &Receiver<Peers>, n: u8, record: &ConsumptionRecord| {
			let at = head(n);
			let window = &roots[usize::from(n.saturating_sub(WINDOW))..usize::from(n)];
			h.chains.roots.lock().insert((at, para), roots[usize::from(n - 1)]);
			h.chains.windows.lock().insert((at, para), window.to_vec());
			let inputs = block_on(assemble_submission(&sealed, at, receiver, &*h.chains, |at| {
				assert_eq!(at, hash);
				Ok(record.clone())
			}))?;
			assert_eq!(inputs.records, [record.clone()]);
			let requires = build_requires(&inputs.records, &inputs.lifts)
				.expect("the submitted lifts verify; qed")
				.expect("the block reads a register; qed");
			Ok::<_, String>(*requires.get(para).expect("the register source is required; qed"))
		};
		assert_eq!(submit(&warm, 1, &record), Ok(first));
		assert_eq!(submit(&warm, WINDOW, &record), Ok(first));
		source.hold.store(true, Ordering::SeqCst);
		assert!(
			submit(&warm, WINDOW + 1, &record).is_err(),
			"an unanswered request skips the attempt"
		);
		source.hold.store(false, Ordering::SeqCst);
		assert_eq!(h.chains.window_reads.lock().last(), Some(&(head(WINDOW + 1), para)));
		drop(warm);

		// The oldest eligible root now has an ACK head past the sealed endpoint.
		let ring = crate::relay::FinalizedRing {
			covered: u64::from(retry),
			roots: roots[usize::from(retry - WINDOW)..].to_vec(),
		};
		source.archive.write().retain(
			u64::from(retry),
			None,
			crate::ARCHIVE_PRUNING,
			Some(&ring),
		)?;
		let newest = roots[usize::from(retry - 1)];
		let cold = fresh();
		source.log.lock().clear();
		assert_eq!(submit(&cold, retry, &record), Ok(newest));
		assert_eq!(source.log.lock().as_slice(), &[messages(stream, 1, newest, 0)]);
		assert_eq!(submit(&cold, retry, &record), Ok(newest));
		assert_eq!(source.log.lock().len(), 2, "each submission fetches its own missing lift");

		// A cached channel and a refetched ACK must prove the same source root.
		let id = InChannelId { sender: para, domain: 0, num: 0 };
		let mut wants = SourceWants::default();
		wants.channels.insert(id, MmrFrontier::new());
		block_on(cold.on_root(para, newest, &wants));
		let channel_read =
			Interval { start: MmrFrontier::new().root(), end: frontier_at(&payloads(4, 1), 1) };
		let mut mixed = record;
		mixed.entries.entry(para).or_default().insert(0, (channel(US), channel_read));
		source.log.lock().clear();
		assert_eq!(submit(&cold, retry, &mixed), Ok(newest));
		assert_eq!(source.log.lock().as_slice(), &[messages(stream, 1, newest, 0)]);
		Ok(())
	}

	/// A source with a hung peer and one that serves only once the hung one was asked.
	struct OneHangs {
		serving: Arc<Peers>,
		hung: PeerId,
		asked: (async_channel::Sender<()>, async_channel::Receiver<()>),
	}

	#[async_trait::async_trait]
	impl Transport for OneHangs {
		fn peers(&self, source: ParaId) -> Vec<PeerId> {
			[vec![self.hung], self.serving.peers(source)].concat()
		}

		async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
			if peer == self.hung {
				self.asked.0.try_send(()).unwrap();
				return futures::future::pending().await;
			}
			self.asked.1.recv().await.unwrap();
			self.serving.request(peer, request).await
		}
	}

	/// A collator without cached lifts submits, at relay block 1, a block that consumed the live
	/// source's `payloads(1, 1)`.
	fn submit_cold<T: Transport>(
		chains: &TestChains,
		transport: Arc<T>,
	) -> Result<SpecMsgInputs, String> {
		use sp_runtime::{generic::Block, testing::Header, OpaqueExtrinsic};

		let read =
			Interval { start: MmrFrontier::new().root(), end: frontier_at(&payloads(1, 1), 1) };
		let record = ConsumptionRecord { entries: [(live(), vec![(channel(US), read)])].into() };
		let sealed = [Block::<Header, OpaqueExtrinsic> {
			header: Header::new_from_number(1),
			extrinsics: Vec::new(),
		}];
		let receiver = Receiver::new(US.into(), Budget::default(), transport);
		futures::executor::block_on(assemble_submission(
			&sealed,
			head(1),
			&receiver,
			chains,
			|_| Ok(record.clone()),
		))
	}

	#[test]
	fn a_hung_peer_does_not_cost_a_submission_its_lifts() {
		let h = Harness::new();
		let root = h.source(live()).author(vec![(channel(US), payloads(1, 1))]);
		h.chains.roots.lock().insert((head(1), live()), root);
		let transport = Arc::new(OneHangs {
			serving: h.peers.clone(),
			hung: PeerId::random(),
			asked: async_channel::unbounded(),
		});
		let inputs = submit_cold(&h.chains, transport);
		assert!(inputs.is_ok(), "{:?}", inputs.err());
	}

	#[test]
	fn a_block_that_consumed_from_an_offboarding_source_is_submitted() {
		let h = Harness::new();
		let source = h.source(live());
		let window = [1, 2].map(|n| source.author(vec![(channel(US), payloads(n, 1))]));
		// The relay chain names no newest root, but still accepts those in the window.
		h.chains.windows.lock().insert((head(1), live()), window.to_vec());
		let inputs = submit_cold(&h.chains, h.peers.clone());
		assert!(inputs.is_ok(), "{:?}", inputs.err());
		assert_eq!(*source.log.lock(), [crate::tests::messages(channel(US), 1, window[1], 0)]);
	}

	#[test]
	fn a_source_whose_peers_never_answer_does_not_hold_up_the_others() {
		let mut h = Harness::new();
		h.source(stalled()).hold.store(true, Ordering::SeqCst);
		let stalled_root = StreamsRoot(PHash::repeat_byte(0xEE));
		let live1 = h.source(live()).author(vec![(channel(US), payloads(1, 2))]);
		h.relay_block(1, &[(stalled(), stalled_root), (live(), live1)]);
		assert!(h.receiver.is_settled(&live(), &live1, h.wants(live())));
		assert_eq!(h.source(stalled()).held.lock().len(), 1, "the stalled round waits");

		// The live source moves on while the stalled source's round still waits.
		let live2 = h.source(live()).author(vec![(channel(US), payloads(2, 2))]);
		h.relay_block(2, &[(stalled(), stalled_root), (live(), live2)]);
		assert!(h.receiver.is_settled(&live(), &live2, h.wants(live())), "fetched at once");
		assert_eq!(h.source(stalled()).log.lock().len(), 1, "one round per source at a time");
	}

	#[test]
	fn a_source_the_relay_has_no_root_for_is_forgotten() {
		let mut h = Harness::new();
		let root = h.source(live()).author(vec![(channel(US), payloads(1, 2))]);
		h.relay_block(1, &[(live(), root)]);
		assert!(h.receiver.is_settled(&live(), &root, h.wants(live())));

		// The relay block has no root for it, as for an offboarding para.
		h.relay_block(2, &[]);
		assert!(!h.receiver.is_settled(&live(), &root, h.wants(live())));
	}

	#[test]
	fn a_relay_chain_that_does_not_answer_leaves_the_source_alone() {
		let mut h = Harness::new();
		let root = h.source(live()).author(vec![(channel(US), payloads(1, 2))]);
		h.relay_block(1, &[(live(), root)]);

		h.chains.failing.store(true, Ordering::SeqCst);
		h.relay_block(2, &[]);
		assert!(h.receiver.is_settled(&live(), &root, h.wants(live())));
	}

	#[test]
	fn a_busy_source_catches_up_on_the_newest_relay_block_only() {
		let mut h = Harness::new();
		h.source(stalled()).hold.store(true, Ordering::SeqCst);
		let roots: Vec<_> = (1..=3u8).map(|n| StreamsRoot(PHash::repeat_byte(0xE0 + n))).collect();
		for (n, root) in (1..=3).zip(&roots) {
			h.relay_block(n, &[(stalled(), *root)]);
		}
		assert_eq!(h.source(stalled()).unders(), vec![roots[0]], "only the first round runs");

		// The first round ends; one more runs, under the newest root. The middle one is skipped.
		h.source(stalled()).hold.store(false, Ordering::SeqCst);
		h.source(stalled()).release();
		h.pool.run_until_stalled();
		let unders = h.source(stalled()).unders();
		assert!(!unders.contains(&roots[1]), "{unders:?}");
		assert_eq!(unders.last(), Some(&roots[2]));
	}
}
