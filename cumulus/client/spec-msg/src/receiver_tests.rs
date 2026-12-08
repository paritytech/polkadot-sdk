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

//! An in-process sender and receiver. The sender is an [`Archive`] served through the protocol
//! handler; the receiver's chain is a model of the pallet's consumption. Every candidate's lifts
//! go through the PVF's own `build_requires`, so a test passes only if a validator would accept
//! the candidate's `Requires`.

use crate::{
	fetch::Transport,
	protocol,
	receiver::{skip_proof, FETCH_MAX_BYTES, MAX_BUFFERED_BYTES, MAX_BUFFERED_PAYLOADS},
	tests::{ack, channel, frontier_at, messages, payloads, served, Model, TestArchive},
	Archive, Budget, ChainView, MemoryStore, Receiver, SourceWants,
};
use codec::{Decode, Encode};
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{
	build_requires, leaf_hash, ConsumptionRecord, Interval, MessagePosition, MmrFrontier, StreamId,
	StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::{
	ConsumedStreams, InChannelId, MessagesRequest, MessagingInherentData, OutChannelId, Register,
	RegisterStatus, MAX_SPECULATIVE_MESSAGE_LEN,
};
use futures::executor::block_on;
use parking_lot::{Mutex, RwLock};
use sc_network::PeerId;
use std::{
	collections::BTreeMap,
	sync::{
		atomic::{AtomicU64, Ordering},
		Arc,
	},
};

const SOURCE: u32 = 1000;
const SECOND_SOURCE: u32 = 1002;
const US: u32 = 2000;

fn source() -> ParaId {
	SOURCE.into()
}

/// Our inbound channel `num` from the source.
fn in_id(num: u16) -> InChannelId {
	InChannelId { sender: source(), domain: 0, num }
}

/// Our outbound channel to the source: its `Ack` stream carries the register we read.
fn out_id() -> OutChannelId {
	OutChannelId { recipient: source(), domain: 0, num: 0 }
}

/// The source's channel `num` stream to us.
fn lane(num: u16) -> StreamId {
	StreamId::Channel { recipient: US.into(), domain: 0, num }
}

/// The source's collators: peers answering from one archive through the protocol handler.
struct Sender {
	archive: RwLock<TestArchive>,
	/// Every request fails, as over a dropped connection.
	down: RwLock<bool>,
	forbid_requests: RwLock<bool>,
	refuse_range_once_at: Mutex<Option<MessagePosition>>,
	model: RwLock<Model>,
	branch: Mutex<Vec<u64>>,
	next_hash: AtomicU64,
	peers: Vec<PeerId>,
	/// Every request received while connected, with the peer it went to.
	log: Mutex<Vec<(PeerId, MessagesRequest)>>,
}

impl Sender {
	fn new() -> Arc<Self> {
		Self::with_peers(1)
	}

	fn with_peers(peers: usize) -> Arc<Self> {
		Arc::new(Self {
			archive: RwLock::new(Archive::open(Arc::new(MemoryStore::default()))),
			down: RwLock::new(false),
			forbid_requests: RwLock::new(false),
			refuse_range_once_at: Mutex::default(),
			model: RwLock::new(Model::default()),
			branch: Mutex::new(Vec::new()),
			next_hash: AtomicU64::new(1),
			peers: (0..peers).map(|_| PeerId::random()).collect(),
			log: Mutex::new(Vec::new()),
		})
	}

	/// Author the next source block with `sends`; return its committed root.
	fn author(&self, sends: Vec<(StreamId, Vec<Vec<u8>>)>) -> StreamsRoot {
		let mut branch = self.branch.lock();
		let hash = self.next_hash.fetch_add(1, Ordering::Relaxed);
		let parent = branch.last().copied().unwrap_or(0);
		let root = self.model.write().send(&sends);
		self.archive
			.write()
			.import_block(hash, parent, branch.len() as u64 + 1, 0, sends, Some(root))
			.unwrap();
		branch.push(hash);
		root
	}

	fn fork_at(&self, number: usize, model: Model) {
		self.branch.lock().truncate(number);
		*self.model.write() = model;
	}

	/// The requests of `stream` served so far.
	fn requests(&self, stream: StreamId) -> Vec<MessagesRequest> {
		self.log
			.lock()
			.iter()
			.filter(|(_, r)| r.stream() == stream)
			.map(|(_, r)| r.clone())
			.collect()
	}
}

#[async_trait::async_trait]
impl Transport for Sender {
	fn peers(&self, source: ParaId) -> Vec<PeerId> {
		if source == SOURCE.into() || source == SECOND_SOURCE.into() {
			self.peers.clone()
		} else {
			Vec::new()
		}
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		assert!(!*self.forbid_requests.read(), "authoring requested a peer");
		if *self.down.read() {
			return Err("connection closed".into());
		}
		let decoded = MessagesRequest::decode(&mut &request[..]).unwrap();
		self.log.lock().push((peer, decoded.clone()));
		if let MessagesRequest::Range { start, .. } = decoded {
			if self.refuse_range_once_at.lock().take_if(|pos| *pos == start).is_some() {
				return Err("page unavailable".into());
			}
		}
		protocol::answer(&self.archive.read(), &request).ok_or_else(|| "refused".into())
	}
}

fn register(up_to: u64) -> Register {
	Register {
		up_to: MessagePosition(up_to),
		status: RegisterStatus::Open { max_message_size: 1024 },
	}
}

/// The receiving chain, as the pallet consumes: the channel's stored frontier, and the position of
/// the register last read.
#[derive(Default, Clone)]
struct Chain {
	frontier: MmrFrontier,
	read_at: Option<u64>,
	register: Option<Register>,
	number: u64,
}

impl Chain {
	fn cursor(&self) -> u64 {
		self.read_at.map_or(0, |position| position + 1)
	}

	fn view(&self) -> ChainView {
		ChainView::new(ConsumedStreams {
			channels: BTreeMap::from([(in_id(0), self.frontier.clone())]),
			registers: BTreeMap::from([(out_id(), MessagePosition(self.cursor()))]),
		})
	}

	fn wants(&self) -> SourceWants {
		self.view().sources[&source()].clone()
	}

	/// Enact `data` as `enact_messages` does and return the block's consumption record.
	fn enact(&mut self, data: &MessagingInherentData) -> ConsumptionRecord {
		let mut entries = Vec::new();
		for (id, payloads) in &data.channels {
			assert_eq!(*id, in_id(0));
			let start = self.frontier.root();
			for payload in payloads {
				self.frontier.append(leaf_hash(payload));
			}
			entries.push((
				id.sender_data_stream(US.into()).1,
				Interval { start, end: self.frontier.clone() },
			));
		}
		for (id, read) in &data.registers {
			let position = read.frontier.leaf_count();
			assert!(position >= self.cursor(), "the pallet rejects a read at or below the applied");
			let mut end = read.frontier.clone();
			end.append(leaf_hash(&read.payloads[0]));
			self.read_at = Some(position);
			self.register = Some(Decode::decode(&mut &read.payloads[0][..]).unwrap());
			entries.push((
				id.peer_ack_stream(US.into()).1,
				Interval { start: read.frontier.root(), end },
			));
		}
		entries.sort_by_key(|(stream, _)| *stream);
		let mut record = ConsumptionRecord::default();
		if !entries.is_empty() {
			record.entries.insert(source(), entries);
		}
		record
	}

	/// Build, enact and import one block; return its record.
	fn block(&mut self, receiver: &Receiver<u64, Sender>) -> ConsumptionRecord {
		let data = offer(receiver, &self.view(), &[]);
		self.import(receiver, &data)
	}

	/// Build, enact and import a block whose runtime admits only the first `admitted` payloads of
	/// the planned channel item, as `create_inherent` cuts an item at the first payload it cannot
	/// admit or at the block's proof budget; return its record.
	fn cut_block(
		&mut self,
		receiver: &Receiver<u64, Sender>,
		admitted: usize,
	) -> ConsumptionRecord {
		let mut data = offer(receiver, &self.view(), &[]);
		let payloads = data.channels.get_mut(&in_id(0)).expect("a channel item is planned");
		assert!(admitted < payloads.len(), "the runtime admits a strict prefix");
		payloads.truncate(admitted);
		self.import(receiver, &data)
	}

	/// Enact `data` and import the block; return its record.
	fn import(
		&mut self,
		receiver: &Receiver<u64, Sender>,
		data: &MessagingInherentData,
	) -> ConsumptionRecord {
		let record = self.enact(data);
		self.number += 1;
		// Every block extends the bundle: the tests choose which records they assemble together.
		block_on(receiver.on_block(
			self.number,
			self.number - 1,
			self.number,
			true,
			record.clone(),
		));
		record
	}
}

fn receiver(sender: &Arc<Sender>, budget: Budget) -> Receiver<u64, Sender> {
	Receiver::new(US.into(), budget, sender.clone())
}

/// `n` inbound channels from the source, all at cursor 0.
fn lanes(n: u16, registers: bool) -> SourceWants {
	SourceWants {
		channels: (0..n).map(|num| (in_id(num), MmrFrontier::new())).collect(),
		registers: registers.then(|| (out_id(), MessagePosition(0))).into_iter().collect(),
	}
}

fn view_of(wants: SourceWants) -> ChainView {
	ChainView { sources: BTreeMap::from([(source(), wants)]) }
}

fn offer(
	receiver: &Receiver<u64, Sender>,
	view: &ChainView,
	bundle: &[ConsumptionRecord],
) -> MessagingInherentData {
	let roots = view
		.sources
		.keys()
		.filter_map(|s| Some((*s, receiver.newest_root(s)?)))
		.collect();
	receiver.inherent_data(view, &roots, bundle)
}

/// What the candidate's `Requires` would be, as the PVF synthesizes it.
fn assert_requires(
	receiver: &Receiver<u64, Sender>,
	records: &[ConsumptionRecord],
	root: StreamsRoot,
) {
	let lifts = receiver
		.assemble_newest(records, &BTreeMap::from([(source(), root)]))
		.expect("the receiver has the lift material");
	let set = build_requires(records, &lifts)
		.expect("the lifts verify")
		.expect("consuming bundle");
	assert_eq!(set.len(), 1);
	assert_eq!(set.get(source()), Some(&root));
}

#[test]
fn a_block_consumes_what_verified_and_lifts_to_the_newest_root() {
	let sender = Sender::new();
	let data = payloads(1, 5);
	let root =
		sender.author(vec![(channel(US), data.clone()), (ack(US), vec![register(0).encode()])]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();

	block_on(receiver.on_root(source(), root, &chain.wants()));
	let record = chain.block(&receiver);

	assert_eq!(chain.frontier.leaf_count(), 5, "every payload consumed");
	assert_eq!(chain.register, Some(register(0)), "the register read");
	assert_eq!(record.entries[&source()].len(), 2);
	assert_requires(&receiver, &[record], root);
	assert_eq!(sender.requests(ack(US)).len(), 1, "a register fits the first head request");
}

#[test]
fn a_budget_cut_ends_mid_stream_and_lifts_from_the_held_binding() {
	let sender = Sender::new();
	let root = sender.author(vec![(channel(US), payloads(1, 5))]);
	let budget = Budget { max_payloads: 2, ..Budget::default() };
	let receiver = receiver(&sender, budget);
	let mut chain = Chain::default();

	block_on(receiver.on_root(source(), root, &chain.wants()));
	let first = chain.block(&receiver);
	assert_eq!(chain.frontier.leaf_count(), 2);
	// The endpoint is behind the root: its lift is rebased from the held one, with no request.
	assert!(sender.requests(channel(US)).iter().all(
		|request| matches!(request, MessagesRequest::Range { max_bytes, .. } if *max_bytes > 0)
	));
	assert_requires(&receiver, &[first.clone()], root);

	// The next block continues from the stored frontier; the two form one bundle.
	let second = chain.block(&receiver);
	assert_eq!(chain.frontier.leaf_count(), 4);
	assert_requires(&receiver, &[first, second], root);
}

#[test]
fn a_block_cut_before_an_inadmissible_payload_lifts() {
	let sender = Sender::new();
	// A payload the runtime admits, then one it never does, sent in one block: every fetch returns
	// both, and binds only the endpoint after the second.
	let root = sender.author(vec![
		(ack(US), vec![register(0).encode()]),
		(channel(US), vec![vec![1, 0, 0xAB], vec![0xFF; 3]]),
	]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	block_on(receiver.on_root(source(), root, &chain.wants()));

	// The node offers both; `create_inherent` admits the first.
	let record = chain.cut_block(&receiver, 1);
	assert_eq!(chain.frontier.leaf_count(), 1);
	// The root is settled, so nothing asks for the cut endpoint's binding.
	block_on(receiver.on_root(source(), root, &chain.wants()));
	assert_eq!(sender.requests(channel(US)).len(), 1);
	// The lift extends the cut endpoint over the second payload to the root.
	assert_requires(&receiver, &[record], root);
}

#[test]
fn blocks_cut_short_of_a_proofs_only_binding_lift_as_a_bundle() {
	let sender = Sender::new();
	let root = sender.author(vec![(channel(US), payloads(1, 6))]);
	// Four payloads per block: each planned endpoint is behind the root, bound by a proofs-only
	// response.
	let receiver = receiver(&sender, Budget { max_payloads: 4, ..Budget::default() });
	let mut chain = Chain::default();
	block_on(receiver.on_root(source(), root, &chain.wants()));

	// The runtime admits one payload of the first four, then two of the next four.
	let first = chain.cut_block(&receiver, 1);
	let second = chain.cut_block(&receiver, 2);
	assert_eq!(chain.frontier.leaf_count(), 3);
	let cut = |r: &MessagesRequest| {
		matches!(r, MessagesRequest::Range { start: MessagePosition(1 | 3), .. })
	};
	assert!(!sender.requests(channel(US)).iter().any(cut), "no cut endpoint is fetched");
	assert_requires(&receiver, &[first.clone()], root);
	assert_requires(&receiver, &[first, second], root);
}

#[test]
fn a_bundle_lifts_to_a_newer_root_with_a_skip_proof_between_reads() {
	let sender = Sender::new();
	let root1 =
		sender.author(vec![(channel(US), payloads(1, 3)), (ack(US), vec![register(0).encode()])]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();

	block_on(receiver.on_root(source(), root1, &chain.wants()));
	let first = chain.block(&receiver);
	assert_requires(&receiver, &[first.clone()], root1);

	// The source moves on: more data, and three registers of which the node reads the newest.
	let root2 = sender.author(vec![
		(channel(US), payloads(2, 2)),
		(ack(US), (1..=3).map(|i| register(i).encode()).collect()),
	]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	let second = chain.block(&receiver);
	assert_eq!(chain.frontier.leaf_count(), 5);
	assert_eq!(chain.register, Some(register(3)));
	assert_eq!(chain.read_at, Some(3), "two leaves skipped");

	// The first block alone now lifts to the newer root as well: its endpoints were rebound.
	assert_requires(&receiver, &[first.clone()], root2);
	// Both blocks: the second read skipped leaves, and the skip proof verifies.
	assert_requires(&receiver, &[first, second], root2);
}

#[test]
fn a_skip_proof_that_failed_at_import_is_fetched_by_a_later_round() {
	let sender = Sender::new();
	let root1 =
		sender.author(vec![(channel(US), payloads(1, 3)), (ack(US), vec![register(0).encode()])]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	let first = chain.block(&receiver);

	let root2 = sender.author(vec![
		(channel(US), payloads(2, 2)),
		(ack(US), (1..=3).map(|i| register(i).encode()).collect()),
	]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	// The skip proof's first page, from where the first read ended, fails once at import.
	*sender.refuse_range_once_at.lock() = Some(MessagePosition(1));
	let second = chain.block(&receiver);
	assert_eq!(chain.read_at, Some(3), "two leaves skipped");
	assert!(sender.refuse_range_once_at.lock().is_none(), "the skip proof fetch failed");
	let bundle = [first, second];
	assert!(receiver.assemble_newest(&bundle, &BTreeMap::from([(source(), root2)])).is_err());

	// The peer is back. A later round under the same root, with no restart or reimport, lets
	// the same bundle assemble.
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	assert_requires(&receiver, &bundle, root2);
}

#[test]
fn skip_proofs_verify_from_the_peaks_and_the_leaves() {
	let all = payloads(5, 40);
	let leaves: Vec<_> = all.iter().map(|p| leaf_hash(p)).collect();
	for from in 0..12usize {
		for to in from + 1..=40 {
			let start = frontier_at(&all, from);
			let proof = skip_proof(&start, &leaves[from..to]).expect("a proof");
			assert_eq!(
				proof.calculate_root(&start),
				Ok(frontier_at(&all, to).root()),
				"{from} to {to}"
			);
		}
	}
}

#[test]
fn a_returning_channel_fetches_past_its_previous_roots_reach() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let first = payloads(1, 1);
	let root = sender.author(vec![(channel(US), first.clone())]);
	block_on(receiver.on_root(source(), root, &lanes(1, false)));

	let next = payloads(2, 1);
	let root = sender.author(vec![(channel(US), next.clone())]);
	block_on(receiver.on_root(source(), root, &lanes(0, false)));
	let mut wants = lanes(1, false);
	wants.channels.insert(in_id(0), frontier_at(&first, 1));
	block_on(receiver.on_root(source(), root, &wants));

	let offer = offer(&receiver, &view_of(wants), &[]);
	assert_eq!(offer.channels.get(&in_id(0)), Some(&next));
}

#[test]
fn a_new_register_watch_fetches_under_an_already_settled_root() {
	let sender = Sender::new();
	let accepted = register(0);
	let root =
		sender.author(vec![(channel(US), payloads(1, 1)), (ack(US), vec![accepted.encode()])]);
	let receiver = receiver(&sender, Budget::default());
	let before = lanes(1, false);
	block_on(receiver.on_root(source(), root, &before));
	assert!(receiver.is_settled(&source(), &root, &before));

	let after = lanes(1, true);
	block_on(receiver.on_root(source(), root, &after));
	let offer = offer(&receiver, &view_of(after), &[]);
	assert!(offer.registers.contains_key(&out_id()), "offer the newly watched register");
}

#[test]
fn a_register_at_or_below_the_cursor_is_not_offered() {
	let sender = Sender::new();
	let root1 = sender.author(vec![(ack(US), vec![register(0).encode()])]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();

	block_on(receiver.on_root(source(), root1, &chain.wants()));
	let first = chain.block(&receiver);
	assert_eq!(first.entries[&source()].len(), 1);
	assert_eq!(chain.cursor(), 1);

	// A newer root whose head is still the applied leaf: nothing to consume.
	let root2 = sender.author(vec![(channel(US), vec![vec![1]])]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	assert!(offer(&receiver, &chain.view(), &[]).registers.is_empty());

	// A head at the cursor is offered.
	let root3 = sender.author(vec![(ack(US), vec![register(0).encode()])]);
	block_on(receiver.on_root(source(), root3, &chain.wants()));
	let data = offer(&receiver, &chain.view(), &[]);
	assert_eq!(data.registers[&out_id()].frontier.leaf_count(), 1);
}

#[test]
fn an_undecodable_register_head_is_fetched_once_and_omitted() {
	let sender = Sender::new();
	let root = sender.author(vec![(ack(US), vec![vec![7; 100]])]);
	let receiver = receiver(&sender, Budget::default());
	let chain = Chain::default();

	block_on(receiver.on_root(source(), root, &chain.wants()));
	assert_eq!(sender.requests(ack(US)), [crate::tests::head(ack(US), root)]);
	assert!(offer(&receiver, &chain.view(), &[]).registers.is_empty());
}

#[test]
fn an_unwritten_stream_is_polled_again_under_the_same_root() {
	let sender = Sender::new();
	let root = sender.author(vec![(channel(9), payloads(1, 2))]);

	for (wants, stream) in [(lanes(1, false), channel(US)), (lanes(0, true), ack(US))] {
		let receiver = receiver(&sender, Budget::default());
		block_on(receiver.on_root(source(), root, &wants));
		let attempts = sender.requests(stream).len();
		assert!(!receiver.is_settled(&source(), &root, &wants));
		block_on(receiver.on_root(source(), root, &wants));
		assert!(sender.requests(stream).len() > attempts);
	}

	// Past cursor 0 the stream cannot be missing: the round stays open.
	let receiver_2 = receiver(&sender, Budget::default());
	let mut wants = lanes(1, false);
	wants.channels.insert(in_id(0), frontier_at(&payloads(1, 2), 2));
	block_on(receiver_2.on_root(source(), root, &wants));
	assert!(!receiver_2.is_settled(&source(), &root, &wants));
	let mut wants = lanes(0, false);
	wants.registers.insert(out_id(), MessagePosition(1));
	block_on(receiver_2.on_root(source(), root, &wants));
	assert!(!receiver_2.is_settled(&source(), &root, &wants));
}

#[test]
fn a_channel_fetch_must_start_from_the_stored_frontier() {
	let sender = Sender::new();
	let data = payloads(1, 5);
	let root = sender.author(vec![(channel(US), data.clone())]);

	// A stored frontier of other messages: no peer's response starts from it.
	let receiver_a = receiver(&sender, Budget::default());
	let mut wants = lanes(1, false);
	wants.channels.insert(in_id(0), frontier_at(&payloads(9, 2), 2));
	block_on(receiver_a.on_root(source(), root, &wants));
	assert!(!receiver_a.is_settled(&source(), &root, &wants));
	assert!(offer(&receiver_a, &view_of(wants), &[]).is_empty());

	// The true frontier of the first two messages is accepted.
	let receiver_b = receiver(&sender, Budget::default());
	let mut wants = lanes(1, false);
	wants.channels.insert(in_id(0), frontier_at(&data, 2));
	block_on(receiver_b.on_root(source(), root, &wants));
	assert!(receiver_b.is_settled(&source(), &root, &wants));
	let consumed = offer(&receiver_b, &view_of(wants), &[]);
	assert_eq!(consumed.channels[&in_id(0)], data[2..].to_vec());

	// A sibling receiver parent has consumed two different messages at the same positions.
	let mut fork = lanes(1, false);
	fork.channels.insert(in_id(0), frontier_at(&payloads(9, 2), 2));
	let offered = offer(&receiver_b, &view_of(fork), &[]);
	assert!(offered.channels.is_empty(), "an endpoint off the source's stream is not offered");
}

#[test]
fn nothing_is_consumed_without_a_root_or_a_peer() {
	let sender = Sender::new();
	sender.author(vec![(channel(US), payloads(1, 2))]);
	let receiver = receiver(&sender, Budget::default());
	let chain = Chain::default();
	assert!(offer(&receiver, &chain.view(), &[]).is_empty(), "no root yet");
	assert_eq!(
		receiver.assemble_newest(&[], &BTreeMap::new()).unwrap().len(),
		0,
		"an empty bundle has no lifts"
	);

	// A source without peers: the root is noted, nothing verifies, nothing is consumed.
	let other = ParaId::from(SOURCE + 1);
	let wants = lanes(1, false);
	block_on(receiver.on_root(other, StreamsRoot(Default::default()), &wants));
	let view = ChainView { sources: BTreeMap::from([(other, wants)]) };
	assert!(offer(&receiver, &view, &[]).is_empty());
}

#[test]
fn a_failed_fetch_is_retried_under_the_same_root() {
	let sender = Sender::new();
	let root = sender.author(vec![(channel(US), payloads(1, 2))]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let wants = lanes(1, false);

	// The first round fails: the root is noted but not settled, and nothing is consumed.
	*sender.down.write() = true;
	block_on(receiver.on_root(source(), root, &wants));
	assert!(!receiver.is_settled(&source(), &root, &wants));
	assert!(offer(&receiver, &chain.view(), &[]).is_empty());

	// The source does not move, yet the next round under the same root fetches again.
	*sender.down.write() = false;
	block_on(receiver.on_root(source(), root, &wants));
	let record = chain.block(&receiver);
	assert_eq!(chain.frontier.leaf_count(), 2);
	assert_requires(&receiver, &[record], root);
	assert!(receiver.is_settled(&source(), &root, &wants));
}

#[test]
fn the_first_peer_asked_rotates_every_round() {
	let sender = Sender::with_peers(2);
	let receiver = receiver(&sender, Budget::default());
	let wants = lanes(1, false);

	let mut first_peers = Vec::new();
	for tag in 0..4 {
		let before = sender.log.lock().len();
		let root = sender.author(vec![(channel(US), payloads(tag, 1))]);
		block_on(receiver.on_root(source(), root, &wants));
		first_peers.push(sender.log.lock()[before].0);
	}
	assert_ne!(first_peers[0], first_peers[1]);
	assert_eq!(first_peers[0], first_peers[2]);
	assert_eq!(first_peers[1], first_peers[3]);
}

#[test]
fn final_blocks_are_not_rebound_to_newer_roots() {
	let sender = Sender::new();
	let root1 = sender.author(vec![(channel(US), payloads(1, 3))]);
	let receiver = receiver(&sender, Budget { max_payloads: 1, ..Budget::default() });
	let mut chain = Chain::default();
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	let first = chain.block(&receiver);

	// Block 1 is final, so it is never bundled again: a newer root does not fetch its binding.
	receiver.on_finalized(1, &chain.view());
	let root2 = sender.author(vec![(channel(US), payloads(2, 1))]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	let at_one = |r: &MessagesRequest| matches!(r, MessagesRequest::Range { under, start: MessagePosition(1), .. } if *under == root2);
	assert!(!sender.requests(channel(US)).iter().any(at_one));
	// Its lift to the newer root still follows from the payloads the pool keeps past it.
	assert_requires(&receiver, &[first], root2);
	// An unfinalized block lifts to the newest root.
	let second = chain.block(&receiver);
	assert_requires(&receiver, &[second], root2);
}

#[test]
fn payloads_survive_a_best_cursor_that_a_reorg_drops() {
	let sender = Sender::new();
	let data = payloads(1, 5);
	let root1 = sender.author(vec![(channel(US), data.clone())]);
	let receiver = receiver(&sender, Budget::default());
	let at_zero = lanes(1, false);
	block_on(receiver.on_root(source(), root1, &at_zero));

	// The best chain moved to cursor 3 on a fork, and the next root is fetched for that cursor.
	let more = payloads(2, 2);
	let root2 = sender.author(vec![(channel(US), more.clone())]);
	let mut at_three = lanes(1, false);
	at_three.channels.insert(in_id(0), frontier_at(&data, 3));
	block_on(receiver.on_root(source(), root2, &at_three));
	assert!(receiver.is_settled(&source(), &root2, &at_three));

	// The fork is dropped; the chain whose cursor is 0 is best again and still has all seven.
	assert!(receiver.is_settled(&source(), &root2, &at_zero));
	let consumed = offer(&receiver, &view_of(at_zero.clone()), &[]);
	assert_eq!(consumed.channels[&in_id(0)], [data.clone(), more].concat());

	// Only finality at cursor 3 lets the first three go; a cursor of 0 is then uncovered.
	receiver.on_finalized(1, &view_of(at_three));
	assert!(!receiver.is_settled(&source(), &root2, &at_zero));
	assert!(offer(&receiver, &view_of(at_zero), &[]).is_empty());
}

#[test]
fn a_round_fetches_all_three_pages_of_a_channel() {
	let sender = Sender::new();
	let leaves = vec![vec![7; 64 * 1024]; 48];
	let root = sender.author(vec![(lane(0), leaves.clone())]);
	let receiver = receiver(
		&sender,
		Budget { max_payloads: 48, max_bytes: 3 * 1024 * 1024, ..Budget::default() },
	);
	let wants = lanes(1, false);
	block_on(receiver.on_root(source(), root, &wants));
	assert!(receiver.is_settled(&source(), &root, &wants));
	assert_eq!(sender.requests(lane(0)).len(), 3);
	let data = offer(&receiver, &view_of(wants), &[]);
	assert_eq!(data.channels[&in_id(0)].len(), leaves.len());
	assert_requires(&receiver, &[Chain::default().enact(&data)], root);
}

#[test]
fn a_failed_second_page_resumes_at_the_verified_prefix() {
	let sender = Sender::new();
	let root = sender.author(vec![(lane(0), vec![vec![7; 64 * 1024]; 32])]);
	let receiver = receiver(
		&sender,
		Budget { max_payloads: 32, max_bytes: 2 * 1024 * 1024, ..Budget::default() },
	);
	let wants = lanes(1, false);
	*sender.refuse_range_once_at.lock() = Some(MessagePosition(16));
	block_on(receiver.on_root(source(), root, &wants));
	assert_eq!(sender.requests(lane(0)).len(), 2);
	assert!(!receiver.is_settled(&source(), &root, &wants));
	let partial = offer(&receiver, &view_of(wants.clone()), &[]);
	assert_eq!(partial.channels[&in_id(0)].len(), 16);
	assert_requires(&receiver, &[Chain::default().enact(&partial)], root);

	block_on(receiver.on_root(source(), root, &wants));
	assert!(receiver.is_settled(&source(), &root, &wants));
	let requests = sender.requests(lane(0));
	assert_eq!(requests.len(), 3);
	assert!(matches!(
		requests.last(),
		Some(MessagesRequest::Range { start: MessagePosition(16), .. })
	));
}

#[test]
fn a_round_stops_at_either_channel_buffer_limit() {
	for (size, count, per_page) in [
		(
			MAX_SPECULATIVE_MESSAGE_LEN as usize,
			100,
			FETCH_MAX_BYTES as usize / MAX_SPECULATIVE_MESSAGE_LEN as usize,
		),
		(1, MAX_BUFFERED_PAYLOADS + 1, crate::archive::MAX_LEAVES_PER_RESPONSE as usize),
	] {
		let sender = Sender::new();
		let root = sender.author(vec![(lane(0), vec![vec![7; size]; count])]);
		let receiver = receiver(
			&sender,
			Budget { max_payloads: u32::MAX, max_bytes: u64::MAX, ..Budget::default() },
		);
		let wants = lanes(1, false);
		block_on(receiver.on_root(source(), root, &wants));
		let cap = MAX_BUFFERED_PAYLOADS.min((MAX_BUFFERED_BYTES as usize).div_ceil(size));
		let pages = cap.div_ceil(per_page);
		assert_eq!(sender.requests(lane(0)).len(), pages);
		let data = offer(&receiver, &view_of(wants.clone()), &[]);
		assert_eq!(data.channels[&in_id(0)].len(), pages * per_page);
		assert!(receiver.is_settled(&source(), &root, &wants));

		let next = sender.author(vec![(ack(US), vec![register(0).encode()])]);
		block_on(receiver.on_root(source(), next, &wants));
		let requests = sender.requests(lane(0));
		assert_eq!(requests.len(), pages + 1);
		assert!(
			matches!(requests.last(), Some(MessagesRequest::Range { max_bytes: 0, under, .. }) if *under == next)
		);
	}
}

#[test]
fn a_backlogged_channel_does_not_take_every_block() {
	let sender = Sender::new();
	let root = sender.author(vec![(lane(0), payloads(1, 5)), (lane(1), payloads(2, 5))]);
	let receiver = receiver(&sender, Budget { max_payloads: 3, ..Budget::default() });
	let wants = lanes(2, false);
	block_on(receiver.on_root(source(), root, &wants));
	let view = view_of(wants);

	// Both channels hold more than a block's budget; each block starts at the next one.
	let first = |data: MessagingInherentData| *data.channels.keys().next().unwrap();
	assert_eq!(first(offer(&receiver, &view, &[])), in_id(0));
	assert_eq!(first(offer(&receiver, &view, &[])), in_id(1));
}

#[test]
fn the_stream_budget_shares_slots_between_registers_and_channels() {
	let sender = Sender::new();
	let root = sender.author(vec![
		(lane(0), payloads(1, 1)),
		(lane(1), payloads(2, 1)),
		(ack(US), vec![register(0).encode()]),
	]);
	let offer = |max_streams, wants| {
		let receiver = receiver(&sender, Budget { max_streams, ..Budget::default() });
		block_on(receiver.on_root(source(), root, &wants));
		offer(&receiver, &view_of(wants), &[])
	};

	// Within the budget, all three streams fit.
	assert_eq!(offer(16, lanes(2, true)).len(), 3);
	// Two slots: the register read takes its half, and one channel gets the other.
	let data = offer(2, lanes(2, true));
	assert_eq!((data.len(), data.registers.len(), data.channels.len()), (2, 1, 1));
	// One slot: registers get none of it before channels, as in the runtime's trim.
	let data = offer(1, lanes(2, true));
	assert_eq!((data.len(), data.channels.len()), (1, 1));
	// One slot and no channel data: the register read takes the slot after the channels.
	let data = offer(1, lanes(0, true));
	assert_eq!((data.len(), data.registers.len()), (1, 1));
}

#[test]
fn authoring_uses_only_locally_bound_items() {
	let sender = Sender::new();
	let root = sender.author(vec![(lane(0), payloads(1, 5)), (lane(1), payloads(2, 5))]);
	let receiver = receiver(&sender, Budget::default());
	let wants = lanes(2, false);
	block_on(receiver.on_root(source(), root, &wants));
	let newest = sender.author(vec![(lane(0), payloads(3, 1))]);
	block_on(receiver.on_root(source(), newest, &lanes(1, false)));

	*sender.forbid_requests.write() = true;
	let data = offer(&receiver, &view_of(wants), &[]);
	assert_eq!(data.channels.len(), 1);
	assert_eq!(data.channels[&in_id(0)].len(), 6);
	assert_requires(&receiver, &[Chain::default().enact(&data)], newest);
}

fn add_second_source(
	receiver: &Receiver<u64, Sender>,
	root: StreamsRoot,
	view: &mut ChainView,
) -> InChannelId {
	let sender = SECOND_SOURCE.into();
	let id = InChannelId { sender, ..in_id(0) };
	let wants = SourceWants {
		channels: BTreeMap::from([(id, MmrFrontier::new())]),
		registers: BTreeMap::new(),
	};
	block_on(receiver.on_root(sender, root, &wants));
	view.sources.insert(sender, wants);
	id
}

#[test]
fn an_item_bound_only_under_an_older_root_leaves_its_slot_to_another_source() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget { max_streams: 1, ..Budget::default() });
	let wants = lanes(1, false);
	let old = sender.author(vec![(lane(0), payloads(1, 1))]);
	block_on(receiver.on_root(source(), old, &wants));
	let newest = sender.author(vec![(lane(0), payloads(2, 1))]);
	let mut view = view_of(wants);
	let second = add_second_source(&receiver, newest, &mut view);
	let roots = BTreeMap::from([(source(), newest), (second.sender, newest)]);

	*sender.down.write() = true;
	let data = receiver.inherent_data(&view, &roots, &[]);
	assert_eq!(data.channels.keys().copied().collect::<Vec<_>>(), [second]);
}

#[test]
fn an_unbound_earlier_endpoint_leaves_its_sources_slot_to_another_source() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget { max_streams: 1, ..Budget::default() });
	let mut chain = Chain::default();
	let (first, _, newest) = a_round_before_block_one_is_imported(&sender, &receiver, &mut chain);
	let mut view = view_of(lanes(1, false));
	let second = add_second_source(&receiver, newest, &mut view);
	*sender.down.write() = true;

	// A's channel lifts on its own. The next rotation visits A first in the two-source view.
	assert!(offer(&receiver, &view_of(lanes(1, false)), &[])
		.channels
		.contains_key(&in_id(0)));
	let data = offer(&receiver, &view, &[first]);
	assert_eq!(data.channels.keys().copied().collect::<Vec<_>>(), [second]);
}

/// A relay reorg includes another source block 2 than the one whose sends the pool holds: the
/// rounds under the new root, and the blocks built meanwhile.
fn rounds_after_a_reorg(
	receiver: &Receiver<u64, Sender>,
	chain: &mut Chain,
	root: StreamsRoot,
) -> Vec<ConsumptionRecord> {
	(0..3)
		.map(|_| {
			block_on(receiver.on_root(source(), root, &chain.wants()));
			chain.block(receiver)
		})
		.collect()
}

#[test]
fn payloads_of_an_abandoned_sender_fork_are_replaced() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let first = payloads(1, 1);
	let root1 =
		sender.author(vec![(ack(US), vec![register(0).encode()]), (channel(US), first.clone())]);
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	chain.block(&receiver);

	// Block 2's three sends are fetched, not consumed yet.
	let at_fork = sender.model.read().clone();
	let root2 = sender.author(vec![(channel(US), payloads(2, 3))]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	assert!(receiver.is_settled(&source(), &root2, &chain.wants()));

	// The other block 2 sent four others at those positions.
	sender.fork_at(1, at_fork);
	let other = payloads(3, 4);
	let root2b = sender.author(vec![(channel(US), other.clone())]);
	assert_eq!(
		served(&sender.archive.read(), &messages(channel(US), 1, root2, u32::MAX)),
		Ok(payloads(2, 3))
	);
	assert_eq!(
		served(&sender.archive.read(), &messages(channel(US), 1, root2b, u32::MAX)),
		Ok(other.clone())
	);
	let records = rounds_after_a_reorg(&receiver, &mut chain, root2b);
	assert_eq!(
		chain.frontier,
		frontier_at(&[first, other].concat(), 5),
		"the new fork is consumed"
	);
	assert!(receiver.is_settled(&source(), &root2b, &chain.wants()));
	assert_requires(&receiver, &records[..1], root2b);
	let winner = sender.branch.lock()[1];
	sender.archive.write().retain(winner, Some(&BTreeMap::new()), 0).unwrap();
	assert_eq!(
		served(&sender.archive.read(), &messages(channel(US), 1, root2, u32::MAX)),
		Err(cumulus_primitives_spec_messaging_protocol::FetchError::UnknownRoot)
	);
	assert!(served(&sender.archive.read(), &messages(channel(US), 1, root2b, u32::MAX)).is_ok());
}

#[test]
fn a_late_import_cannot_restore_a_finalized_source_watch() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let root = sender.author(vec![(channel(US), payloads(1, 1))]);
	block_on(receiver.on_root(source(), root, &chain.wants()));
	let record = chain.block(&receiver);
	assert!(receiver.live_sources().contains(&source()));

	receiver.on_finalized(1, &chain.view());
	receiver.note_block(1, 0, 1, true, record);
	assert!(!receiver.live_sources().contains(&source()));
}

#[test]
fn receiver_finality_retires_a_watch_for_consumption_on_a_losing_sender_fork() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let root = sender.author(vec![(channel(US), payloads(1, 1))]);
	block_on(receiver.on_root(source(), root, &chain.wants()));
	let record = chain.block(&receiver);
	assert!(record.entries.contains_key(&source()));

	sender.fork_at(0, Model::default());
	let sibling = sender.author(vec![(channel(US), payloads(2, 1))]);
	let winner = sender.branch.lock()[0];
	sender.archive.write().retain(winner, Some(&BTreeMap::new()), 0).unwrap();
	block_on(receiver.on_root(source(), sibling, &SourceWants::default()));
	assert!(receiver.live_sources().contains(&source()));
	receiver.on_finalized(chain.number, &ChainView::default());
	assert!(!receiver.live_sources().contains(&source()));
}

#[test]
fn payloads_past_the_end_of_a_shorter_fork_are_replaced() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let first = payloads(1, 1);
	let root1 = sender.author(vec![(channel(US), first.clone())]);
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	chain.block(&receiver);
	let at_fork = sender.model.read().clone();
	let root2 = sender.author(vec![(channel(US), payloads(2, 3))]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));

	// The other block 2 sent two others: the stream ends before the held payloads do, and the
	// source sends nothing more.
	sender.fork_at(1, at_fork);
	let other = payloads(3, 2);
	let root2b = sender.author(vec![(channel(US), other.clone())]);
	let records = rounds_after_a_reorg(&receiver, &mut chain, root2b);
	assert_eq!(
		chain.frontier,
		frontier_at(&[first, other].concat(), 3),
		"the new fork is consumed"
	);
	assert_requires(&receiver, &records[..1], root2b);
}

#[test]
fn a_full_buffer_of_an_abandoned_sender_fork_is_replaced() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let root1 = sender.author(vec![
		(ack(US), vec![register(0).encode()]),
		(channel(US), payloads(1, MAX_BUFFERED_PAYLOADS)),
	]);
	for _ in 0..8 {
		block_on(receiver.on_root(source(), root1, &chain.wants()));
	}
	assert!(receiver.is_settled(&source(), &root1, &chain.wants()), "the buffer is full");

	// The other block 1 sent as many others: fetching had paused, yet the pool is checked.
	sender.fork_at(0, Model::default());
	let other = payloads(2, MAX_BUFFERED_PAYLOADS);
	let root1b = sender.author(vec![(channel(US), other.clone())]);
	rounds_after_a_reorg(&receiver, &mut chain, root1b);
	let consumed = chain.frontier.leaf_count() as usize;
	assert!(consumed > 0, "the new fork is consumed");
	assert_eq!(chain.frontier, frontier_at(&other, consumed));
}

#[test]
fn a_forgotten_source_is_not_consumed_from() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let chain = Chain::default();
	let root = sender.author(vec![(channel(US), payloads(1, 2))]);
	block_on(receiver.on_root(source(), root, &chain.wants()));
	receiver.forget(&source());
	assert!(receiver.inherent_data(&chain.view(), &BTreeMap::new(), &[]).is_empty());
}

#[test]
fn a_block_built_before_its_source_is_forgotten_still_assembles_at_its_original_parent() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let root = sender.author(vec![(channel(US), payloads(1, 2))]);
	block_on(receiver.on_root(source(), root, &chain.wants()));
	let record = chain.block(&receiver);
	receiver.forget(&source());
	let records = [record];
	assert!(receiver.assemble_newest(&records, &BTreeMap::new()).is_err());
	assert_requires(&receiver, &records, root);
}

#[test]
fn payloads_ahead_of_an_older_root_are_kept() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let chain = Chain::default();
	let data = payloads(1, 3);
	let root1 = sender
		.author(vec![(ack(US), vec![register(0).encode()]), (channel(US), data[..1].to_vec())]);
	let root2 = sender.author(vec![(channel(US), data[1..].to_vec())]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));

	// The relay best block moves to a fork that has included only block 1, then back. The payloads
	// were ahead of its root, not another fork's: they are kept, and not fetched again.
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	assert!(receiver.is_settled(&source(), &root2, &chain.wants()));
	let starts: Vec<_> = sender
		.requests(channel(US))
		.iter()
		.filter_map(|request| match request {
			MessagesRequest::Range { max_bytes: FETCH_MAX_BYTES, start, .. } => Some(*start),
			_ => None,
		})
		.collect();
	assert_eq!(starts, [0, 3, 3].map(MessagePosition));
	let consumed = offer(&receiver, &chain.view(), &[]);
	assert_eq!(consumed.channels[&in_id(0)], data);
}

#[test]
fn an_advance_is_not_reused_for_another_forks_read() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let root1 = sender.author(vec![(ack(US), vec![register(0).encode()])]);
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	let first = chain.block(&receiver);
	let (at_one, at_fork) = (chain.clone(), sender.model.read().clone());

	// Block 2 reads the register at 3: the advance over 1 and 2 is fetched.
	let root2 = sender.author(vec![(ack(US), (1..=3).map(|i| register(i).encode()).collect())]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	let second = chain.block(&receiver);
	assert_requires(&receiver, &[first.clone(), second], root2);

	// A relay reorg includes another source block 2, with other registers at 1 to 3. A sibling of
	// our block 2 reads its register at 3: the same leaf counts, another advance.
	sender.fork_at(1, at_fork);
	let root2b = sender.author(vec![(ack(US), (4..=6).map(|i| register(i).encode()).collect())]);
	let mut fork = at_one;
	block_on(receiver.on_root(source(), root2b, &fork.wants()));
	let sibling = fork.enact(&offer(&receiver, &fork.view(), &[]));
	assert_eq!(fork.read_at, Some(3));
	block_on(receiver.on_block(102, 1, 2, true, sibling.clone()));
	assert_requires(&receiver, &[first, sibling], root2b);
}

/// Block 1 of a bundle reads the register under `root1`; a newer root's round runs before block 1
/// is imported, so it binds nothing of block 1. Return block 1's record and both roots.
fn a_round_before_block_one_is_imported(
	sender: &Sender,
	receiver: &Receiver<u64, Sender>,
	chain: &mut Chain,
) -> (ConsumptionRecord, StreamsRoot, StreamsRoot) {
	let root1 = sender.author(vec![(ack(US), vec![register(0).encode()])]);
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	let wants = chain.wants();
	let first = chain.enact(&offer(&receiver, &chain.view(), &[]));
	// The register moved on under the newer root, and the channel has data.
	let root2 =
		sender.author(vec![(ack(US), vec![register(1).encode()]), (channel(US), payloads(1, 2))]);
	block_on(receiver.on_root(source(), root2, &wants));
	assert!(receiver.is_settled(&source(), &root2, &wants));
	chain.number += 1;
	block_on(receiver.on_block(1, 0, 1, false, first.clone()));
	(first, root1, root2)
}

#[test]
fn a_bundle_straddling_a_new_root_lifts_to_one_root() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let (first, _, root2) = a_round_before_block_one_is_imported(&sender, &receiver, &mut chain);
	let wants = chain.wants();
	assert!(!receiver.is_settled(&source(), &root2, &wants));
	block_on(receiver.on_root(source(), root2, &wants));
	assert_requires(&receiver, std::slice::from_ref(&first), root2);
	assert!(receiver.is_settled(&source(), &root2, &wants));

	let requests = sender.log.lock().len();
	block_on(receiver.on_root(source(), root2, &wants));
	assert_eq!(sender.log.lock().len(), requests);

	// Block 2 of the same bundle consumes the channel under root 2; the register is read once per
	// bundle. Block 1's register read is bound under root 2 as well.
	let data = offer(&receiver, &chain.view(), &[first.clone()]);
	assert!(data.registers.is_empty());
	let second = chain.import(&receiver, &data);
	assert_eq!(chain.frontier.leaf_count(), 2);
	assert_requires(&receiver, &[first, second], root2);
}

#[test]
fn same_count_sibling_ack_reads_bind_on_their_respective_forks() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let stream = ack(US);
	let wants = lanes(0, true);
	let mut forks = Vec::new();
	for tag in [1, 2] {
		sender.fork_at(0, Model::default());
		let payloads = [register(tag).encode(), register(tag + 1).encode()];
		let root = sender.author(vec![(stream, payloads.to_vec())]);
		let interval =
			Interval { start: MmrFrontier::new().root(), end: frontier_at(&payloads, 1) };
		let record =
			ConsumptionRecord { entries: BTreeMap::from([(source(), vec![(stream, interval)])]) };
		block_on(receiver.on_block(tag, 0, 1, false, record.clone()));
		forks.push((root, record));
	}

	for (root, record) in forks {
		block_on(receiver.on_root(source(), root, &wants));
		assert_requires(&receiver, &[record], root);
	}
}

#[test]
fn a_source_whose_bundle_does_not_lift_to_its_newest_root_waits() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let (first, root1, _) = a_round_before_block_one_is_imported(&sender, &receiver, &mut chain);

	// Block 1's read cannot be bound under root 2: block 2 consumes nothing from the source, and
	// the bundle lifts to root 1.
	*sender.down.write() = true;
	let data = offer(&receiver, &chain.view(), &[first.clone()]);
	assert!(data.is_empty());
	let second = chain.import(&receiver, &data);
	assert_requires(&receiver, &[first, second], root1);
}

#[test]
fn the_receiver_futures_are_send() {
	fn send<T: Send>(_: &T) {}
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let chain = Chain::default();
	send(&receiver.on_root(source(), StreamsRoot(Default::default()), &chain.wants()));
	send(&offer(&receiver, &chain.view(), &[]));
	send(&receiver.on_block(1, 0, 1, false, ConsumptionRecord::default()));
}

#[test]
fn a_register_read_in_the_bundle_leaves_its_slot_to_a_channel() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget { max_streams: 2, ..Budget::default() });
	let mut chain = Chain::default();
	let root1 = sender.author(vec![(ack(US), vec![register(0).encode()])]);
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	let first = chain.block(&receiver);

	// A newer register and channel data; two stream slots per block, one of them for registers.
	let root2 =
		sender.author(vec![(ack(US), vec![register(1).encode()]), (channel(US), payloads(1, 2))]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	let view = chain.view();
	// The runtime reads the register once per bundle: it is not offered again.
	let data = offer(&receiver, &view, &[first.clone()]);
	assert!(data.registers.is_empty());
	assert_eq!(data.channels[&in_id(0)].len(), 2);
	// In the next bundle the newer register is read.
	let data = offer(&receiver, &view, &[]);
	assert_eq!(data.registers[&out_id()].frontier.leaf_count(), 1);
}

#[test]
fn reads_in_different_bundles_fetch_no_advance() {
	let sender = Sender::new();
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let root1 = sender.author(vec![(ack(US), vec![register(0).encode()])]);
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	let first = chain.enact(&offer(&receiver, &chain.view(), &[]));
	block_on(receiver.on_block(1, 0, 1, false, first));

	// Block 2 starts the next bundle and reads the register at 3: its candidate does not stitch
	// it to block 1's read, so the two leaves it skipped are not fetched.
	let root2 = sender.author(vec![(ack(US), (1..=3).map(|i| register(i).encode()).collect())]);
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	let second = chain.enact(&offer(&receiver, &chain.view(), &[]));
	assert_eq!(chain.read_at, Some(3));
	let fetched = sender.requests(ack(US)).len();
	block_on(receiver.on_block(2, 1, 2, false, second.clone()));
	assert_eq!(sender.requests(ack(US)).len(), fetched);
	assert!(!receiver.has_advance(&source(), ack(US), 1, 4));
	assert_requires(&receiver, &[second], root2);
}

/// A deterministic xorshift, so a failing run replays.
struct Rng(u64);

impl Rng {
	/// A number in `0..n`.
	fn below(&mut self, n: u64) -> u64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		self.0 % n
	}
}

#[test]
fn runtime_cuts_in_every_block_keep_consuming_and_every_bundle_lifts() {
	for seed in 1..=8u64 {
		let sender = Sender::new();
		let receiver = receiver(&sender, Budget { max_payloads: 8, ..Budget::default() });
		let mut chain = Chain::default();
		let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
		let mut sent = Vec::new();
		let mut tag = 0u8;
		let mut up_to = 0;
		let mut cuts = 0;
		// Chain states by block number, for the views of finalized blocks.
		let mut states = vec![chain.clone()];
		let mut author = |sender: &Sender, rng: &mut Rng, sent: &mut Vec<Vec<u8>>| {
			tag += 1;
			let data = payloads(tag, 1 + rng.below(12) as usize);
			sent.extend(data.iter().cloned());
			let mut sends = vec![(channel(US), data)];
			if rng.below(2) == 0 {
				up_to += 1;
				sends.push((ack(US), vec![register(up_to).encode()]));
			}
			sender.author(sends)
		};

		let root = author(&sender, &mut rng, &mut sent);
		block_on(receiver.on_root(source(), root, &chain.wants()));
		for _ in 0..30 {
			let mut planned_root = None;
			let size = 1 + rng.below(4);
			let mut records = Vec::new();
			for index in 0..size {
				if rng.below(3) == 0 {
					let root = author(&sender, &mut rng, &mut sent);
					block_on(receiver.on_root(source(), root, &chain.wants()));
				}
				let wants = chain.wants();
				let mut data = offer(&receiver, &chain.view(), &records);
				// `create_inherent` keeps a strict prefix of the channel item, and may drop the
				// register read.
				if let Some(planned) = data.channels.get_mut(&in_id(0)) {
					if planned.len() > 1 {
						let kept = 1 + rng.below(planned.len() as u64 - 1);
						planned.truncate(kept as usize);
						cuts += 1;
					}
				}
				if rng.below(3) == 0 {
					data.registers.clear();
				}
				let record = chain.enact(&data);
				if !record.entries.is_empty() {
					planned_root = receiver.newest_root(&source());
				}
				// A newer root's round may run before the block is imported, on the parent's view,
				// and fail: its retry waits for the next relay block.
				if rng.below(4) == 0 {
					let root = author(&sender, &mut rng, &mut sent);
					*sender.down.write() = rng.below(3) == 0;
					block_on(receiver.on_root(source(), root, &wants));
					*sender.down.write() = false;
				}
				chain.number += 1;
				block_on(receiver.on_block(
					chain.number,
					chain.number - 1,
					chain.number,
					index > 0,
					record.clone(),
				));
				states.push(chain.clone());
				records.push(record);
			}
			// Finality of a block before the bundle may arrive before its collation is assembled.
			if rng.below(2) == 0 {
				let finalized = (chain.number - size).saturating_sub(rng.below(4));
				receiver.on_finalized(finalized, &states[finalized as usize].view());
			}
			if let Some(root) = planned_root {
				assert_requires(&receiver, &records, root);
			}
			// Finality trails the best block by up to two bundles.
			let finalized = chain.number.saturating_sub(rng.below(8));
			receiver.on_finalized(finalized, &states[finalized as usize].view());
		}

		assert!(cuts >= 20, "seed {seed}: only {cuts} cuts");
		// With no more cuts the channel drains: nothing was skipped or lost.
		let root = sender.author(vec![]);
		block_on(receiver.on_root(source(), root, &chain.wants()));
		while chain.frontier.leaf_count() < sent.len() as u64 {
			let before = chain.frontier.leaf_count();
			let record = chain.block(&receiver);
			assert!(chain.frontier.leaf_count() > before, "seed {seed}: the channel drains");
			assert_requires(&receiver, &[record], root);
		}
		assert_eq!(chain.frontier, frontier_at(&sent, sent.len()), "seed {seed}");
	}
}

#[test]
fn a_cut_endpoint_keeps_its_lift_material_past_finality() {
	let sender = Sender::new();
	let root1 = sender.author(vec![(channel(US), payloads(1, 10))]);
	let receiver = receiver(&sender, Budget { max_payloads: 6, ..Budget::default() });
	let mut chain = Chain::default();
	block_on(receiver.on_root(source(), root1, &chain.wants()));
	// The node plans six payloads and binds their end; the runtime keeps two.
	let record = chain.cut_block(&receiver, 2);

	// A newer root's round fails, so the cut endpoint is bound under no newer root.
	let root2 = sender.author(vec![(channel(US), payloads(2, 1))]);
	*sender.down.write() = true;
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	// A finality notification for an earlier block prunes the pool before the collation is
	// assembled.
	receiver.on_finalized(0, &Chain::default().view());
	assert_requires(&receiver, &[record], root1);
}

#[test]
fn a_register_read_assembles_when_finality_lands_before_its_import() {
	let sender = Sender::new();
	let root1 =
		sender.author(vec![(channel(US), payloads(1, 5)), (ack(US), vec![register(0).encode()])]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let wants = chain.wants();
	block_on(receiver.on_root(source(), root1, &wants));
	// Built under root1, not imported yet.
	let data = offer(&receiver, &chain.view(), &[]);
	let record = chain.enact(&data);
	// A newer root moves the `Ack` head, and an earlier block is finalized.
	let root2 = sender.author(vec![(ack(US), vec![register(1).encode()])]);
	block_on(receiver.on_root(source(), root2, &wants));
	receiver.on_finalized(0, &Chain::default().view());
	assert_requires(&receiver, &[record], root1);
}

#[test]
fn a_channel_item_assembles_when_finality_lands_before_its_import() {
	let sender = Sender::new();
	let root1 = sender.author(vec![(channel(US), payloads(1, 5))]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let wants = chain.wants();
	block_on(receiver.on_root(source(), root1, &wants));
	let data = offer(&receiver, &chain.view(), &[]);
	let record = chain.enact(&data);
	// A newer root's round binds nothing yet, and an earlier block is finalized.
	let root2 = sender.author(vec![(channel(US), payloads(2, 1))]);
	*sender.down.write() = true;
	block_on(receiver.on_root(source(), root2, &wants));
	receiver.on_finalized(0, &Chain::default().view());
	assert_requires(&receiver, &[record], root1);
}

#[test]
fn an_older_root_after_a_relay_reorg_consumes_what_it_commits() {
	let sender = Sender::new();
	let root1 = sender.author(vec![(channel(US), payloads(1, 5))]);
	let root2 = sender.author(vec![(channel(US), payloads(2, 5))]);
	let receiver = receiver(&sender, Budget::default());
	let mut chain = Chain::default();
	let wants = chain.wants();
	block_on(receiver.on_root(source(), root1, &wants));
	block_on(receiver.on_root(source(), root2, &wants));
	// The relay chain reorgs to a fork where only root1 is included.
	block_on(receiver.on_root(source(), root1, &wants));
	let record = chain.block(&receiver);
	assert_eq!(chain.frontier.leaf_count(), 5);
	assert_requires(&receiver, &[record], root1);

	// Root2 is included again: the payloads past root1 were kept.
	block_on(receiver.on_root(source(), root2, &chain.wants()));
	chain.block(&receiver);
	assert_eq!(chain.frontier.leaf_count(), 10);
}

#[test]
fn a_backlog_is_consumed_without_waiting_while_the_source_hangs() {
	let sender = Sender::new();
	let root = sender.author(vec![(channel(US), payloads(1, 10))]);
	let receiver = receiver(&sender, Budget { max_payloads: 2, ..Budget::default() });
	let mut chain = Chain::default();
	block_on(receiver.on_root(source(), root, &chain.wants()));
	*sender.forbid_requests.write() = true;
	chain.block(&receiver);
	assert_eq!(chain.frontier.leaf_count(), 2, "the held backlog is consumed");
}
