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

//! Every served response is checked with the requester's verifiers from the primitives, against
//! roots computed independently of the archive.

use crate::{
	fetch::{fetch, RequestError, Rotating, Transport},
	protocol,
	store::ArchiveStore,
	worker::backfill,
	Archive, ArchiveError, MemoryStore,
};
use codec::{Decode, Encode};
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{
	leaf_hash, streams_root::streams_root, MessagePosition, MmrFrontier, StreamId, StreamsRoot,
};
use cumulus_primitives_spec_messaging_protocol::{
	verify_messages, FetchError, FetchResponse, MessagesRequest, MessagesResponse, RangeResponse,
	MAX_MESSAGES_PER_RESPONSE, MAX_SPECULATIVE_MESSAGE_LEN,
};
use parking_lot::{Mutex, RwLock};
use sc_network::PeerId;
use std::{
	collections::BTreeMap,
	sync::{
		atomic::{AtomicUsize, Ordering},
		Arc,
	},
};

pub(crate) const EMPTY_RING: Option<&crate::relay::FinalizedRing> =
	Some(&crate::relay::FinalizedRing { covered: u64::MAX, roots: Vec::new() });

pub(crate) type TestArchive = Archive<u64, Arc<MemoryStore>>;

pub(crate) fn channel(peer: u32) -> StreamId {
	StreamId::Channel { recipient: peer.into(), domain: 0, num: 0 }
}

pub(crate) fn ack(peer: u32) -> StreamId {
	StreamId::Ack { recipient: peer.into(), domain: 0, num: 0 }
}

pub(crate) fn payloads(tag: u8, n: usize) -> Vec<Vec<u8>> {
	(0..n).map(|i| vec![tag, i as u8, 0xAB]).collect()
}

/// The frontier over the first `n` of `payloads`.
pub(crate) fn frontier_at(payloads: &[Vec<u8>], n: usize) -> MmrFrontier {
	let mut frontier = MmrFrontier::new();
	for payload in &payloads[..n] {
		frontier.append(leaf_hash(payload));
	}
	frontier
}

/// The chain's sends so far, per stream, to compute roots without the archive.
#[derive(Default, Clone)]
pub(crate) struct Model(BTreeMap<StreamId, Vec<Vec<u8>>>);

impl Model {
	pub(crate) fn send(&mut self, sends: &[(StreamId, Vec<Vec<u8>>)]) -> StreamsRoot {
		for (stream, payloads) in sends {
			self.0.entry(*stream).or_default().extend(payloads.iter().cloned());
		}
		self.root()
	}

	pub(crate) fn root(&self) -> StreamsRoot {
		let entries = self
			.0
			.iter()
			.map(|(stream, payloads)| (*stream, frontier_at(payloads, payloads.len()).root().0))
			.collect();
		streams_root(&entries).unwrap()
	}
}

/// Archive block `number` (hash = number) with `sends`, committing the model's root.
pub(crate) fn import(
	archive: &mut Archive<u64, impl ArchiveStore>,
	model: &mut Model,
	number: u64,
	sends: Vec<(StreamId, Vec<Vec<u8>>)>,
) -> StreamsRoot {
	let root = model.send(&sends);
	archive.import_block(number, number - 1, number, sends, Some(root)).unwrap();
	root
}

pub(crate) fn messages(
	stream: StreamId,
	start: u64,
	under: StreamsRoot,
	max_bytes: u32,
) -> MessagesRequest {
	MessagesRequest::Range { stream, under, start: MessagePosition(start), max_bytes }
}

pub(crate) fn head(stream: StreamId, under: StreamsRoot) -> MessagesRequest {
	MessagesRequest::Head { stream, under }
}

/// Serve and verify; return the verified payloads or the refusal.
pub(crate) fn served(
	archive: &Archive<u64, impl ArchiveStore>,
	req: &MessagesRequest,
) -> Result<Vec<Vec<u8>>, FetchError> {
	let resp = archive.serve_messages(req, u32::MAX)?;
	verify_messages(req, &resp).expect("a served response verifies");
	Ok(payloads_of(resp))
}

pub(crate) fn payloads_of(response: MessagesResponse) -> Vec<Vec<u8>> {
	match response {
		MessagesResponse::Range(range) => range.payloads.into_inner(),
		MessagesResponse::Head(head) => vec![head.payload.into_inner()],
	}
}

fn expect_range(response: MessagesResponse) -> RangeResponse {
	let MessagesResponse::Range(range) = response else { panic!("expected range") };
	range
}

/// A peer of [`ArchiveTransport`]: it answers from `archive`, optionally with a tampered payload.
pub(crate) struct TestPeer {
	pub(crate) archive: Arc<TestArchive>,
	pub(crate) tamper: bool,
}

/// A [`Transport`] whose peers call [`protocol::answer`] on in-memory archives.
pub(crate) struct ArchiveTransport(pub(crate) Vec<(PeerId, TestPeer)>);

#[async_trait::async_trait]
impl Transport for ArchiveTransport {
	fn peers(&self, _source: ParaId) -> Vec<PeerId> {
		self.0.iter().map(|(peer, _)| *peer).collect()
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		let (_, served) = self.0.iter().find(|(p, _)| *p == peer).ok_or("unknown peer")?;
		let answer = protocol::answer(&served.archive, &request).ok_or("refused")?;
		if !served.tamper {
			return Ok(answer);
		}
		let mut response = FetchResponse::decode(&mut &answer[..]).unwrap();
		if let Ok(resp) = &mut response {
			match resp {
				MessagesResponse::Range(range) => range.payloads[0][0] ^= 0xff,
				MessagesResponse::Head(head) => head.payload[0] ^= 0xff,
			}
		}
		Ok(response.encode())
	}
}

fn run_fetch(
	transport: &ArchiveTransport,
	req: &MessagesRequest,
	stored: Option<&MmrFrontier>,
) -> Result<MessagesResponse, RequestError> {
	futures::executor::block_on(fetch(transport, 1000.into(), req, stored))
}

fn honest(archive: &Arc<TestArchive>) -> (PeerId, TestPeer) {
	(PeerId::random(), TestPeer { archive: archive.clone(), tamper: false })
}

fn rotating(peers: Vec<(PeerId, TestPeer)>) -> Rotating<ArchiveTransport> {
	Rotating::new(Arc::new(ArchiveTransport(peers)))
}

/// A chain that sent 5 leaves on `channel(1)`, 3 on `ack(2)` and 2 on `channel(3)` before block
/// 10: an archive seeded there, and one that archived the history as block 1.
fn seeded_and_full() -> (TestArchive, Arc<TestArchive>, Model, StreamsRoot) {
	let mut model = Model::default();
	let sends =
		vec![(channel(1), payloads(1, 5)), (ack(2), payloads(2, 3)), (channel(3), payloads(3, 2))];
	let mut full = TestArchive::open(Arc::new(MemoryStore::default()));
	let root = import(&mut full, &mut model, 1, sends);
	let frontiers = model
		.0
		.iter()
		.map(|(stream, sent)| (*stream, frontier_at(sent, sent.len())))
		.collect();
	let mut seeded = TestArchive::open(Arc::new(MemoryStore::default()));
	seeded.seed(10, 9, 10, frontiers, None).unwrap();
	(seeded, Arc::new(full), model, root)
}

#[test]
fn a_backfill_must_lead_to_the_seeded_peaks() {
	let (mut seeded, _, model, root) = seeded_and_full();
	let sent = &model.0[&channel(1)];

	let mut forged = sent[2..].to_vec();
	forged[0][0] ^= 0xFF;
	let frontier = frontier_at(sent, 2);
	assert_eq!(seeded.backfill(channel(1), &frontier, &forged), Err(ArchiveError::Diverged));
	assert_eq!(seeded.backfill(channel(1), &frontier, &sent[2..4]), Err(ArchiveError::Diverged));
	assert_eq!(
		served(&seeded, &messages(channel(1), 2, root, u32::MAX)),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(5) })
	);

	seeded.backfill(channel(1), &frontier, &sent[2..]).unwrap();
	assert_eq!(served(&seeded, &messages(channel(1), 2, root, u32::MAX)), Ok(sent[2..].to_vec()));
	assert_eq!(seeded.backfill_range(&channel(1)), 0..2);
}

#[test]
fn a_delayed_backfill_cannot_restore_a_confirmed_prefix() {
	let (mut archive, _, base, seed_root) = seeded_and_full();
	let stream = channel(1);
	let mut a = base.clone();
	let mut b = base.clone();
	let root_a = import(&mut archive, &mut a, 11, vec![(stream, payloads(7, 1))]);
	let sends = vec![(stream, payloads(8, 1))];
	let root_b = b.send(&sends);
	archive.import_block(21, 10, 11, sends, Some(root_b)).unwrap();
	let sent = &base.0[&stream];
	archive.retain(10, Some(&[(stream, 3)].into()), u64::MAX, EMPTY_RING).unwrap();
	assert_eq!(archive.backfill(stream, &frontier_at(sent, 0), sent), Err(ArchiveError::Diverged));
	assert!(!archive.backfill_range(&stream).is_empty());
	archive.backfill(stream, &frontier_at(sent, 3), &sent[3..]).unwrap();
	for (root, model) in [(root_a, &a), (root_b, &b), (seed_root, &base)] {
		assert_eq!(
			served(&archive, &messages(stream, 3, root, u32::MAX)),
			Ok(model.0[&stream][3..].to_vec())
		);
		assert_eq!(
			served(&archive, &messages(stream, 2, root, u32::MAX)),
			Err(FetchError::OutsideHorizon { lowest: MessagePosition(3) })
		);
	}
}

#[test]
fn an_unreadable_floor_keeps_a_seeded_stream_pending() {
	let stream = channel(1);
	let (_, full, model, root) = seeded_and_full();
	let store = Arc::new(MemoryStore::default());
	let mut archive = TestArchive::open(store.clone());
	let frontiers = model.0.iter().map(|(s, sent)| (*s, frontier_at(sent, sent.len()))).collect();
	archive.seed(10, 9, 10, frontiers, None).unwrap();
	let archive = RwLock::new(archive);
	let transport = rotating(vec![honest(&full)]);
	archive
		.write()
		.retain(10, Some(&[(stream, 2)].into()), u64::MAX, EMPTY_RING)
		.unwrap();
	let mut key = b"spec-msg/archive/v1/f".to_vec();
	key.extend(stream.encode());
	let saved = store.get(&key).unwrap();
	let set_floor = |bytes| {
		store
			.commit(crate::Batch { insert: vec![(key.clone(), bytes)], delete: vec![] })
			.unwrap()
	};
	set_floor(vec![]);
	futures::executor::block_on(backfill(&archive, &10, 2000.into(), &transport));
	set_floor(saved);
	assert_eq!(archive.read().backfill_range(&stream), 2..5);
	futures::executor::block_on(backfill(&archive, &10, 2000.into(), &transport));
	assert!(archive.read().backfill_range(&stream).is_empty());
	assert_eq!(
		served(&archive.read(), &messages(stream, 2, root, u32::MAX)),
		Ok(model.0[&stream][2..].to_vec())
	);
}

#[test]
fn backfill_recovers_an_idle_checkpoint_before_or_after_worker_start() {
	use futures::FutureExt;

	for seeded_at_start in [true, false] {
		let (seeded, full, model, root) = seeded_and_full();
		let archive = RwLock::new(TestArchive::open(Arc::new(MemoryStore::default())));
		let transport = rotating(vec![honest(&full)]);
		let (finalize, finality) = futures::channel::mpsc::unbounded();
		let (tick, retry) = async_channel::bounded(1);
		let mut worker = Box::pin(crate::worker::backfill_loop(
			&archive,
			2000.into(),
			&transport,
			finality,
			|| retry.recv(),
		));
		if !seeded_at_start {
			// Finality arrives before the archiver has installed the checkpoint.
			finalize.unbounded_send(()).expect("worker is alive; qed");
			assert!(worker.as_mut().now_or_never().is_none());
		}
		*archive.write() = seeded;
		if !seeded_at_start {
			tick.try_send(()).expect("first retry; qed");
		}
		assert!(worker.as_mut().now_or_never().is_none());
		assert_eq!(
			served(&archive.read(), &messages(channel(1), 0, root, u32::MAX)),
			Ok(model.0[&channel(1)].clone())
		);
		drop(finalize);
		assert_eq!(worker.now_or_never(), Some(()));
	}
}

#[test]
fn a_round_backfills_each_seeded_stream_from_own_peers() {
	let (seeded, full, model, root) = seeded_and_full();
	let seeded = RwLock::new(seeded);
	let transport = rotating(vec![honest(&full)]);
	// Lane 1 has no applied ACK and needs all five leaves. Lane 3 is fully acknowledged.
	seeded
		.write()
		.retain(10, Some(&[(channel(1), 0), (channel(3), 2)].into()), u64::MAX, EMPTY_RING)
		.unwrap();
	futures::executor::block_on(backfill(&seeded, &10, 2000.into(), &transport));
	let seeded = seeded.read();
	assert!(model.0.keys().all(|stream| seeded.backfill_range(stream).is_empty()));
	assert_eq!(
		served(&seeded, &messages(channel(1), 0, root, u32::MAX)),
		Ok(model.0[&channel(1)].clone())
	);
	assert_eq!(served(&seeded, &head(ack(2), root)), Ok(vec![payloads(2, 3)[2].clone()]));
}

#[test]
fn a_register_sent_after_the_seed_does_not_hide_the_seeded_head() -> Result<(), ArchiveError> {
	let (mut seeded, full, mut model, root) = seeded_and_full();
	let mut full = Arc::into_inner(full).expect("only this test holds the peer; qed");
	let stream = ack(2);
	assert_eq!(seeded.backfill_range(&stream), 2..3);
	let sends = || vec![(stream, payloads(4, 1))];
	import(&mut full, &mut model.clone(), 2, sends());
	let next = import(&mut seeded, &mut model, 11, sends());
	seeded.retain(11, None, u64::MAX, EMPTY_RING)?;

	let seeded = RwLock::new(seeded);
	let transport = rotating(vec![honest(&Arc::new(full))]);
	futures::executor::block_on(backfill(&seeded, &11, 2000.into(), &transport));
	let seeded = seeded.read();
	assert_eq!(served(&seeded, &head(stream, root)), Ok(vec![model.0[&stream][2].clone()]));
	assert_eq!(served(&seeded, &head(stream, next)), Ok(vec![model.0[&stream][3].clone()]));
	assert!(seeded.backfill_range(&stream).is_empty());
	Ok(())
}

#[test]
fn backfill_and_proofs_respect_both_archives_retention_windows() -> Result<(), ArchiveError> {
	let (lane, register) = (channel(1), ack(2));
	let marks = [(lane, 2), (channel(3), 2)].into();
	// How many blocks this node and its peer keep behind the finalized one.
	for (keep, peer_keep) in [(0, 1), (1, 0), (1, 1)] {
		let (mut node, peer, mut model, old) = seeded_and_full();
		let mut peer = Arc::into_inner(peer).expect("only this test holds the peer; qed");
		let sends = vec![(register, payloads(8, 1))];
		let new = import(&mut peer, &mut model.clone(), 2, sends.clone());
		import(&mut node, &mut model, 11, sends);
		node.retain(11, Some(&marks), keep, EMPTY_RING)?;
		peer.retain(2, Some(&marks), peer_keep, EMPTY_RING)?;

		let node = RwLock::new(node);
		let transport = rotating(vec![honest(&Arc::new(peer))]);
		futures::executor::block_on(backfill(&node, &11, 2000.into(), &transport));
		let mut node = node.into_inner();
		// Only the finalized watermark prunes channel history.
		assert_eq!(
			served(&node, &messages(lane, 2, new, u32::MAX)),
			Ok(model.0[&lane][2..].to_vec())
		);
		assert_eq!(served(&node, &head(register, new)), Ok(payloads(8, 1)));

		let previous = head(register, old);
		let proof = messages(register, 2, new, 0);
		let outside = Err(FetchError::OutsideHorizon { lowest: MessagePosition(3) });
		if keep == 0 {
			// Widening the window cannot bring an expired root or its proof back.
			node.retain(11, Some(&marks), 1, EMPTY_RING)?;
			assert_eq!(served(&node, &previous), Err(FetchError::UnknownRoot));
			assert_eq!(served(&node, &proof), outside);
		} else if peer_keep == 0 {
			assert_eq!(served(&node, &previous), outside);
			assert_eq!(served(&node, &proof), outside);
			assert_eq!(node.backfill_range(&register), 2..3);
		} else {
			assert_eq!(served(&node, &previous), Ok(vec![model.0[&register][2].clone()]));
			assert_eq!(served(&node, &proof), Ok(vec![]));
			assert!(node.backfill_range(&register).is_empty());
		}
	}
	Ok(())
}

#[test]
fn a_register_expiring_during_backfill_cannot_be_restored() -> Result<(), ArchiveError> {
	let (mut node, full, mut model, old) = seeded_and_full();
	let stream = ack(2);
	let reply = expect_range(
		full.serve_messages(&messages(stream, 2, old, u32::MAX), u32::MAX)
			.expect("the peer has the checkpoint head; qed"),
	);
	let new = import(&mut node, &mut model, 11, vec![(stream, payloads(8, 1))]);
	node.retain(11, None, 0, EMPTY_RING)?;
	assert_eq!(
		node.backfill(stream, &reply.frontier, &reply.payloads),
		Err(ArchiveError::Diverged)
	);
	assert!(node.backfill_range(&stream).is_empty());
	assert_eq!(served(&node, &head(stream, old)), Err(FetchError::UnknownRoot));
	assert_eq!(served(&node, &head(stream, new)), Ok(payloads(8, 1)));
	assert_eq!(served(&node, &messages(stream, 3, new, 0)), Ok(vec![]));
	Ok(())
}

#[test]
fn a_retired_channel_at_seed_keeps_its_root_without_fetching_its_history() {
	let (_, full, mut model, root) = seeded_and_full();
	let (retired, live, register) = (channel(1), channel(3), ack(2));
	let frontiers = model.0.iter().map(|(s, sent)| (*s, frontier_at(sent, sent.len()))).collect();
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	archive.seed(10, 9, 10, frontiers, Some(root)).unwrap();
	archive.retain(10, Some(&[(live, 0)].into()), u64::MAX, EMPTY_RING).unwrap();
	assert!(archive.backfill_range(&retired).is_empty());

	let archive = RwLock::new(archive);
	let peers = Arc::new(ArchivePeers::new(full, &[u32::MAX]));
	futures::executor::block_on(backfill(
		&archive,
		&10,
		2000.into(),
		&Rotating::new(peers.clone()),
	));
	assert!(peers.requests.lock().iter().all(|(_, req)| req.stream() != retired));
	assert_eq!(served(&archive.read(), &messages(live, 0, root, u32::MAX)), Ok(payloads(3, 2)));
	assert_eq!(served(&archive.read(), &head(register, root)), Ok(vec![payloads(2, 3)[2].clone()]));

	let next = import(&mut archive.write(), &mut model, 11, vec![(live, payloads(4, 1))]);
	assert_eq!(served(&archive.read(), &messages(live, 2, next, u32::MAX)), Ok(payloads(4, 1)));
}

#[test]
fn backfill_resumes_from_the_last_verified_batch_after_restart() -> Result<(), ArchiveError> {
	let stream = channel(1);
	let leaves = payloads(1, MAX_MESSAGES_PER_RESPONSE as usize + 2);
	let frontier = frontier_at(&leaves, leaves.len());
	let mut peer = TestArchive::open(Arc::new(MemoryStore::default()));
	let root = import(&mut peer, &mut Model::default(), 1, vec![(stream, leaves.clone())]);
	let transport = rotating(vec![honest(&Arc::new(peer))]);
	let store = Arc::new(MemoryStore::default());
	let mut archive = TestArchive::open(store.clone());
	archive.seed(10, 9, 10, vec![(stream, frontier)], Some(root))?;
	archive.retain(10, Some(&[(stream, 1)].into()), u64::MAX, EMPTY_RING)?;
	let archive = RwLock::new(archive);
	futures::executor::block_on(backfill(&archive, &10, 2000.into(), &transport));
	drop(archive);

	let archive = RwLock::new(TestArchive::open(store));
	assert_eq!(archive.read().backfill_range(&stream), 1..2);
	assert_eq!(
		served(&archive.read(), &messages(stream, 2, root, u32::MAX)),
		Ok(leaves[2..].to_vec())
	);
	futures::executor::block_on(backfill(&archive, &10, 2000.into(), &transport));
	assert_eq!(archive.read().backfill_range(&stream), 1..1);
	Ok(())
}

/// A peer that kept `channel(1)` of [`seeded_and_full`] only from `from`.
fn pruned(from: usize) -> (PeerId, TestPeer) {
	let (mut peer, _, model, _) = seeded_and_full();
	let sent = &model.0[&channel(1)];
	peer.backfill(channel(1), &frontier_at(sent, from), &sent[from..]).unwrap();
	honest(&Arc::new(peer))
}

#[test]
fn a_lying_peer_cannot_block_backfill_or_force_repeated_floor_retries() {
	/// Serves the first `pages` requests from `full`, then refuses with the floor `lie` returns.
	struct Liar {
		id: PeerId,
		full: TestArchive,
		pages: usize,
		lie: fn(u64) -> u64,
		asked: AtomicUsize,
		honest: ArchiveTransport,
	}

	#[async_trait::async_trait]
	impl Transport for Liar {
		fn peers(&self, source: ParaId) -> Vec<PeerId> {
			[vec![self.id], self.honest.peers(source)].concat()
		}
		async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
			if peer != self.id {
				return self.honest.request(peer, request).await;
			}
			if self.asked.fetch_add(1, Ordering::Relaxed) < self.pages {
				return protocol::answer(&self.full, &request).ok_or("refused".into());
			}
			let Ok(MessagesRequest::Range { start, .. }) = Decode::decode(&mut &request[..]) else {
				panic!("backfill requests ranges")
			};
			let lowest = MessagePosition((self.lie)(start.0));
			Ok(FetchResponse::Err(FetchError::OutsideHorizon { lowest }).encode())
		}
	}

	// A page holds ten of these, and the honest peer kept the last five.
	let stream = channel(1);
	let sent: Vec<_> = (0..30).map(|i| vec![i; 100_000]).collect();
	let seeded = |root| {
		let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
		archive
			.seed(10, 9, 10, vec![(stream, frontier_at(&sent, 30))], Some(root))
			.unwrap();
		archive
	};
	let lies: [(usize, fn(u64) -> u64); 3] = [(0, |_| 0), (0, |at| at + 1), (1, |at| at + 1)];
	for (pages, lie) in lies {
		let mut full = TestArchive::open(Arc::new(MemoryStore::default()));
		let root = import(&mut full, &mut Model::default(), 1, vec![(stream, sent.clone())]);
		let mut pruned = seeded(root);
		pruned.backfill(stream, &frontier_at(&sent, 25), &sent[25..]).unwrap();
		let archive = RwLock::new(seeded(root));
		let peers = Arc::new(Liar {
			id: PeerId::random(),
			full,
			pages,
			lie,
			asked: AtomicUsize::new(0),
			honest: ArchiveTransport(vec![honest(&Arc::new(pruned))]),
		});
		let transport = Rotating::new(peers.clone());
		futures::executor::block_on(backfill(&archive, &10, 2000.into(), &transport));
		assert_eq!(archive.read().backfill_range(&stream), 0..25);
		assert_eq!(
			served(&archive.read(), &messages(stream, 25, root, u32::MAX)),
			Ok(sent[25..].to_vec())
		);
		assert!(peers.asked.load(Ordering::Relaxed) <= 4);
	}
}

#[test]
fn a_round_backfills_from_the_lowest_leaf_its_peers_kept() {
	let (seeded, full, model, root) = seeded_and_full();
	let sent = &model.0[&channel(1)];
	// Two peers that kept `channel(1)` from 3 and from 4 only.
	let transport = rotating(vec![pruned(4), pruned(3)]);
	let seeded = RwLock::new(seeded);
	seeded
		.write()
		.retain(10, Some(&[(channel(1), 1)].into()), u64::MAX, EMPTY_RING)
		.unwrap();
	futures::executor::block_on(backfill(&seeded, &10, 2000.into(), &transport));

	assert!(!seeded.read().backfill_range(&channel(1)).is_empty());
	assert_eq!(
		served(&seeded.read(), &messages(channel(1), 3, root, u32::MAX)),
		Ok(sent[3..].to_vec())
	);
	assert_eq!(
		served(&seeded.read(), &messages(channel(1), 1, root, u32::MAX)),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(3) })
	);

	let transport = rotating(vec![honest(&full)]);
	futures::executor::block_on(backfill(&seeded, &10, 2000.into(), &transport));
	let seeded = seeded.read();
	assert!(seeded.backfill_range(&channel(1)).is_empty());
	assert_eq!(served(&seeded, &messages(channel(1), 1, root, u32::MAX)), Ok(sent[1..].to_vec()));
}

#[test]
fn a_seeded_archive_serves_each_stream_from_its_leaf_count() {
	// Before the seed block the chain sent 5 leaves on a channel and 3 on an ack stream.
	let mut model = Model::default();
	let before = model.send(&[(channel(1), payloads(1, 5)), (ack(2), payloads(2, 3))]);
	let frontiers: Vec<_> = model
		.0
		.iter()
		.map(|(stream, sent)| (*stream, frontier_at(sent, sent.len())))
		.collect();
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	// The seed block sent nothing, so its header has no digest.
	archive.seed(10, 9, 10, frontiers.clone(), None).unwrap();

	assert_eq!(served(&archive, &messages(channel(1), 5, before, u32::MAX)), Ok(vec![]));
	assert_eq!(
		served(&archive, &messages(channel(1), 4, before, u32::MAX)),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(5) })
	);
	assert_eq!(
		served(&archive, &head(ack(2), before)),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(3) })
	);

	// Later blocks build on the seeded peaks.
	let after = import(&mut archive, &mut model, 11, vec![(channel(1), payloads(3, 2))]);
	assert_eq!(served(&archive, &messages(channel(1), 5, after, u32::MAX)), Ok(payloads(3, 2)));
	assert_eq!(archive.seed(10, 9, 10, frontiers, None), Err(ArchiveError::NotChild));
}

#[test]
fn replacing_a_checkpoint_removes_unreachable_rows() -> Result<(), ArchiveError> {
	let stream = channel(1);
	// The sixth leaf replaces one peak and shares the other with the old checkpoint.
	let leaves = payloads(1, 7);
	let frontier = frontier_at(&leaves, 6);
	let root = Model::default().send(&[(stream, leaves[..6].to_vec())]);
	let seed = |archive: &mut TestArchive, up_to| {
		let marks = [(stream, up_to)].into();
		archive.seed(3, 2, 3, vec![(stream, frontier.clone())], Some(root))?;
		archive.retain(3, Some(&marks), u64::MAX, EMPTY_RING)
	};

	let fresh = Arc::new(MemoryStore::default());
	let mut reference = TestArchive::open(fresh.clone());
	seed(&mut reference, 6)?;
	for (up_to, pin) in [(0, false), (1, false), (1, true), (6, false)] {
		let store = Arc::new(MemoryStore::default());
		let mut archive = TestArchive::open(store.clone());
		let mut model = Model::default();
		let count = if pin { 4 } else { 5 };
		import(&mut archive, &mut model, 1, vec![(stream, leaves[..count].to_vec())]);
		archive.retain(1, Some(&[(stream, 0)].into()), u64::MAX, EMPTY_RING)?;
		if up_to == 0 {
			// Only the idle child still points to the first block's state at replacement.
			archive.import_block(2, 1, 2, vec![], None)?;
			archive.retain(2, None, 0, EMPTY_RING)?;
		}
		if pin {
			let old = model.root();
			import(&mut archive, &mut model, 2, vec![(stream, leaves[4..5].to_vec())]);
			let ring = crate::relay::FinalizedRing { covered: 2, roots: vec![old] };
			archive.retain(2, None, 0, Some(&ring))?;
			assert!(!archive.contains(&1));
			assert!(served(&archive, &head(stream, old)).is_ok());
		}
		seed(&mut archive, up_to)?;
		let mut archive = TestArchive::open(store.clone());
		if up_to == 0 {
			let held =
				|i: usize| store.keys().iter().any(|k| store.get(k).as_ref() == Some(&leaves[i]));
			archive.retain(3, Some(&[(stream, 1)].into()), u64::MAX, EMPTY_RING)?;
			assert!((0..5).all(|i| !held(i)));
			archive.backfill(stream, &frontier_at(&leaves, 1), &leaves[1..6])?;
			assert_eq!(
				served(&archive, &messages(stream, 1, root, u32::MAX)),
				Ok(leaves[1..6].to_vec())
			);
			archive.retain(3, Some(&[(stream, 6)].into()), u64::MAX, EMPTY_RING)?;
		} else if up_to == 1 {
			// The lane retires before backfill completes.
			archive.retain(3, Some(&BTreeMap::new()), u64::MAX, EMPTY_RING)?;
		}
		assert_eq!(store.keys(), fresh.keys(), "initial watermark {up_to}");
		assert_eq!(served(&archive, &messages(stream, 6, root, 0)), Ok(vec![]));
		if up_to == 1 {
			continue;
		}
		model.send(&[(stream, leaves[5..6].to_vec())]);
		let next = import(&mut archive, &mut model, 4, vec![(stream, leaves[6..].to_vec())]);
		assert_eq!(
			served(&archive, &messages(stream, 6, next, u32::MAX)),
			Ok(leaves[6..].to_vec())
		);
	}
	Ok(())
}

#[test]
fn a_new_checkpoint_replaces_forks_atomically_and_resumes_backfill() {
	let (_, full, mut model, root) = seeded_and_full();
	let store = Arc::new(ObservedStore::default());
	let mut archive = Archive::open(store.clone());
	let stream = channel(1);
	let unchanged = channel(3);
	let mut before = Model::default();
	let old_root = import(&mut archive, &mut before, 1, vec![(unchanged, payloads(3, 2))]);
	archive.retain(1, None, u64::MAX, EMPTY_RING).unwrap();
	let sends = vec![(stream, payloads(1, 5)), (ack(2), payloads(2, 3))];
	assert_eq!(import(&mut archive, &mut before.clone(), 2, sends), root);
	let sibling = vec![(stream, payloads(4, 1))];
	let fork_root = before.send(&sibling);
	archive.import_block(12, 1, 2, sibling, Some(fork_root)).unwrap();

	let frontiers = || {
		model
			.0
			.iter()
			.map(|(s, leaves)| (*s, frontier_at(leaves, leaves.len())))
			.collect()
	};
	assert_eq!(archive.seed(10, 9, 10, frontiers(), Some(fork_root)), Err(ArchiveError::Diverged));
	*store.writes_before_failure.lock() = Some(0);
	assert!(matches!(
		archive.seed(10, 9, 10, frontiers(), Some(root)),
		Err(ArchiveError::Store(_))
	));
	assert_eq!(served(&archive, &head(stream, fork_root)), Ok(payloads(4, 1)));
	archive.seed(10, 9, 10, frontiers(), Some(root)).unwrap();

	let archive = RwLock::new(Archive::open(store));
	for hash in [1, 2, 12] {
		assert!(!archive.read().contains(&hash));
	}
	for stale in [old_root, fork_root] {
		assert_eq!(served(&archive.read(), &head(stream, stale)), Err(FetchError::UnknownRoot));
	}
	assert_eq!(
		served(&archive.read(), &messages(unchanged, 0, root, u32::MAX)),
		Ok(payloads(3, 2))
	);
	futures::executor::block_on(backfill(&archive, &10, 2000.into(), &rotating(vec![])));
	assert!(!archive.read().backfill_range(&stream).is_empty());
	futures::executor::block_on(backfill(
		&archive,
		&10,
		2000.into(),
		&rotating(vec![honest(&full)]),
	));
	assert!(model.0.keys().all(|stream| archive.read().backfill_range(stream).is_empty()));
	assert_eq!(served(&archive.read(), &head(ack(2), root)), Ok(vec![payloads(2, 3)[2].clone()]));
	let next = import(&mut archive.write(), &mut model, 11, vec![(stream, payloads(5, 1))]);
	assert_eq!(
		served(&archive.read(), &messages(stream, 0, next, u32::MAX)),
		Ok(model.0[&stream].clone())
	);
}

#[test]
fn messages_verify_under_every_served_root() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let (a, b) = (channel(2000), channel(3000));
	let (pa, pb) = (payloads(1, 7), payloads(2, 2));
	let root1 = import(&mut archive, &mut model, 1, vec![(a, pa[..3].to_vec()), (b, pb.clone())]);
	// A block without sends: no root.
	archive.import_block(2, 1, 2, vec![], None).unwrap();
	let root3 = import(&mut archive, &mut model, 3, vec![(a, pa[3..].to_vec())]);

	// Everything from the start, under the newest root.
	assert_eq!(served(&archive, &messages(a, 0, root3, u32::MAX)), Ok(pa.clone()));
	// Mid-stream, under a budget of two payloads: the extension covers the rest.
	assert_eq!(served(&archive, &messages(a, 2, root3, 6)), Ok(pa[2..4].to_vec()));
	// Payload-free lift material, behind and caught up.
	assert_eq!(served(&archive, &messages(a, 3, root3, 0)), Ok(vec![]));
	assert_eq!(served(&archive, &messages(a, 7, root3, 0)), Ok(vec![]));
	assert_eq!(served(&archive, &messages(a, 0, root3, 0)), Ok(vec![]));
	// An older root fixes the older leaf count.
	assert_eq!(served(&archive, &messages(a, 0, root1, u32::MAX)), Ok(pa[..3].to_vec()));
	// An untouched stream is still proven under the newer root.
	assert_eq!(served(&archive, &messages(b, 0, root3, u32::MAX)), Ok(pb));
}

#[test]
fn every_refusal_is_typed() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let root1 = import(&mut archive, &mut model, 1, vec![(a, payloads(1, 3))]);
	let root2 = import(&mut archive, &mut model, 2, vec![(a, payloads(2, 4))]);

	assert_eq!(
		archive.serve_messages(&messages(a, 4, root1, 0), u32::MAX),
		Err(FetchError::BeyondHead)
	);
	assert_eq!(
		archive.serve_messages(&messages(channel(9), 0, root2, 0), u32::MAX),
		Err(FetchError::UnknownStream)
	);
	assert_eq!(
		archive.serve_messages(&head(channel(9), root2), u32::MAX),
		Err(FetchError::UnknownStream)
	);
	assert_eq!(
		archive.serve_messages(&messages(a, 0, StreamsRoot(Default::default()), 0), u32::MAX),
		Err(FetchError::UnknownRoot)
	);

	// Finalize block 2 with the receiver confirmed up to 5: the floor is 5.
	archive
		.retain(2, Some(&BTreeMap::from([(a, 5)])), u64::MAX, EMPTY_RING)
		.unwrap();
	let lowest = MessagePosition(5);
	assert_eq!(
		archive.serve_messages(&messages(a, 3, root2, u32::MAX), u32::MAX),
		Err(FetchError::OutsideHorizon { lowest })
	);
	// Proof-only requests share the same serving boundary.
	assert_eq!(
		archive.serve_messages(&messages(a, 3, root2, 0), u32::MAX),
		Err(FetchError::OutsideHorizon { lowest })
	);
	assert_eq!(served(&archive, &messages(a, 5, root2, 0)), Ok(vec![]));
}

#[test]
fn a_missing_payload_above_the_floor_is_an_archive_fault() {
	let store = Arc::new(MemoryStore::default());
	let mut archive = TestArchive::open(store.clone());
	let mut model = Model::default();
	let a = channel(2000);
	let root = import(&mut archive, &mut model, 1, vec![(a, payloads(1, 3))]);
	let payload_key = {
		let mut key = b"spec-msg/archive/v1/w".to_vec();
		key.extend(1u64.encode());
		key.push(b'p');
		key.extend(a.encode());
		key.extend(1u64.to_be_bytes());
		key
	};
	store
		.commit(crate::Batch { insert: vec![], delete: vec![payload_key] })
		.unwrap();
	assert_eq!(
		archive.serve_messages(&messages(a, 0, root, u32::MAX), u32::MAX),
		Err(FetchError::UnknownRoot)
	);
}

#[test]
fn nothing_new_is_empty_with_the_identity_extension() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let pa = payloads(1, 3);
	let root = import(&mut archive, &mut model, 1, vec![(a, pa.clone())]);
	let req = messages(a, 3, root, 1024);
	let resp = archive.serve_messages(&req, u32::MAX).unwrap();
	verify_messages(&req, &resp).unwrap();
	let resp = expect_range(resp);
	assert_eq!(resp.frontier, frontier_at(&pa, 3));
	assert!(resp.payloads.is_empty());
	assert_eq!(
		resp.lift.extension,
		cumulus_primitives_spec_messaging::MmrExtensionProof::identity(&resp.frontier)
	);
}

#[test]
fn the_server_cap_bounds_payloads() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let root = import(&mut archive, &mut model, 1, vec![(a, payloads(1, 5))]);
	let req = messages(a, 0, root, u32::MAX);
	let resp = archive.serve_messages(&req, 7).unwrap();
	verify_messages(&req, &resp).unwrap();
	assert_eq!(expect_range(resp).payloads.len(), 2);
}

#[test]
fn the_count_cap_bounds_payloads() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let cap = MAX_MESSAGES_PER_RESPONSE as usize;
	let root = import(&mut archive, &mut model, 1, vec![(a, payloads(1, cap + 1))]);
	let req = messages(a, 0, root, u32::MAX);
	let resp = archive.serve_messages(&req, u32::MAX).unwrap();
	verify_messages(&req, &resp).unwrap();
	assert_eq!(expect_range(resp).payloads.len(), cap);

	// The full response survives the wire.
	let transport = ArchiveTransport(vec![honest(&Arc::new(archive))]);
	let first = run_fetch(&transport, &req, None).unwrap();
	assert_eq!(expect_range(first).payloads.len(), cap);
}

#[test]
fn a_channel_fetch_binds_the_stored_frontier() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let pa = payloads(1, 6);
	let root = import(&mut archive, &mut model, 1, vec![(a, pa.clone())]);
	let transport = ArchiveTransport(vec![honest(&Arc::new(archive))]);

	// The stored frontier matches the start.
	let stored = frontier_at(&pa, 2);
	let resp = run_fetch(&transport, &messages(a, 2, root, u32::MAX), Some(&stored)).unwrap();
	assert_eq!(expect_range(resp).payloads.into_inner(), pa[2..].to_vec());

	let unserved = Err(RequestError::Unserved { refusals: vec![] });
	// A replay from 0 against a receiver that already consumed 2.
	assert_eq!(run_fetch(&transport, &messages(a, 0, root, u32::MAX), Some(&stored)), unserved);
	// A gap: the start is past the stored frontier.
	assert_eq!(run_fetch(&transport, &messages(a, 4, root, u32::MAX), Some(&stored)), unserved);
	// The same count with other contents: a response that verifies proves the stream under the
	// root does not run through it.
	let forged = frontier_at(&payloads(5, 6), 2);
	let request = messages(a, 2, root, u32::MAX);
	assert_eq!(run_fetch(&transport, &request, Some(&forged)), Err(RequestError::Diverged));
	// A response that does not verify proves nothing.
	let archive = transport.0[0].1.archive.clone();
	let liar = ArchiveTransport(vec![(PeerId::random(), TestPeer { archive, tamper: true })]);
	assert_eq!(run_fetch(&liar, &request, Some(&forged)), unserved);
	// Without a stored frontier any start verifies.
	assert!(run_fetch(&transport, &messages(a, 4, root, u32::MAX), None).is_ok());
}

#[test]
fn a_lying_peer_is_skipped_for_an_honest_one() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let pa = payloads(1, 3);
	let root = import(&mut archive, &mut model, 1, vec![(a, pa.clone())]);
	let archive = Arc::new(archive);
	let req = messages(a, 0, root, u32::MAX);
	let liar = (PeerId::random(), TestPeer { archive: archive.clone(), tamper: true });

	let transport = ArchiveTransport(vec![liar, honest(&archive)]);
	assert_eq!(expect_range(run_fetch(&transport, &req, None).unwrap()).payloads.into_inner(), pa);

	let liar = (PeerId::random(), TestPeer { archive: archive.clone(), tamper: true });
	assert_eq!(
		run_fetch(&ArchiveTransport(vec![liar]), &req, None),
		Err(RequestError::Unserved { refusals: vec![] })
	);
	assert_eq!(run_fetch(&ArchiveTransport(vec![]), &req, None), Err(RequestError::NoPeers));
}

/// [`ArchiveTransport`] with an unreachable first peer, recording what `fetch` reports.
struct Reporting {
	unreachable: PeerId,
	inner: ArchiveTransport,
	reports: parking_lot::Mutex<Vec<(ParaId, PeerId, crate::Outcome)>>,
}

#[async_trait::async_trait]
impl Transport for Reporting {
	fn peers(&self, source: ParaId) -> Vec<PeerId> {
		std::iter::once(self.unreachable).chain(self.inner.peers(source)).collect()
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		if peer == self.unreachable {
			return Err("unreachable".into());
		}
		self.inner.request(peer, request).await
	}

	fn report(&self, source: ParaId, peer: PeerId, outcome: crate::Outcome) {
		self.reports.lock().push((source, peer, outcome));
	}
}

#[test]
fn each_peer_tried_is_reported_and_a_refusal_as_such_only_once_another_peer_served() {
	use crate::Outcome::{Bad, Declined, Failed, Refused, Served};
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let root = import(&mut archive, &mut model, 1, vec![(a, payloads(1, 3))]);
	let archive = Arc::new(archive);
	let (liar, honest) =
		((PeerId::random(), TestPeer { archive: archive.clone(), tamper: true }), honest(&archive));
	let (liar_id, honest_id) = (liar.0, honest.0);
	let transport = Reporting {
		unreachable: PeerId::random(),
		inner: ArchiveTransport(vec![liar, honest]),
		reports: Default::default(),
	};

	assert!(run_fetch_with(&transport, &messages(a, 0, root, u32::MAX), None).is_ok());
	let source = ParaId::from(1000);
	assert_eq!(
		*transport.reports.lock(),
		vec![
			(source, transport.unreachable, Failed),
			(source, liar_id, Bad),
			(source, honest_id, Served)
		]
	);

	// A root nobody holds: every peer that answers refuses, and is reported as declining.
	transport.reports.lock().clear();
	let mut elsewhere = TestArchive::open(Arc::new(MemoryStore::default()));
	let other_root = import(&mut elsewhere, &mut Model::default(), 1, vec![(a, payloads(9, 1))]);
	let unknown = messages(a, 0, other_root, u32::MAX);
	assert!(run_fetch_with(&transport, &unknown, None).is_err());
	assert_eq!(
		*transport.reports.lock(),
		vec![
			(source, transport.unreachable, Failed),
			(source, liar_id, Declined),
			(source, honest_id, Declined)
		]
	);

	// A peer that refuses a request another peer then serves is reported.
	let refuser = (PeerId::random(), TestPeer { archive: Arc::new(elsewhere), tamper: false });
	let refuser_id = refuser.0;
	let transport = Reporting {
		unreachable: transport.unreachable,
		inner: ArchiveTransport(vec![refuser, self::honest(&archive)]),
		reports: Default::default(),
	};
	let honest_id = transport.inner.0[1].0;
	assert!(run_fetch_with(&transport, &messages(a, 0, root, u32::MAX), None).is_ok());
	assert_eq!(
		*transport.reports.lock(),
		vec![
			(source, transport.unreachable, Failed),
			(source, honest_id, Served),
			(source, refuser_id, Refused)
		]
	);
}

fn run_fetch_with(
	transport: &impl Transport,
	req: &MessagesRequest,
	stored: Option<&MmrFrontier>,
) -> Result<MessagesResponse, RequestError> {
	futures::executor::block_on(fetch(transport, 1000.into(), req, stored))
}

#[test]
fn a_page_cut_short_of_its_budget_goes_to_the_next_peer() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let pa = payloads(1, 3);
	let root = import(&mut archive, &mut model, 1, vec![(a, pa.clone())]);
	let req = messages(a, 0, root, u32::MAX);
	let archive = Arc::new(archive);
	let peers = ArchivePeers::new(archive.clone(), &[3, protocol::MAX_PAYLOAD_BYTES]);
	let resp = futures::executor::block_on(fetch(&peers, 1000.into(), &req, None)).unwrap();
	assert_eq!(expect_range(resp).payloads.into_inner(), pa);
	assert_eq!(
		*peers.requests.lock(),
		[(peers.peers[0].0, req.clone()), (peers.peers[1].0, req.clone())]
	);
	assert_eq!(
		*peers.reports.lock(),
		[(peers.peers[0].0, crate::Outcome::Failed), (peers.peers[1].0, crate::Outcome::Served)]
	);

	let alone = ArchivePeers::new(archive, &[3]);
	assert_eq!(
		futures::executor::block_on(fetch(&alone, 1000.into(), &req, None)),
		Err(RequestError::Unserved { refusals: vec![] })
	);
	assert_eq!(*alone.requests.lock(), [(alone.peers[0].0, req)]);
	assert_eq!(*alone.reports.lock(), [(alone.peers[0].0, crate::Outcome::Failed)]);
}

#[test]
fn typed_refusals_reach_the_caller() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let root = import(&mut archive, &mut model, 1, vec![(a, payloads(1, 3))]);
	let peer = honest(&Arc::new(archive));
	let id = peer.0;
	let transport = ArchiveTransport(vec![peer]);
	assert_eq!(
		run_fetch(&transport, &messages(a, 9, root, 0), None),
		Err(RequestError::Unserved { refusals: vec![(id, FetchError::BeyondHead)] })
	);
}

#[test]
fn a_root_that_differs_from_the_header_is_not_served() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let root = model.send(&[(a, payloads(1, 2))]);
	let wrong = StreamsRoot(sp_core::H256::repeat_byte(7));
	archive.import_block(1, 0, 1, vec![(a, payloads(1, 2))], Some(wrong)).unwrap();
	for under in [root, wrong] {
		assert_eq!(
			archive.serve_messages(&messages(a, 0, under, 0), u32::MAX),
			Err(FetchError::UnknownRoot)
		);
	}

	// The leaves are archived regardless; the next block is served.
	let root2 = import(&mut archive, &mut model, 2, vec![(a, payloads(2, 1))]);
	assert_eq!(served(&archive, &messages(a, 0, root2, u32::MAX)).unwrap().len(), 3);
}

#[test]
fn sibling_roots_remain_servable_until_sender_finality() {
	let stream = channel(2000);
	let store = Arc::new(MemoryStore::default());
	let mut archive = TestArchive::open(store.clone());
	let mut parent = Model::default();
	import(&mut archive, &mut parent, 1, vec![(stream, payloads(1, 1))]);

	let red = payloads(2, 1);
	let blue = payloads(3, 2);
	let root_a = import(&mut archive, &mut parent.clone(), 2, vec![(stream, red.clone())]);
	let req_a = messages(stream, 1, root_a, u32::MAX);
	assert_eq!(served(&archive, &req_a), Ok(red.clone()));

	let mut archive = TestArchive::open(store);
	let sends_b = vec![(stream, blue.clone())];
	let root_b = parent.send(&sends_b);
	archive.import_block(12, 1, 2, sends_b, Some(root_b)).unwrap();
	let req_b = messages(stream, 1, root_b, u32::MAX);
	assert_eq!(served(&archive, &req_b), Ok(blue.clone()));
	assert_eq!(served(&archive, &req_a), Ok(red.clone()), "A is still live with B as best");

	assert_eq!(served(&archive, &messages(stream, 3, root_a, 0)), Err(FetchError::BeyondHead));
	let watermarks = BTreeMap::new();
	archive.retain(1, Some(&watermarks), u64::MAX, EMPTY_RING).unwrap();
	assert_eq!(served(&archive, &req_a), Ok(red));
	assert_eq!(served(&archive, &req_b), Ok(blue.clone()));

	archive.retain(12, Some(&watermarks), u64::MAX, EMPTY_RING).unwrap();
	assert_eq!(served(&archive, &req_a), Err(FetchError::UnknownRoot));
	assert_eq!(served(&archive, &req_b), Ok(blue));
}

#[test]
fn finality_preserves_a_root_with_a_surviving_writer_after_restart() {
	let store = Arc::new(MemoryStore::default());
	let mut archive = TestArchive::open(store.clone());
	let mut model = Model::default();
	let stream = channel(2000);
	import(&mut archive, &mut model, 1, vec![(stream, payloads(1, 3))]);
	let sends = vec![(stream, payloads(2, 4))];
	let root = model.send(&sends);
	for hash in [2, 12] {
		archive.import_block(hash, 1, 2, sends.clone(), Some(root)).unwrap();
	}
	let req = messages(stream, 3, root, u32::MAX);
	let keys = store.len();
	archive.import_block(12, 1, 2, sends.clone(), Some(root)).unwrap();
	assert_eq!(store.len(), keys);
	let mut archive = TestArchive::open(store.clone());
	assert_eq!(served(&archive, &req), Ok(payloads(2, 4)));
	archive.retain(12, Some(&BTreeMap::new()), u64::MAX, EMPTY_RING).unwrap();
	let archive = TestArchive::open(store);
	assert!(!archive.contains(&2));
	assert_eq!(served(&archive, &req), Ok(payloads(2, 4)));
}

#[derive(Default)]
struct ObservedStore {
	inner: MemoryStore,
	reads: std::sync::atomic::AtomicUsize,
	unreadable_key: Mutex<Option<Vec<u8>>>,
	writes_before_failure: Mutex<Option<usize>>,
}

impl ArchiveStore for ObservedStore {
	fn try_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
		self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		if self.unreadable_key.lock().as_deref() == Some(key) {
			return Err("injected read failure".into());
		}
		Ok(self.inner.get(key))
	}

	fn commit(&self, batch: crate::Batch) -> Result<(), String> {
		let mut counter = self.writes_before_failure.lock();
		if let Some(remaining) = counter.as_mut() {
			if *remaining == 0 {
				*counter = None;
				return Err("injected write failure".into());
			}
			*remaining -= 1;
		}
		let deleted: std::collections::BTreeSet<_> = batch.delete.iter().collect();
		assert!(batch.insert.iter().all(|(key, _)| !deleted.contains(key)));
		self.inner.commit(batch)
	}
}

#[test]
fn a_large_backlog_is_pruned_over_several_passes() -> Result<(), ArchiveError> {
	const LIMIT: u64 = crate::archive::MAX_PRUNED_PER_PASS;
	let mut archive = TestArchive::open(Default::default());
	let lanes = [channel(1), channel(2)];
	let sends = lanes.map(|lane| (lane, payloads(1, LIMIT as usize + 2))).to_vec();
	let root = import(&mut archive, &mut Model::default(), 1, sends);
	let tip = LIMIT + 4;
	for n in 2..=tip {
		archive.import_block(n, n - 1, n, vec![], None)?;
	}
	let marks = lanes.map(|lane| (lane, LIMIT + 1)).into();
	let first_served = |archive: &TestArchive, lane| {
		(LIMIT - 1..LIMIT + 2).find(|&at| served(archive, &messages(lane, at, root, 1024)).is_ok())
	};

	archive.retain(tip, Some(&marks), 1, EMPTY_RING)?;
	assert!(!archive.contains(&LIMIT) && archive.contains(&(LIMIT + 1)));
	assert_eq!(lanes.map(|lane| first_served(&archive, lane)), [Some(LIMIT); 2]);
	assert!(archive.needs_ring(1)?);

	archive.retain(tip, Some(&marks), 1, EMPTY_RING)?;
	assert!(!archive.contains(&(tip - 2)) && archive.contains(&(tip - 1)));
	assert_eq!(lanes.map(|lane| first_served(&archive, lane)), [Some(LIMIT + 1); 2]);
	assert!(!archive.needs_ring(1)?);
	Ok(())
}

#[test]
fn the_ring_keeps_ack_proofs_without_expired_boundaries() -> Result<(), ArchiveError> {
	use crate::relay::FinalizedRing;
	let store = Arc::new(ObservedStore::default());
	let mut archive = Archive::<u64, _>::open(store.clone());
	let mut model = Model::default();
	let stream = ack(2000);
	let first = import(&mut archive, &mut model, 1, vec![(stream, payloads(1, 1))]);
	archive.import_block(2, 1, 2, vec![], None)?;
	let second = import(&mut archive, &mut model, 3, vec![(stream, payloads(2, 1))]);
	for n in 4..=12 {
		archive.import_block(n, n - 1, n, vec![], None)?;
	}
	let ring = FinalizedRing { covered: 12, roots: vec![first, first, second] };
	archive.retain(12, None, 2, None)?;
	assert_eq!(archive.anchor()?.unwrap().number, 12);
	let request = head(stream, first);
	*store.writes_before_failure.lock() = Some(0);
	assert!(matches!(archive.retain(12, None, 2, Some(&ring)), Err(ArchiveError::Store(_))));
	let mut archive = Archive::<u64, _>::open(store.clone());
	assert!(archive.contains(&1));
	archive.retain(12, None, 2, Some(&ring))?;
	let mut archive = Archive::<u64, _>::open(store.clone());
	assert!((1..10).all(|n| !archive.contains(&n)));
	assert!((10..=12).all(|n| archive.contains(&n)));
	assert_eq!(served(&archive, &request), Ok(payloads(1, 1)));
	assert_eq!(served(&archive, &messages(stream, 1, second, 0)), Ok(vec![]));
	assert_eq!(served(&archive, &messages(stream, 0, second, 0)), Ok(vec![]));

	// The relay covered the old boundary, but the reply arrived a block later.
	archive.import_block(13, 12, 13, vec![], None)?;
	let stale = FinalizedRing { covered: 10, roots: vec![] };
	archive.retain(13, None, 2, Some(&stale))?;
	assert!(archive.contains(&10));
	assert_eq!(served(&archive, &request), Ok(payloads(1, 1)));
	*store.unreadable_key.lock() = Some(b"spec-msg/archive/v1/P".to_vec());
	assert!(matches!(archive.retain(13, None, 2, EMPTY_RING), Err(ArchiveError::Store(_))));
	*store.unreadable_key.lock() = None;
	*store.writes_before_failure.lock() = Some(0);
	assert!(matches!(archive.retain(13, None, 2, EMPTY_RING), Err(ArchiveError::Store(_))));
	let mut archive = Archive::<u64, _>::open(store);
	assert_eq!(served(&archive, &request), Ok(payloads(1, 1)));
	// Even a widened window must release evicted snapshots it no longer indexes.
	assert!(archive.needs_ring(100)?);
	archive.retain(13, None, 100, EMPTY_RING)?;
	assert!(!archive.needs_ring(100)?);
	assert_eq!(served(&archive, &request), Err(FetchError::UnknownRoot));
	assert_eq!(
		served(&archive, &messages(stream, 0, second, 0)),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(1) })
	);
	assert_eq!(served(&archive, &head(stream, second)), Ok(payloads(2, 1)));
	Ok(())
}

#[test]
fn a_sibling_import_retries_without_losing_the_first_child() {
	let stream = channel(2000);
	let store = Arc::new(ObservedStore::default());
	let mut archive = Archive::open(store.clone());
	let mut parent = Model::default();
	import(&mut archive, &mut parent, 1, vec![(stream, payloads(1, 1))]);
	let first = import(&mut archive, &mut parent.clone(), 2, vec![(stream, payloads(2, 1))]);
	let sends = vec![(stream, payloads(3, 1))];
	let sibling = parent.send(&sends);

	let mut children = b"spec-msg/archive/v1/d".to_vec();
	children.extend(1u64.encode());
	*store.unreadable_key.lock() = Some(children);
	assert!(matches!(
		archive.import_block(12, 1, 2, sends.clone(), Some(sibling)),
		Err(ArchiveError::Store(_))
	));
	assert!(!archive.contains(&12));
	assert_eq!(served(&archive, &head(stream, first)), Ok(payloads(2, 1)));

	*store.unreadable_key.lock() = None;
	archive.import_block(12, 1, 2, sends, Some(sibling)).unwrap();
	archive.retain(12, Some(&BTreeMap::new()), u64::MAX, EMPTY_RING).unwrap();
	assert_eq!(served(&archive, &head(stream, first)), Err(FetchError::UnknownRoot));
	assert_eq!(served(&archive, &head(stream, sibling)), Ok(payloads(3, 1)));
}

#[test]
fn a_finality_jump_resumes_after_a_rejected_promotion() {
	let stream = channel(2000);
	let store = Arc::new(ObservedStore::default());
	let mut archive = Archive::open(store.clone());
	let mut main = Model::default();
	import(&mut archive, &mut main, 1, vec![(stream, payloads(1, 3))]);
	let mut side = main.clone();
	let losing = import(&mut archive, &mut side, 2, vec![(stream, payloads(2, 2))]);
	let losing_child = import(&mut archive, &mut side, 3, vec![(stream, payloads(3, 2))]);
	let mut other = main.clone();
	let sends = vec![(stream, payloads(4, 2))];
	let other_root = other.send(&sends);
	archive.import_block(22, 1, 2, sends, Some(other_root)).unwrap();
	let sends = vec![(stream, payloads(5, 2))];
	let winner = main.send(&sends);
	archive.import_block(12, 1, 2, sends, Some(winner)).unwrap();
	archive.import_block(13, 12, 3, vec![], None).unwrap();
	let sends = vec![(stream, payloads(6, 1))];
	let descendant = main.send(&sends);
	archive.import_block(14, 13, 4, sends, Some(descendant)).unwrap();
	*store.writes_before_failure.lock() = Some(1);
	assert!(matches!(
		archive.retain(13, Some(&BTreeMap::new()), u64::MAX, EMPTY_RING),
		Err(ArchiveError::Store(_))
	));
	let mut archive = Archive::open(store.clone());
	assert_eq!(archive.anchor().unwrap().unwrap().hash, 1);
	for (root, bytes) in
		[(losing, payloads(2, 2)), (other_root, payloads(4, 2)), (winner, payloads(5, 2))]
	{
		assert_eq!(served(&archive, &messages(stream, 3, root, u32::MAX)), Ok(bytes));
	}
	*store.writes_before_failure.lock() = Some(1);
	assert!(matches!(
		archive.retain(13, Some(&BTreeMap::new()), u64::MAX, EMPTY_RING),
		Err(ArchiveError::Store(_))
	));
	let mut archive = Archive::open(store);
	assert_eq!(archive.anchor().unwrap().unwrap().hash, 12);
	for root in [losing, losing_child, other_root] {
		assert_eq!(served(&archive, &head(stream, root)), Err(FetchError::UnknownRoot));
	}
	assert_eq!(
		served(&archive, &messages(stream, 0, descendant, u32::MAX)),
		Ok(main.0[&stream].clone())
	);
	archive.retain(13, Some(&BTreeMap::new()), u64::MAX, EMPTY_RING).unwrap();
	archive.retain(1, Some(&BTreeMap::new()), u64::MAX, EMPTY_RING).unwrap();
	assert_eq!(archive.anchor().unwrap().unwrap().hash, 13);
}

#[test]
fn doubling_writer_depth_keeps_metadata_growth_near_linear() {
	use std::sync::atomic::Ordering::Relaxed;
	let store = Arc::new(ObservedStore::default());
	let mut archive = Archive::open(store.clone());
	let mut frontiers = BTreeMap::<StreamId, MmrFrontier>::new();
	let mut previous_bytes = None;
	for number in 1u64..=2000 {
		let mut sends = Vec::new();
		for peer in 0..4 {
			let stream = channel(peer);
			let payload = number.encode();
			frontiers
				.entry(stream)
				.or_insert_with(MmrFrontier::new)
				.append(leaf_hash(&payload));
			sends.push((stream, vec![payload]));
		}
		let entries = frontiers.iter().map(|(s, f)| (*s, f.root().0)).collect();
		let root = streams_root(&entries).unwrap();
		archive.import_block(number, number - 1, number, sends, Some(root)).unwrap();
		if number == 1000 || number == 2000 {
			let bytes: usize = store
				.inner
				.keys()
				.iter()
				.filter(|k| {
					k.starts_with(b"spec-msg/archive/v1/s") ||
						k.starts_with(b"spec-msg/archive/v1/W")
				})
				.map(|k| store.inner.get(k).unwrap().len())
				.sum();
			let mut max_reads = 0;
			for sample in 0..32 {
				let start = (sample * 7919) % number;
				store.reads.store(0, Relaxed);
				assert_eq!(
					served(&archive, &messages(channel(0), start, root, 8)),
					Ok(vec![(start + 1).encode()])
				);
				max_reads = max_reads.max(store.reads.load(Relaxed));
			}
			let pages = number.div_ceil(crate::archive::WRITERS_PER_PAGE as u64) as usize;
			assert!(max_reads < pages, "a proof should skip intervening pages");
			if let Some(previous) = previous_bytes {
				assert!(
					bytes <= previous * 2 + previous / 10,
					"writer metadata grew from {previous} to {bytes}"
				);
			}
			previous_bytes = Some(bytes);
		}
	}
}

#[test]
fn older_writer_pages_serve_both_forks_until_finality() {
	let store = Arc::new(MemoryStore::default());
	let mut archive = TestArchive::open(store.clone());
	let (active, intermittent) = (channel(0), channel(1));
	let mut parent = Model::default();
	import(&mut archive, &mut parent, 1, vec![(active, payloads(1, 2))]);
	let mut forks = Vec::new();
	for (offset, tag) in [(0, 3), (100, 4)] {
		let mut model = parent.clone();
		let mut previous = 1;
		for n in 2..=67 {
			let mut sends = vec![(active, vec![vec![tag, n as u8, 0], vec![tag, n as u8, 1]])];
			if n % 2 == 0 {
				sends.push((intermittent, vec![vec![tag, n as u8, 2]]));
			}
			let root = model.send(&sends);
			archive.import_block(offset + n, previous, n, sends, Some(root)).unwrap();
			previous = offset + n;
		}
		forks.push(model);
	}
	let check = |archive: &TestArchive, model: &Model| {
		for s in [active, intermittent] {
			for start in [2, 15, 17, 28] {
				assert_eq!(
					served(archive, &messages(s, start, model.root(), 3)),
					Ok(vec![model.0[&s][start as usize].clone()])
				);
			}
		}
	};
	let mut archive = TestArchive::open(store.clone());
	for fork in &forks {
		check(&archive, fork);
	}
	let marks = BTreeMap::from([(active, 2)]);
	archive.retain(130, Some(&marks), 100, EMPTY_RING).unwrap();
	assert_eq!(served(&archive, &head(active, forks[0].root())), Err(FetchError::UnknownRoot));
	let mut archive = TestArchive::open(store.clone());
	check(&archive, &forks[1]);
	archive.retain(167, Some(&marks), 100, EMPTY_RING).unwrap();
	let archive = TestArchive::open(store.clone());
	check(&archive, &forks[1]);
	assert_eq!(
		served(&archive, &messages(active, 0, forks[1].root(), 3)),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(2) })
	);
	assert!(!store.keys().iter().any(|k| k.starts_with(b"spec-msg/archive/v1/W")));
}

#[test]
fn idle_ancestors_add_no_store_reads_to_a_fetch() {
	fn read_count(idle: u64) -> usize {
		let stream = channel(2000);
		let store = Arc::new(ObservedStore::default());
		let mut archive = Archive::open(store.clone());
		let mut model = Model::default();
		import(&mut archive, &mut model, 1, vec![(stream, payloads(1, 7))]);
		for n in 2..idle + 2 {
			archive.import_block(n, n - 1, n, vec![], None).unwrap();
		}
		let root = import(&mut archive, &mut model, idle + 2, vec![(stream, payloads(2, 3))]);
		let archive = Archive::open(store.clone());
		use std::sync::atomic::Ordering::Relaxed;
		store.reads.store(0, Relaxed);
		assert_eq!(
			served(&archive, &messages(stream, 6, root, 3)),
			Ok(vec![model.0[&stream][6].clone()])
		);
		store.reads.load(Relaxed)
	}
	let short = read_count(1);
	let long = read_count(256);
	println!("Fetch reads with 1 and 256 idle ancestors: {short} and {long}");
	assert_eq!(short, long);
}

#[test]
fn the_archive_resumes_after_a_restart() {
	let store = Arc::new(MemoryStore::default());
	let mut model = Model::default();
	let a = channel(2000);
	{
		let mut archive = TestArchive::open(store.clone());
		import(&mut archive, &mut model, 1, vec![(a, payloads(1, 3))]);
		archive.import_block(2, 1, 2, vec![], None).unwrap();
	}
	let mut archive = TestArchive::open(store);
	assert!(archive.contains(&2));
	let root = import(&mut archive, &mut model, 3, vec![(a, payloads(2, 2))]);
	assert_eq!(served(&archive, &messages(a, 0, root, u32::MAX)).unwrap().len(), 5);
}

#[test]
fn retention_drops_below_the_watermark_and_outside_the_window() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let (a, r) = (channel(2000), ack(2000));
	let (pa, pr) = (payloads(1, 6), payloads(9, 3));
	let root1 = model.send(&[(a, pa[..3].to_vec()), (r, pr[..1].to_vec())]);
	archive
		.import_block(1, 0, 1, vec![(a, pa[..3].to_vec()), (r, pr[..1].to_vec())], Some(root1))
		.unwrap();
	let root2 = model.send(&[(a, pa[3..].to_vec()), (r, pr[1..2].to_vec())]);
	archive
		.import_block(2, 1, 2, vec![(a, pa[3..].to_vec()), (r, pr[1..2].to_vec())], Some(root2))
		.unwrap();
	let root3 = model.send(&[(r, pr[2..].to_vec())]);
	archive.import_block(3, 2, 3, vec![(r, pr[2..].to_vec())], Some(root3)).unwrap();

	// Block 3 is finalized; the receiver confirmed the channel up to 4; one block behind is kept.
	let watermarks = BTreeMap::from([(a, 4)]);
	archive.retain(3, Some(&watermarks), 1, EMPTY_RING).unwrap();

	// The channel: nothing below the watermark, everything above it.
	assert_eq!(
		archive.serve_messages(&messages(a, 3, root3, u32::MAX), u32::MAX),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(4) })
	);
	assert_eq!(served(&archive, &messages(a, 4, root3, u32::MAX)), Ok(pa[4..].to_vec()));
	assert_eq!(served(&archive, &messages(a, 4, root2, 0)), Ok(vec![]));
	// Block 1 is outside the window: its root is no longer served.
	assert_eq!(
		archive.serve_messages(&messages(a, 0, root1, 0), u32::MAX),
		Err(FetchError::UnknownRoot)
	);
	// The register stream keeps what block 2's root needs, and serves its heads.
	for under in [root2, root3] {
		assert!(served(&archive, &head(r, under)).is_ok());
	}
	assert_eq!(
		archive.serve_messages(&messages(r, 0, root3, 1024), u32::MAX),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(1) })
	);

	// Retention is idempotent, and later blocks still archive and serve.
	archive.retain(3, Some(&watermarks), 1, EMPTY_RING).unwrap();
	let root4 = import(&mut archive, &mut model, 4, vec![(a, payloads(4, 1))]);
	assert_eq!(served(&archive, &messages(a, 4, root4, u32::MAX)).unwrap().len(), 3);
}

#[test]
fn the_handler_decodes_strictly() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let root = import(&mut archive, &mut model, 1, vec![(a, payloads(1, 2))]);
	let req = messages(a, 0, root, u32::MAX);
	let encoded = req.encode();

	let answer = protocol::answer(&archive, &encoded).unwrap();
	let resp = FetchResponse::decode(&mut &answer[..]).unwrap().unwrap();
	verify_messages(&req, &resp).unwrap();
	assert_eq!(expect_range(resp).payloads.len(), 2);

	// A refusal is an answer too.
	let unknown = messages(a, 0, StreamsRoot(Default::default()), 0).encode();
	let answer = protocol::answer(&archive, &unknown).unwrap();
	assert_eq!(FetchResponse::decode(&mut &answer[..]).unwrap(), Err(FetchError::UnknownRoot));

	for mut trailing in [encoded, head(a, root).encode()] {
		trailing.push(0);
		assert!(protocol::answer(&archive, &trailing).is_none());
	}
	assert!(protocol::answer(&archive, &[0xFF]).is_none());
}

#[test]
fn the_requester_rejects_trailing_bytes_and_mismatched_response_variants() {
	struct Reply(PeerId, Vec<u8>);

	#[async_trait::async_trait]
	impl Transport for Reply {
		fn peers(&self, _: ParaId) -> Vec<PeerId> {
			vec![self.0]
		}
		async fn request(&self, _: PeerId, _: Vec<u8>) -> Result<Vec<u8>, String> {
			Ok(self.1.clone())
		}
	}

	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let stream = channel(1000);
	let root = import(&mut archive, &mut Model::default(), 1, vec![(stream, payloads(1, 1))]);
	let range = messages(stream, 0, root, u32::MAX);
	let head = head(stream, root);
	for (request, other) in [(&range, &head), (&head, &range)] {
		let mut trailing = archive.serve_messages(request, u32::MAX).encode();
		trailing.push(0);
		let wrong_variant = archive.serve_messages(other, u32::MAX).encode();
		for bytes in [trailing, wrong_variant] {
			let peer = Reply(PeerId::random(), bytes);
			assert_eq!(
				futures::executor::block_on(fetch(&peer, 2000.into(), request, None)),
				Err(RequestError::Unserved { refusals: vec![] })
			);
		}
	}
}

#[test]
fn a_pruned_state_still_serves_later_blocks_without_sends() {
	let store = Arc::new(MemoryStore::default());
	let mut archive = TestArchive::open(store.clone());
	let mut model = Model::default();
	let (a, r) = (channel(2000), ack(2000));
	// Only block 4 is kept below. Block 2 supersedes block 1's root; blocks 3 and 4 send
	// nothing and point at block 2's state.
	let root1 = model.send(&[(a, payloads(1, 3)), (r, payloads(9, 1))]);
	archive
		.import_block(1, 0, 1, vec![(a, payloads(1, 3)), (r, payloads(9, 1))], Some(root1))
		.unwrap();
	let root2 = model.send(&[(a, payloads(2, 2)), (r, payloads(8, 1))]);
	archive
		.import_block(2, 1, 2, vec![(a, payloads(2, 2)), (r, payloads(8, 1))], Some(root2))
		.unwrap();
	archive.import_block(3, 2, 3, vec![], None).unwrap();
	archive.import_block(4, 3, 4, vec![], None).unwrap();
	archive.retain(4, Some(&BTreeMap::new()), 0, EMPTY_RING).unwrap();

	// The superseded root is gone; the current one, an idle sender's newest included, is served.
	assert_eq!(
		archive.serve_messages(&messages(a, 0, root1, 0), u32::MAX),
		Err(FetchError::UnknownRoot)
	);
	assert_eq!(served(&archive, &messages(a, 0, root2, u32::MAX)).unwrap().len(), 5);
	assert_eq!(served(&archive, &head(r, root2)), Ok(payloads(8, 1)));
	// Its `Ack` stream keeps the head only: the floor comes from the oldest kept state.
	assert_eq!(
		archive.serve_messages(&messages(r, 0, root2, 1024), u32::MAX),
		Err(FetchError::OutsideHorizon { lowest: MessagePosition(1) })
	);
	// Idempotent.
	archive.retain(4, Some(&BTreeMap::new()), 0, EMPTY_RING).unwrap();
	assert!(served(&archive, &head(r, root2)).is_ok());

	// After a restart the tip's state is still known, so the next root is right.
	let mut archive = TestArchive::open(store);
	assert!(served(&archive, &head(r, root2)).is_ok());
	let root5 = model.send(&[(a, payloads(5, 2))]);
	archive.import_block(5, 4, 5, vec![(a, payloads(5, 2))], Some(root5)).unwrap();
	assert_eq!(served(&archive, &messages(a, 5, root5, u32::MAX)), Ok(payloads(5, 2)));

	// Once a kept block sends again, the old state is superseded and goes with its root.
	archive.retain(5, Some(&BTreeMap::new()), 0, EMPTY_RING).unwrap();
	assert_eq!(archive.serve_messages(&head(r, root2), u32::MAX), Err(FetchError::UnknownRoot));
	assert_eq!(served(&archive, &messages(a, 5, root5, u32::MAX)), Ok(payloads(5, 2)));
	assert!(served(&archive, &head(r, root5)).is_ok());
}

#[test]
fn retention_keeps_registers_from_the_oldest_kept_head() -> Result<(), ArchiveError> {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let stream = ack(2000);
	// The runtime publishes once per lane, but the archive accepts batches.
	let first = import(&mut archive, &mut model, 1, vec![(stream, payloads(1, 2))]);
	let second = import(&mut archive, &mut model, 2, vec![(stream, payloads(2, 3))]);
	let third = import(&mut archive, &mut model, 3, vec![(ack(3000), payloads(9, 1))]);

	// Repeating retention and advancing past the last writer must both preserve its head.
	for (block, root, pos) in [(1, first, 1), (2, second, 4), (2, second, 4), (3, third, 4)] {
		archive.retain(block, None, 0, EMPTY_RING)?;
		let expected = vec![model.0[&stream][pos as usize].clone()];
		assert_eq!(served(&archive, &head(stream, root)), Ok(expected.clone()));
		assert_eq!(served(&archive, &messages(stream, pos, root, u32::MAX)), Ok(expected));
		assert_eq!(
			served(&archive, &messages(stream, pos - 1, root, u32::MAX)),
			Err(FetchError::OutsideHorizon { lowest: MessagePosition(pos) })
		);
	}
	Ok(())
}

#[test]
fn a_channel_without_a_watermark_keeps_everything() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let mut model = Model::default();
	let a = channel(2000);
	let root1 = model.send(&[(a, payloads(1, 3))]);
	archive.import_block(1, 0, 1, vec![(a, payloads(1, 3))], Some(root1)).unwrap();
	let root2 = model.send(&[(a, payloads(2, 1))]);
	archive.import_block(2, 1, 2, vec![(a, payloads(2, 1))], Some(root2)).unwrap();
	archive.retain(2, Some(&BTreeMap::new()), 0, EMPTY_RING).unwrap();
	assert_eq!(served(&archive, &messages(a, 0, root2, u32::MAX)).unwrap().len(), 4);
}

/// Peers serving the same archive with individual payload caps.
struct ArchivePeers {
	archive: Arc<TestArchive>,
	peers: Vec<(PeerId, u32)>,
	requests: Mutex<Vec<(PeerId, MessagesRequest)>>,
	reports: Mutex<Vec<(PeerId, crate::Outcome)>>,
}

impl ArchivePeers {
	fn new(archive: Arc<TestArchive>, caps: &[u32]) -> Self {
		let peers = caps.iter().map(|cap| (PeerId::random(), *cap)).collect();
		Self { archive, peers, requests: Mutex::default(), reports: Mutex::default() }
	}
}

#[async_trait::async_trait]
impl Transport for ArchivePeers {
	fn peers(&self, _: ParaId) -> Vec<PeerId> {
		self.peers.iter().map(|(peer, _)| *peer).collect()
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		let request = MessagesRequest::decode(&mut &request[..]).unwrap();
		let (_, cap) = self.peers.iter().find(|(id, _)| *id == peer).unwrap();
		let response = self.archive.serve_messages(&request, *cap);
		self.requests.lock().push((peer, request));
		Ok(response.encode())
	}

	fn report(&self, _: ParaId, peer: PeerId, outcome: crate::Outcome) {
		self.reports.lock().push((peer, outcome));
	}
}

#[test]
fn archive_backfill_tries_the_next_peer_in_the_same_round() {
	let (seeded, full, model, root) = seeded_and_full();
	let archive = RwLock::new(seeded);
	let transport = Rotating::new(Arc::new(ArchivePeers::new(full, &[0, u32::MAX])));
	let stream = channel(1);
	archive
		.write()
		.retain(10, Some(&[(stream, 2)].into()), u64::MAX, EMPTY_RING)
		.unwrap();
	futures::executor::block_on(backfill(&archive, &10, 2000.into(), &transport));
	assert!(archive.read().backfill_range(&stream).is_empty());
	assert_eq!(
		served(&archive.read(), &messages(stream, 2, root, u32::MAX)),
		Ok(model.0[&stream][2..].to_vec())
	);
}

#[test]
fn fetch_retries_an_empty_range_but_accepts_partial_progress() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let stream = channel(1000);
	let leaves = vec![vec![1, 2], vec![3, 4]];
	let root = import(&mut archive, &mut Model::default(), 1, vec![(stream, leaves.clone())]);
	let archive = Arc::new(archive);
	let request = messages(stream, 0, root, MAX_SPECULATIVE_MESSAGE_LEN);
	for (first_cap, expected_peers, expected_leaves) in [(0, 2, 2), (2, 1, 1)] {
		let peers = ArchivePeers::new(archive.clone(), &[first_cap, u32::MAX]);
		let response =
			futures::executor::block_on(fetch(&peers, 2000.into(), &request, None)).unwrap();
		assert_eq!(expect_range(response).payloads.as_slice(), &leaves[..expected_leaves]);
		let expected: Vec<_> = peers.peers[..expected_peers]
			.iter()
			.map(|(peer, _)| (*peer, request.clone()))
			.collect();
		assert_eq!(*peers.requests.lock(), expected);
	}
}

#[test]
fn a_register_head_fetches_one_full_size_leaf_in_one_request() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let stream = ack(1000);
	let leaf = vec![0xab; MAX_SPECULATIVE_MESSAGE_LEN as usize];
	let root = import(&mut archive, &mut Model::default(), 1, vec![(stream, vec![leaf.clone()])]);
	let peers = ArchivePeers::new(Arc::new(archive), &[u32::MAX, u32::MAX]);
	let read = futures::executor::block_on(crate::fetch::fetch_head(
		&peers,
		2000.into(),
		stream,
		root,
		&crate::Metrics::default(),
		crate::metrics::FetchKind::Proof,
	))
	.unwrap();
	assert_eq!(read.payload.as_slice(), leaf);
	assert_eq!(*peers.requests.lock(), [(peers.peers[0].0, head(stream, root))]);
}

#[test]
fn fetch_accepts_an_empty_reply_at_the_tip_or_with_a_small_budget() {
	let mut archive = TestArchive::open(Arc::new(MemoryStore::default()));
	let stream = channel(1000);
	let leaf = vec![0xab; MAX_SPECULATIVE_MESSAGE_LEN as usize];
	let root = import(&mut archive, &mut Model::default(), 1, vec![(stream, vec![leaf])]);
	let peers = ArchivePeers::new(Arc::new(archive), &[u32::MAX, u32::MAX]);
	for (start, budget) in
		[(1, MAX_SPECULATIVE_MESSAGE_LEN), (0, 0), (0, MAX_SPECULATIVE_MESSAGE_LEN - 1)]
	{
		let request = messages(stream, start, root, budget);
		let response =
			futures::executor::block_on(fetch(&peers, 2000.into(), &request, None)).unwrap();
		assert!(expect_range(response).payloads.is_empty());
		assert_eq!(std::mem::take(&mut *peers.requests.lock()), [(peers.peers[0].0, request)]);
	}
}
