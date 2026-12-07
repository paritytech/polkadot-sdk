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

//! The receiver against a model of its source, the relay chain and its own chain, under random
//! sends, source forks, relay reorgs (back to older roots too), runtime cuts, rounds that fail, a
//! lying peer, node restarts, finality that lands between building a block and noting it, the
//! source offboarding, and blocks bundled into one candidate.
//!
//! The relay chain includes a prefix of the source's blocks; a receiver block counts only while
//! its `Requires` is among the included roots, and is reverted when a relay reorg drops its root.
//! Checked at every step:
//! - a submitted bundle's `Requires`, synthesized as the PVF does, belongs to the window at the
//!   selected relay parent;
//! - the receiver's chain has consumed a prefix of the stream the relay chain includes;
//! - once the peers answer again, the receiver consumes up to the newest included root.

use crate::{
	fetch::Transport,
	pool::ROOTS_KEPT,
	protocol,
	tests::{ack, channel, Model, TestArchive},
	Archive, Budget, ChainView, MemoryStore, Receiver,
};
use codec::{Decode, Encode};
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{
	build_requires, leaf_hash, ConsumptionRecord, Interval, MessagePosition, MmrFrontier,
	StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::{
	ConsumedStreams, FetchError, FetchResponse, InChannelId, MessagesRequest,
	MessagingInherentData, OutChannelId, Register, RegisterStatus,
};
use futures::executor::block_on;
use parking_lot::RwLock;
use sc_network::PeerId;
use std::{
	collections::BTreeMap,
	sync::{
		atomic::{AtomicU64, Ordering},
		Arc,
	},
};

const STEPS: usize = 800;
const SEEDS: [u64; 4] = [0x5EC_3A55, 0xA4C_41BE, 0x0DD_BA11, 0x7E1_A7ED];
const SOURCE: u32 = 1000;
const US: u32 = 2000;

/// xorshift64*: deterministic, so a failure replays.
struct Rng(u64);

impl Rng {
	fn next(&mut self) -> u64 {
		self.0 ^= self.0 >> 12;
		self.0 ^= self.0 << 25;
		self.0 ^= self.0 >> 27;
		self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
	}

	/// Uniform in `lo..=hi`.
	fn range(&mut self, lo: u64, hi: u64) -> u64 {
		lo + self.next() % (hi - lo + 1)
	}

	fn chance(&mut self, percent: u64) -> bool {
		self.next() % 100 < percent
	}
}

fn source() -> ParaId {
	SOURCE.into()
}

fn in_id() -> InChannelId {
	InChannelId { sender: source(), domain: 0, num: 0 }
}

fn out_id() -> OutChannelId {
	OutChannelId { recipient: source(), domain: 0, num: 0 }
}

/// The source's collators: an honest peer answering from the archive, and a peer that refuses
/// every request with a made-up `FetchError`.
struct Peers {
	archive: RwLock<TestArchive>,
	down: RwLock<bool>,
	honest: PeerId,
	liar: PeerId,
	lies: AtomicU64,
	answered: AtomicU64,
	/// Armed for one round. The value records whether a cursor-zero request was refused.
	unknown_at_zero: RwLock<Option<bool>>,
}

#[async_trait::async_trait]
impl Transport for Peers {
	fn peers(&self, para: ParaId) -> Vec<PeerId> {
		if para == source() {
			vec![self.liar, self.honest]
		} else {
			Vec::new()
		}
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		if *self.down.read() {
			return Err("connection closed".into());
		}
		if let Some(ref mut refused) = *self.unknown_at_zero.write() {
			let request = MessagesRequest::decode(&mut &request[..]).expect("request encodes");
			if matches!(request, MessagesRequest::Range { stream, start: MessagePosition(0), .. } if stream == channel(US))
			{
				*refused = true;
				return Ok(FetchResponse::Err(FetchError::UnknownStream).encode());
			}
		}
		if peer == self.liar {
			let lie = match self.lies.fetch_add(1, Ordering::Relaxed) % 4 {
				0 => FetchError::UnknownRoot,
				1 => FetchError::UnknownStream,
				2 => FetchError::BeyondHead,
				_ => FetchError::OutsideHorizon { lowest: MessagePosition(u64::MAX) },
			};
			return Ok(FetchResponse::Err(lie).encode());
		}
		self.answered.fetch_add(1, Ordering::Relaxed);
		protocol::answer(&self.archive.read(), &request).ok_or_else(|| "refused".into())
	}
}

/// One source block, with the state after it.
struct SourceBlock {
	hash: u64,
	root: StreamsRoot,
	model: Model,
	/// The channel's payloads so far.
	channel: Vec<Vec<u8>>,
	/// The `Ack` stream's leaf count so far.
	acks: u64,
}

/// The receiving chain's consumption state, as the pallet keeps it.
#[derive(Clone, Default)]
struct Chain {
	frontier: MmrFrontier,
	consumed: Vec<Vec<u8>>,
	read_at: Option<u64>,
	number: u64,
	hash: u64,
}

impl Chain {
	fn cursor(&self) -> u64 {
		self.read_at.map_or(0, |position| position + 1)
	}

	fn view(&self) -> ChainView {
		ChainView::new(ConsumedStreams {
			channels: BTreeMap::from([(in_id(), self.frontier.clone())]),
			registers: BTreeMap::from([(out_id(), MessagePosition(self.cursor()))]),
		})
	}

	/// Enact `data` as `enact_messages` does: the chain after it, and the block's record.
	fn enact(&self, data: &MessagingInherentData) -> (Chain, ConsumptionRecord) {
		let mut next = self.clone();
		let mut entries = Vec::new();
		if let Some(payloads) = data.channels.get(&in_id()) {
			let start = next.frontier.root();
			for payload in payloads {
				next.frontier.append(leaf_hash(payload));
				next.consumed.push(payload.clone());
			}
			entries.push((
				in_id().sender_data_stream(US.into()).1,
				Interval { start, end: next.frontier.clone() },
			));
		}
		if let Some(read) = data.registers.get(&out_id()) {
			let position = read.frontier.leaf_count();
			assert!(position >= self.cursor(), "the planner offered a read the pallet rejects");
			Register::decode(&mut &read.payloads[0][..]).expect("the planner checks it decodes");
			let mut end = read.frontier.clone();
			end.append(leaf_hash(&read.payloads[0]));
			next.read_at = Some(position);
			entries.push((
				out_id().peer_ack_stream(US.into()).1,
				Interval { start: read.frontier.root(), end },
			));
		}
		entries.sort_by_key(|(stream, _)| *stream);
		let mut record = ConsumptionRecord::default();
		if !entries.is_empty() {
			record.entries.insert(source(), entries);
		}
		(next, record)
	}
}

/// A built block of the bundle not yet assembled.
struct Built {
	chain: Chain,
	record: ConsumptionRecord,
}

/// A receiver block the relay chain included, with the root its `Requires` named.
struct Included {
	chain: Chain,
	/// The source block whose root it named, counted from 1.
	root_block: usize,
}

struct World {
	rng: Rng,
	peers: Arc<Peers>,
	receiver: Receiver<u64, Peers>,
	/// The source's current fork.
	blocks: Vec<SourceBlock>,
	/// Every root the source ever committed, on any fork.
	every_root: Vec<StreamsRoot>,
	/// Source blocks the relay chain includes, and of those the finalized ones.
	included: usize,
	relay_final: usize,
	/// Our finalized chain, and the blocks above it.
	finalized: Chain,
	unfinalized: Vec<Included>,
	/// The blocks of the bundle being built, one candidate once it closes.
	bundle: Vec<Built>,
	waiting: usize,
	/// Last root fetched with peers up after the bundle’s latest consuming block was imported.
	last_online_round: Option<StreamsRoot>,
	next_hash: u64,
	next_payload: u32,
	/// No new source blocks get included: a catch-up runs.
	quiet: bool,
	budget: Budget,
	/// The relay chain answers that it has no root for the source: it is offboarding.
	offboarded: bool,
	/// The relay chain answers so between building the next block and noting it.
	offboard_next: bool,
	built: usize,
	consuming: usize,
	reverted: usize,
}

impl World {
	fn new(seed: u64) -> Self {
		let peers = Arc::new(Peers {
			archive: RwLock::new(Archive::open(Arc::new(MemoryStore::default()))),
			down: RwLock::new(false),
			honest: PeerId::random(),
			liar: PeerId::random(),
			lies: AtomicU64::new(0),
			answered: AtomicU64::new(0),
			unknown_at_zero: RwLock::new(None),
		});
		let budget = Budget { max_payloads: 3, ..Budget::default() };
		Self {
			rng: Rng(seed),
			receiver: Receiver::new(US.into(), budget, peers.clone()),
			budget,
			offboarded: false,
			offboard_next: false,
			peers,
			blocks: Vec::new(),
			every_root: Vec::new(),
			included: 0,
			relay_final: 0,
			finalized: Chain::default(),
			unfinalized: Vec::new(),
			bundle: Vec::new(),
			waiting: 0,
			last_online_round: None,
			next_hash: 1,
			next_payload: 0,
			quiet: false,
			built: 0,
			consuming: 0,
			reverted: 0,
		}
	}

	fn tip(&self) -> &Chain {
		self.unfinalized.last().map_or(&self.finalized, |block| &block.chain)
	}

	/// The source authors a block on its current fork.
	fn source_block(&mut self) {
		let count = self.rng.range(0, 4);
		let mut sends = Vec::new();
		if count > 0 {
			let payloads = (0..count)
				.map(|_| {
					self.next_payload += 1;
					self.next_payload.encode()
				})
				.collect();
			sends.push((channel(US), payloads));
		}
		if count == 0 || self.rng.chance(25) {
			let register = Register {
				up_to: MessagePosition(self.rng.range(0, 8)),
				status: RegisterStatus::Open { max_message_size: 1024 },
			};
			sends.push((ack(US), vec![register.encode()]));
		}
		let (mut model, mut payloads, mut acks) = match self.blocks.last() {
			Some(block) => (block.model.clone(), block.channel.clone(), block.acks),
			None => (Model::default(), Vec::new(), 0),
		};
		for (stream, sent) in &sends {
			if *stream == channel(US) {
				payloads.extend(sent.iter().cloned());
			} else {
				acks += sent.len() as u64;
			}
		}
		let number = self.blocks.len() as u64 + 1;
		let hash = self.every_root.len() as u64 + 1;
		let parent = self.blocks.last().map_or(0, |block| block.hash);
		let root = model.send(&sends);
		self.peers
			.archive
			.write()
			.import_block(hash, parent, number, 0, sends, Some(root))
			.unwrap();
		self.every_root.push(root);
		self.blocks.push(SourceBlock { hash, root, model, channel: payloads, acks });
	}

	/// The source drops its blocks above the included ones and authors another.
	fn source_fork(&mut self) {
		if self.blocks.len() <= self.included {
			return;
		}
		self.blocks.truncate(self.included);
		self.source_block();
	}

	fn roots(&self) -> BTreeMap<ParaId, StreamsRoot> {
		self.included
			.checked_sub(1)
			.filter(|_| !self.offboarded)
			.map(|i| (source(), self.blocks[i].root))
			.into_iter()
			.collect()
	}

	fn window(&self) -> Vec<StreamsRoot> {
		if self.offboarded {
			return Vec::new();
		}
		self.blocks[self.included.saturating_sub(128)..self.included]
			.iter()
			.map(|b| b.root)
			.collect()
	}

	fn assemble(
		&self,
		records: &[ConsumptionRecord],
	) -> Result<cumulus_primitives_spec_messaging::LiftsBySource, String> {
		block_on(
			self.receiver
				.assemble(records, &self.roots(), |_| std::future::ready(Ok(self.window()))),
		)
	}

	fn round(&mut self) {
		if self.offboarded {
			self.receiver.forget(&source());
			return;
		}
		let Some(block) = self.included.checked_sub(1).map(|i| &self.blocks[i]) else { return };
		let root = block.root;
		let wants = self.tip().view().sources.remove(&source()).unwrap_or_default();
		let before = self.peers.answered.load(Ordering::Relaxed);
		block_on(self.receiver.on_root(source(), root, &wants));
		if self.peers.answered.load(Ordering::Relaxed) != before &&
			self.peers.unknown_at_zero.read().is_none()
		{
			self.last_online_round = Some(root);
		}
	}

	fn include(&mut self) {
		let more = self.rng.range(1, 2) as usize;
		self.included = (self.included + more).min(self.blocks.len());
		self.round();
	}

	/// A round gets an unproved absence for an existing channel, then retries the same root.
	fn retry_unknown_stream_at_zero(&mut self) -> bool {
		if self.included == 0 || self.tip().frontier.leaf_count() != 0 {
			return false;
		}
		*self.peers.unknown_at_zero.write() = Some(false);
		self.include();
		let refused = self.peers.unknown_at_zero.write().take() == Some(true);
		let block = &self.blocks[self.included - 1];
		if !refused || block.channel.is_empty() {
			return false;
		}

		let root = block.root;
		let view = self.tip().view();
		let wants = &view.sources[&source()];
		assert!(!self.receiver.is_settled(&source(), &root, wants));
		self.round();
		let offer = block_on(self.receiver.inherent_data(&view, &self.roots(), &[]));
		let payloads = offer.channels.get(&in_id()).expect("the same root was retried");
		assert!(
			!payloads.is_empty() && self.blocks[self.included - 1].channel.starts_with(payloads)
		);
		true
	}

	/// The relay chain reorgs back to fewer included source blocks, reverting our blocks that
	/// named a dropped root.
	fn relay_reorg(&mut self) {
		let lowest = self.relay_final.max(1);
		if self.included <= lowest {
			return;
		}
		self.included = self.rng.range(lowest as u64, self.included as u64 - 1) as usize;
		let keep = self
			.unfinalized
			.iter()
			.position(|block| block.root_block > self.included)
			.unwrap_or(self.unfinalized.len());
		if keep < self.unfinalized.len() {
			// The open bundle builds on a reverted block: it is on the abandoned fork too.
			self.reverted += self.unfinalized.len() - keep + std::mem::take(&mut self.bundle).len();
			self.unfinalized.truncate(keep);
		}
		self.round();
	}

	/// The relay chain finalizes what it includes; our blocks naming those roots become final.
	fn relay_finalize(&mut self) {
		self.relay_final = self.included;
		if let Some(n) = self.relay_final.checked_sub(1) {
			self.peers
				.archive
				.write()
				.retain(self.blocks[n].hash, Some(&BTreeMap::new()), 0)
				.unwrap();
		}
		let last = self.unfinalized.iter().take_while(|b| b.root_block <= self.relay_final).count();
		if let Some(block) = self.unfinalized.drain(..last).last() {
			self.finalized = block.chain;
		}
		self.receiver.on_finalized(self.finalized.number, &self.finalized.view());
	}

	/// Build, maybe cut, and note one block. It extends the open bundle, of up to four blocks, or
	/// closes it and starts the next.
	fn build(&mut self) {
		if self.bundle.len() >= 4 || !self.rng.chance(60) {
			self.close_bundle();
		}
		let parent = self.bundle.last().map_or_else(|| self.tip().clone(), |b| b.chain.clone());
		let earlier: Vec<_> = self.bundle.iter().map(|b| b.record.clone()).collect();
		let roots = self.roots();
		let mut data = block_on(self.receiver.inherent_data(&parent.view(), &roots, &earlier));
		// `create_inherent` may admit a prefix of a channel item, or drop a register read.
		if let Some(payloads) = data.channels.get_mut(&in_id()) {
			if payloads.len() > 1 && self.rng.chance(40) {
				let admitted = self.rng.range(1, payloads.len() as u64 - 1) as usize;
				payloads.truncate(admitted);
			}
		}
		if self.rng.chance(10) {
			data.registers.clear();
		}
		let ack = out_id().peer_ack_stream(US.into()).1;
		assert!(
			data.registers.is_empty() ||
				!earlier.iter().any(|record| {
					record
						.entries
						.get(&source())
						.is_some_and(|s| s.iter().any(|(id, _)| *id == ack))
				}),
			"the planner offered a register the bundle read already",
		);
		let (mut chain, record) = parent.enact(&data);
		chain.number = parent.number + 1;
		chain.hash = self.next_hash;
		self.next_hash += 1;
		// A relay block and a finality notification may arrive before the import is noted.
		if self.offboard_next {
			self.offboard_next = false;
			self.receiver.forget(&source());
		} else if self.rng.chance(30) {
			if self.quiet {
				self.round();
			} else {
				self.include();
			}
			self.receiver.on_finalized(self.finalized.number, &self.finalized.view());
		}
		let extends = !earlier.is_empty();
		block_on(self.receiver.on_block(
			chain.hash,
			parent.hash,
			chain.number,
			extends,
			record.clone(),
		));
		if !record.entries.is_empty() {
			self.last_online_round = None;
		}
		self.built += 1;
		assert!(
			!self.offboarded || record.entries.is_empty(),
			"consumed from a source the relay chain has no root for",
		);
		self.bundle.push(Built { chain, record });
	}

	/// Assemble the open bundle as one candidate: its blocks count if the relay chain includes the
	/// root its `Requires` names.
	fn close_bundle(&mut self) {
		let bundle = std::mem::take(&mut self.bundle);
		if bundle.is_empty() {
			return;
		}
		let records: Vec<_> = bundle.iter().map(|b| b.record.clone()).collect();
		let root_block = if records.iter().all(|record| record.entries.is_empty()) {
			Some(0)
		} else {
			self.consuming += 1;
			let roots = self.roots();
			let lifts = match self.assemble(&records) {
				Ok(lifts) => lifts,
				Err(_)
					if self.offboarded ||
						!self.on_included_fork(&bundle[bundle.len() - 1].chain) =>
				{
					self.reverted += bundle.len();
					return;
				},
				Err(_)
					if *self.peers.down.read() ||
						self.last_online_round.as_ref() != roots.get(&source()) =>
				{
					self.waiting += bundle.len();
					return;
				},
				Err(e) => panic!(
					"a bundle of {} blocks on the included fork does not assemble after a round: {e}",
					records.len()
				),
			};
			let requires = build_requires(&records, &lifts)
				.expect("the lifts verify as the PVF checks them")
				.expect("a consuming bundle requires a root");
			let root = *requires.get(source()).expect("one source");
			assert!(self.every_root.contains(&root), "requires a root the source never committed");
			assert!(self.window().contains(&root));
			self.blocks[..self.included]
				.iter()
				.position(|block| block.root == root)
				.map(|i| i + 1)
		};
		match root_block {
			Some(root_block) => self
				.unfinalized
				.extend(bundle.into_iter().map(|b| Included { chain: b.chain, root_block })),
			// Its root is not included on this relay fork: the candidate is dropped.
			None => self.reverted += bundle.len(),
		}
	}

	/// Whether `chain` consumed a prefix of the included stream and read no register past it.
	fn on_included_fork(&self, chain: &Chain) -> bool {
		let included = self.included.checked_sub(1).map(|i| &self.blocks[i]);
		let stream = included.map_or(&[][..], |block| &block.channel[..]);
		let acks = included.map_or(0, |block| block.acks);
		chain.consumed.len() <= stream.len() &&
			chain.consumed[..] == stream[..chain.consumed.len()] &&
			chain.cursor() <= acks
	}

	/// Our chain consumed a prefix of the included stream, and read no register past it.
	fn check(&self) {
		let tip = self.tip();
		assert!(
			self.on_included_fork(tip),
			"consumed {} payloads or read at {:?} past the included stream",
			tip.consumed.len(),
			tip.read_at,
		);
	}

	/// The node restarts: a fresh receiver, with nothing but what the chain and its peers hold.
	fn restart(&mut self) {
		// The open bundle's lift material is gone with the pool: its blocks are never collated.
		self.reverted += std::mem::take(&mut self.bundle).len();
		self.last_online_round = None;
		self.receiver = Receiver::new(US.into(), self.budget, self.peers.clone());
	}

	/// The source offboards while a consuming block is being authored. Subsequent relay
	/// parents have no root for it.
	fn offboard(&mut self) {
		*self.peers.down.write() = false;
		for _ in 0..3 {
			self.source_block();
		}
		self.included = self.blocks.len();
		self.round();
		self.offboard_next = true;
		self.build();
		self.offboarded = true;
		for _ in 0..20 {
			self.round();
			self.build();
			self.relay_finalize();
			self.check();
		}
		self.close_bundle();
	}

	/// With what the relay chain includes final and no new source blocks, the receiver consumes
	/// up to the newest included root. With `outage`, from what two rounds fetched, the peers then
	/// down.
	fn catch_up(&mut self, outage: bool) {
		*self.peers.down.write() = false;
		self.close_bundle();
		self.relay_finalize();
		let Some(block) = self.included.checked_sub(1).map(|i| &self.blocks[i]) else { return };
		let (want, acks) = (block.channel.len(), block.acks);
		self.round();
		self.round();
		*self.peers.down.write() = outage;
		self.quiet = true;
		for _ in 0..want + 40 {
			self.round();
			self.build();
			self.close_bundle();
			self.relay_finalize();
			self.check();
			let tip = self.tip();
			if tip.consumed.len() == want && (acks == 0 || tip.read_at == Some(acks - 1)) {
				self.quiet = false;
				return;
			}
		}
		let tip = self.tip();
		panic!(
			"stuck (outage: {outage}): consumed {} of {want} payloads, read the register at {:?} \
			 of {acks}",
			tip.consumed.len(),
			tip.read_at,
		);
	}
}

#[test]
fn a_candidate_rebuild_recovers_after_failed_rounds_evict_its_root() {
	let mut world = World::new(SEEDS[0]);
	for _ in 0..3 {
		world.source_block();
	}
	world.included = world.blocks.len();
	world.round();
	world.quiet = true;
	world.build();

	let records = [world.bundle[0].record.clone()];
	assert!(!records[0].entries.is_empty());
	let original_root = world.blocks[world.included - 1].root;
	assert!(world.assemble(&records).is_ok());

	*world.peers.down.write() = true;
	for _ in 1..ROOTS_KEPT {
		world.source_block();
		world.include();
	}
	assert_ne!(world.roots().get(&source()), Some(&original_root));
	let lifts = world
		.assemble(&records)
		.expect("the original binding is still cached and eligible");
	assert_eq!(
		build_requires(&records, &lifts).unwrap().unwrap().get(source()),
		Some(&original_root)
	);

	world.source_block();
	world.include();
	assert!(world.assemble(&records).is_err(), "the original binding has been evicted");
	assert!(world.on_included_fork(&world.bundle[0].chain));

	*world.peers.down.write() = false;
	world.round();
	let lifts = world.assemble(&records).expect("the live endpoint was rebound");
	let requires = build_requires(&records, &lifts).unwrap().unwrap();
	assert_eq!(requires.get(source()), Some(&world.blocks[world.included - 1].root));
}

#[test]
fn the_receiver_matches_a_model_under_reorgs_cuts_and_failing_peers() {
	let mut zero_cursor_retries = 0;
	for seed in SEEDS {
		let mut world = World::new(seed);
		for _ in 0..STEPS {
			match world.rng.range(0, 99) {
				0..=23 => world.source_block(),
				24..=43 => world.include(),
				44..=48 => world.relay_reorg(),
				49..=52 => world.source_fork(),
				53..=58 => world.relay_finalize(),
				59..=63 => {
					let down = !*world.peers.down.read();
					*world.peers.down.write() = down;
				},
				64..=66 => {
					let outage = world.rng.chance(50);
					world.catch_up(outage);
				},
				67..=68 => world.restart(),
				69..=72 => zero_cursor_retries += usize::from(world.retry_unknown_stream_at_zero()),
				_ => world.build(),
			}
			world.check();
		}
		world.catch_up(true);
		world.include();
		world.catch_up(false);
		world.offboard();
		assert!(world.consuming > 50, "seed {seed:#x}: only {} consuming blocks", world.consuming);
		eprintln!(
			"seed {seed:#x}: {} blocks built, {} consuming, {} waiting, {} reverted, {} source blocks",
			world.built,
			world.consuming,
			world.waiting,
			world.reverted,
			world.blocks.len(),
		);
	}
	assert!(zero_cursor_retries > 0, "no mid-run cursor-zero refusal was exercised");
}
