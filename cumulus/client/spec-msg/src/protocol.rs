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

//! The spec-msg fetch request-response protocol. Nothing is trusted by connection: the requester
//! verifies each response under the `StreamsRoot` it named. A server that cannot serve answers with
//! a typed `FetchError`; a request that does not decode is refused without detail and costs the
//! peer reputation.

use crate::{archive::Archive, store::ArchiveStore, LOG_TARGET};
use codec::{Decode, DecodeLimit, Encode};
use cumulus_primitives_spec_messaging::StreamId;
use cumulus_primitives_spec_messaging_protocol::MessagesRequest;
use cumulus_relay_chain_interface::PHash;
use futures::{
	channel::oneshot,
	future::{self, Either, Fuse},
	select,
	stream::FuturesUnordered,
	FutureExt, StreamExt,
};
use futures_timer::Delay;
use parking_lot::RwLock;
use sc_network::{
	config::OutgoingResponse, request_responses::IncomingRequest, service::traits::NetworkBackend,
	PeerId, ProtocolName, ReputationChange,
};
use sp_runtime::traits::Block as BlockT;
use std::{
	collections::{HashMap, HashSet, VecDeque},
	fmt::Debug,
	sync::Arc,
	time::{Duration, Instant},
};

/// The protocol name, scoped by the genesis hash of the relay chain both ends share.
pub fn protocol_name(relay_genesis: PHash) -> ProtocolName {
	format!("/{relay_genesis:x}/spec-msg/fetch/1").into()
}

/// Maximum encoded request size. Both request variants fit this bound.
pub const MAX_REQUEST_SIZE: u64 = 1024;

/// The receiver and archive backfill use this payload limit for range requests.
/// It bounds how much of the in-flight byte budget one response can occupy.
pub const MAX_PAYLOAD_BYTES: u32 = 1024 * 1024;

/// Room in a response for everything but the payload bytes: the result envelope, the frontier,
/// the extension, the tree proof and up to `MAX_MESSAGES_PER_RESPONSE` payload length prefixes,
/// each at its largest. `a_full_response_fits_the_response_size` checks the worst case fits.
const MAX_FRAMING_BYTES: u64 = 16 * 1024;

/// Maximum encoded response size, enforced by the network before decode: the payload cap and the
/// worst-case framing around it.
pub const MAX_RESPONSE_SIZE: u64 = MAX_PAYLOAD_BYTES as u64 + MAX_FRAMING_BYTES;

/// The network's input channel and the handler's waiting queue each have this capacity.
const INBOUND_QUEUE_SIZE: usize = 1024;

/// Bound each peer's backlog so a single peer cannot fill the waiting queue.
const MAX_QUEUED_PER_PEER: usize = 32;

/// Request timeout.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

/// Response bytes handed to the network and not yet sent, across all peers. A response waits in
/// the network until the peer reads it or the request times out, so peers that do not read could
/// otherwise pin many full responses.
const MAX_IN_FLIGHT_BYTES: usize = 64 * 1024 * 1024;

/// How long a response counts as in flight when the network never reports it sent or dropped.
/// The network gives up on it after [`TIMEOUT`].
const IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(2 * TIMEOUT.as_secs());

/// Request and response decoding depth limit. Both are flat; this only blocks crafted nesting.
pub(crate) const MAX_DECODE_DEPTH: u32 = 16;

/// The protocol config to register with the network, and the receiver of inbound requests for
/// [`run_request_handler`].
pub fn fetch_protocol_config<B: BlockT, N: NetworkBackend<B, <B as BlockT>::Hash>>(
	name: ProtocolName,
) -> (N::RequestResponseProtocolConfig, async_channel::Receiver<IncomingRequest>) {
	let (inbound_tx, inbound_rx) = async_channel::bounded(INBOUND_QUEUE_SIZE);
	let config = N::request_response_config(
		name,
		Vec::new(),
		MAX_REQUEST_SIZE,
		MAX_RESPONSE_SIZE,
		TIMEOUT,
		Some(inbound_tx),
	);
	(config, inbound_rx)
}

/// Answer one encoded request from `archive` with an encoded `FetchResponse`. `None` refuses a
/// request that does not decode.
pub fn answer<H, S>(archive: &Archive<H, S>, request: &[u8]) -> Option<Vec<u8>>
where
	H: Encode + Decode + Copy + Eq + Debug,
	S: ArchiveStore,
{
	let request =
		MessagesRequest::decode_all_with_depth_limit(MAX_DECODE_DEPTH, &mut &request[..]).ok()?;
	Some(archive.serve_messages(&request, MAX_PAYLOAD_BYTES).encode())
}

/// Queued requests per peer, served round-robin across peers. A peer whose request is being
/// served, or whose response is in flight, is out of the rotation until [`Self::release`].
#[derive(Default)]
struct InboundQueue {
	per_peer: HashMap<PeerId, VecDeque<(Instant, IncomingRequest)>>,
	rotation: VecDeque<PeerId>,
	held: HashSet<PeerId>,
	queued: usize,
}

impl InboundQueue {
	/// Return the request to refuse: the newcomer, the tail of a longer peer queue, or a range that
	/// makes way for a small request.
	fn push(&mut self, request: IncomingRequest, now: Instant) -> Option<IncomingRequest> {
		let waiting = self.per_peer.get(&request.peer).map_or(0, VecDeque::len);
		if waiting >= MAX_QUEUED_PER_PEER {
			return Some(request);
		}
		let displaced = if self.queued == INBOUND_QUEUE_SIZE {
			// A difference of one would only swap the two queue lengths.
			let longest = self
				.per_peer
				.iter()
				.max_by_key(|(_, q)| q.len())
				.filter(|(_, q)| q.len() > waiting + 1)
				.map(|(peer, q)| (*peer, q.len() - 1));
			// Only for a peer with a short queue, else a few peers could push out all ranges.
			let range = || {
				(waiting <= 1 && is_small(&request)).then_some(())?;
				self.per_peer.iter().find_map(|(peer, q)| {
					Some((*peer, q.iter().rposition(|(_, waiting)| !is_small(waiting))?))
				})
			};
			let Some((peer, position)) = longest.or_else(range) else { return Some(request) };
			let displaced = self.remove(peer, position);
			if !self.per_peer.contains_key(&peer) {
				self.rotation.retain(|other| *other != peer);
			}
			displaced.map(|(_, request)| request)
		} else {
			None
		};
		let queue = self.per_peer.entry(request.peer).or_default();
		// A peer is in the rotation exactly while its queue is non-empty and it is not held.
		if queue.is_empty() && !self.held.contains(&request.peer) {
			self.rotation.push_back(request.peer);
		}
		queue.push_back((now, request));
		self.queued += 1;
		displaced
	}

	/// Take the oldest request of the next peer in the rotation, and hold that peer.
	fn pop(&mut self) -> Option<(Instant, IncomingRequest)> {
		self.pop_where(|_| true)
	}

	/// [`Self::pop`] among the requests that satisfy `wanted`; the others keep their turn.
	fn pop_where(
		&mut self,
		wanted: impl Fn(&IncomingRequest) -> bool,
	) -> Option<(Instant, IncomingRequest)> {
		let (turn, position) = self.rotation.iter().enumerate().find_map(|(turn, peer)| {
			let queue = self.per_peer.get(peer)?;
			Some((turn, queue.iter().position(|(_, request)| wanted(request))?))
		})?;
		let peer = self.rotation.remove(turn)?;
		self.held.insert(peer);
		self.remove(peer, position)
	}

	fn remove(&mut self, peer: PeerId, position: usize) -> Option<(Instant, IncomingRequest)> {
		let queue = self.per_peer.get_mut(&peer)?;
		let request = queue.remove(position)?;
		self.queued -= 1;
		if queue.is_empty() {
			self.per_peer.remove(&peer);
		}
		Some(request)
	}

	/// `peer` may be served again: back in the rotation if it has queued requests.
	fn release(&mut self, peer: PeerId) {
		if self.held.remove(&peer) && self.per_peer.contains_key(&peer) {
			self.rotation.push_back(peer);
		}
	}

	fn is_empty(&self) -> bool {
		self.queued == 0
	}
}

/// Bounds on the responses handed to the network and not yet sent.
#[derive(Clone, Copy, Debug)]
struct InFlightLimits {
	/// Total response bytes, across peers.
	max_bytes: usize,
	/// How long a response counts as in flight at most.
	timeout: Duration,
}

impl Default for InFlightLimits {
	fn default() -> Self {
		Self { max_bytes: MAX_IN_FLIGHT_BYTES, timeout: IN_FLIGHT_TIMEOUT }
	}
}

/// Whether the response to `request` carries no channel payloads, so it fits in
/// [`MAX_FRAMING_BYTES`].
fn is_small(request: &IncomingRequest) -> bool {
	matches!(
		MessagesRequest::decode_all_with_depth_limit(MAX_DECODE_DEPTH, &mut &request.payload[..]),
		Ok(MessagesRequest::Range { max_bytes: 0, .. }) |
			Ok(MessagesRequest::Head { stream: StreamId::Ack { .. }, .. })
	)
}

/// Hand `result` to the network; `false` if the request is gone.
fn respond(
	peer: PeerId,
	pending_response: oneshot::Sender<OutgoingResponse>,
	result: Result<Vec<u8>, ()>,
	sent_feedback: Option<oneshot::Sender<()>>,
) -> bool {
	let response = OutgoingResponse { result, reputation_changes: Vec::new(), sent_feedback };
	let handed = pending_response.send(response).is_ok();
	if !handed {
		log::debug!(target: LOG_TARGET, "Peer {peer} dropped its spec-msg fetch request");
	}
	handed
}

/// Serve inbound fetch requests from `archive` until the network closes the
/// channel and the queued requests are answered. Reads the archive store synchronously; spawn it
/// as a blocking task.
///
/// A peer has at most one response in flight (served, not yet sent); its other requests wait in
/// its queue. A request waits for room before reading the archive. Full responses leave room for
/// lift proofs and ACK heads.
pub async fn run_request_handler<H, S>(
	archive: Arc<RwLock<Archive<H, S>>>,
	requests: async_channel::Receiver<IncomingRequest>,
) where
	H: Encode + Decode + Copy + Eq + Debug,
	S: ArchiveStore,
{
	serve(archive, requests, InFlightLimits::default(), Instant::now).await
}

async fn serve<H, S>(
	archive: Arc<RwLock<Archive<H, S>>>,
	requests: async_channel::Receiver<IncomingRequest>,
	limits: InFlightLimits,
	now: impl Fn() -> Instant,
) where
	H: Encode + Decode + Copy + Eq + Debug,
	S: ArchiveStore,
{
	let mut queue = InboundQueue::default();
	// Each in-flight response: resolves with its peer and size once sent, dropped or timed out.
	let mut in_flight = FuturesUnordered::new();
	let mut in_flight_bytes = 0usize;
	let mut closed = false;
	loop {
		while let Some(Some((peer, bytes))) = in_flight.next().now_or_never() {
			in_flight_bytes -= bytes;
			queue.release(peer);
		}
		// New arrivals must not keep an already queued peer from getting its turn.
		for _ in 0..requests.len() {
			let Ok(request) = requests.try_recv() else { break };
			admit(&mut queue, request, now());
		}
		let remaining = limits.max_bytes - in_flight_bytes;
		let next_request = if remaining >= 2 * MAX_RESPONSE_SIZE as usize {
			queue.pop()
		} else if remaining >= MAX_FRAMING_BYTES as usize {
			queue.pop_where(is_small)
		} else {
			None
		};
		let Some((queued_at, IncomingRequest { peer, payload, pending_response })) = next_request
		else {
			if closed && queue.is_empty() {
				return;
			}
			let mut next = if closed { Fuse::terminated() } else { requests.recv().fuse() };
			select! {
				request = next => match request {
					Ok(request) => admit(&mut queue, request, now()),
					Err(_) => closed = true,
				},
				(peer, bytes) = in_flight.select_next_some() => {
					in_flight_bytes -= bytes;
					queue.release(peer);
				},
				complete => return,
			}
			continue;
		};
		// The litep2p backend keeps the response channel open after the requester times out.
		if pending_response.is_canceled() || now().duration_since(queued_at) >= TIMEOUT {
			queue.release(peer);
			continue;
		}
		let Some(response) = answer(&archive.read(), &payload) else {
			log::debug!(target: LOG_TARGET, "Undecodable spec-msg fetch request from {peer}");
			// An honest requester never sends one; repeated requests are normal polling.
			let bad_request = ReputationChange::new(-(1 << 12), "bad spec-msg fetch request");
			let _ = pending_response.send(OutgoingResponse {
				result: Err(()),
				reputation_changes: vec![bad_request],
				sent_feedback: None,
			});
			queue.release(peer);
			continue;
		};
		if response.len() > remaining {
			log::debug!(target: LOG_TARGET, "Refused a spec-msg fetch request from {peer}");
			respond(peer, pending_response, Err(()), None);
			queue.release(peer);
			continue;
		}
		let bytes = response.len();
		log::debug!(
			target: LOG_TARGET,
			"Served a spec-msg fetch request from {peer}: {bytes} bytes",
		);
		let (sent_tx, sent) = oneshot::channel();
		if !respond(peer, pending_response, Ok(response), Some(sent_tx)) {
			queue.release(peer);
			continue;
		}
		in_flight_bytes += bytes;
		let timeout = limits.timeout;
		in_flight.push(async move {
			// Sent, or dropped by the network: either way no longer held.
			if let Either::Right(_) = future::select(sent, Delay::new(timeout)).await {
				log::debug!(
					target: LOG_TARGET,
					"Response to {peer} not reported sent within {timeout:?}; no longer counted",
				);
			}
			(peer, bytes)
		});
	}
}

fn admit(queue: &mut InboundQueue, request: IncomingRequest, now: Instant) {
	if let Some(IncomingRequest { peer, pending_response, .. }) = queue.push(request, now) {
		log::debug!(target: LOG_TARGET, "Refused a spec-msg fetch request from {peer}: queue full");
		respond(peer, pending_response, Err(()), None);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		tests::{ack, channel, head, import, messages, Model},
		MemoryStore,
	};
	use cumulus_primitives_spec_messaging_protocol::{FetchResponse, MessagesResponse};
	use futures::{executor::LocalPool, task::LocalSpawnExt};
	use std::{
		cell::Cell,
		rc::Rc,
		sync::atomic::{AtomicUsize, Ordering},
	};

	struct Counting(MemoryStore, AtomicUsize);
	impl ArchiveStore for Counting {
		fn try_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
			self.1.fetch_add(1, Ordering::SeqCst);
			self.0.try_get(key)
		}
		fn commit(&self, batch: crate::store::Batch) -> Result<(), String> {
			self.0.commit(batch)
		}
	}

	type Response = oneshot::Receiver<OutgoingResponse>;

	fn request(peer: PeerId, payload: Vec<u8>) -> (IncomingRequest, Response) {
		let (pending_response, response) = oneshot::channel();
		(IncomingRequest { peer, payload, pending_response }, response)
	}

	const ACK_HEAD: [u8; 3] = [1, 2, 3];

	/// An archive with eight 1 KiB sends and an ACK head, and a request for the sends.
	fn archive_and_request<S: ArchiveStore>(store: S) -> (Arc<RwLock<Archive<u64, S>>>, Vec<u8>) {
		let mut archive = Archive::open(store);
		let stream = channel(2000);
		let sends = vec![(stream, vec![vec![7; 1024]; 8]), (ack(2000), vec![ACK_HEAD.to_vec()])];
		let root = import(&mut archive, &mut Model::default(), 1, sends);
		(Arc::new(RwLock::new(archive)), messages(stream, 0, root, u32::MAX).encode())
	}

	/// The handler's answer so far; `None` while the request waits.
	fn answered(response: &mut Response) -> Option<OutgoingResponse> {
		response.try_recv().expect("no request is dropped")
	}

	/// [`serve`] on a local pool.
	struct Handler {
		now: Rc<Cell<Instant>>,
		store: Arc<Counting>,
		pool: LocalPool,
		requests: async_channel::Sender<IncomingRequest>,
		payload: Vec<u8>,
	}

	impl Handler {
		fn new(limits: InFlightLimits) -> Self {
			let store = Arc::new(Counting(MemoryStore::default(), AtomicUsize::new(0)));
			let (archive, payload) = archive_and_request(store.clone());
			let (requests, inbound) = async_channel::bounded(16);
			let pool = LocalPool::new();
			let now = Rc::new(Cell::new(Instant::now()));
			let clock = now.clone();
			pool.spawner()
				.spawn_local(serve(archive, inbound, limits, move || clock.get()))
				.unwrap();
			Self { pool, requests, payload, store, now }
		}

		/// `peer` sends a request; run until nothing can progress.
		fn request(&mut self, peer: PeerId) -> Response {
			let (incoming, response) = request(peer, self.payload.clone());
			self.requests.try_send(incoming).unwrap();
			self.pool.run_until_stalled();
			response
		}
	}

	#[test]
	fn peers_are_served_in_turn() {
		let (a, b) = (PeerId::random(), PeerId::random());
		let mut queue = InboundQueue::default();
		let now = Instant::now();
		for _ in 0..4 {
			assert!(queue.push(request(a, vec![]).0, now).is_none());
		}
		assert!(queue.push(request(b, vec![]).0, now).is_none());

		let order: Vec<_> = std::iter::from_fn(|| {
			let (_, request) = queue.pop()?;
			queue.release(request.peer);
			Some(request.peer)
		})
		.collect();
		assert_eq!(order, vec![a, b, a, a, a]);
	}

	#[test]
	fn a_held_peer_is_out_of_the_rotation_until_released() {
		let (a, b) = (PeerId::random(), PeerId::random());
		let mut queue = InboundQueue::default();
		let now = Instant::now();
		assert!(queue.push(request(a, vec![]).0, now).is_none());
		assert_eq!(queue.pop().map(|(_, r)| r.peer), Some(a));
		// Requests of the held peer queue up but are not taken.
		assert!(queue.push(request(a, vec![]).0, now).is_none());
		assert!(queue.push(request(b, vec![]).0, now).is_none());
		assert_eq!(queue.pop().map(|(_, r)| r.peer), Some(b));
		assert!(queue.pop().is_none());
		queue.release(a);
		assert_eq!(queue.pop().map(|(_, r)| r.peer), Some(a));
	}

	#[test]
	fn small_requests_replace_waiting_ranges_in_a_full_queue() {
		let mut queue = InboundQueue::default();
		let now = Instant::now();
		let range = |max| messages(channel(2000), 0, Default::default(), max).encode();
		for _ in 0..INBOUND_QUEUE_SIZE {
			assert!(queue.push(request(PeerId::random(), range(1)).0, now).is_none());
		}

		let peer = PeerId::random();
		assert!(queue.push(request(peer, range(1)).0, now).is_some_and(|r| r.peer == peer));
		for _ in 0..2 {
			let displaced = queue.push(request(peer, range(0)).0, now).expect("the queue is full");
			assert!(displaced.peer != peer && !is_small(&displaced));
		}
		// A peer with more requests waiting cannot push out others.
		assert!(queue.push(request(peer, range(0)).0, now).is_some_and(|r| r.peer == peer));

		assert!(queue.pop_where(is_small).is_some_and(|(_, r)| r.peer == peer));
		queue.release(peer);
		let left = std::iter::from_fn(|| queue.pop()).count();
		assert_eq!((left, queue.queued), (INBOUND_QUEUE_SIZE - 1, 0));
		assert!(queue.rotation.is_empty());
	}

	#[test]
	fn an_undecodable_request_costs_reputation_and_a_valid_one_does_not() {
		let mut handler = Handler::new(InFlightLimits::default());
		let peer = PeerId::random();
		let (incoming, mut bad) = request(peer, vec![0xff; 3]);
		handler.requests.try_send(incoming).unwrap();
		handler.pool.run_until_stalled();
		let bad = answered(&mut bad).expect("refused");
		assert_eq!(bad.result, Err(()));
		assert_eq!(bad.reputation_changes.len(), 1);
		assert!(bad.reputation_changes[0].value < 0);

		// The refusal releases the peer, so its next request is served.
		let good = answered(&mut handler.request(peer)).expect("served");
		assert!(good.result.is_ok());
		assert!(good.reputation_changes.is_empty());
	}

	#[test]
	fn a_peer_beyond_its_cap_is_refused_at_once() {
		let mut handler = Handler::new(InFlightLimits::default());
		let peer = PeerId::random();
		// Keep the first response in flight while the peer's queue fills.
		let mut responses: Vec<_> =
			(0..MAX_QUEUED_PER_PEER + 2).map(|_| handler.request(peer)).collect();
		let mut first = answered(&mut responses[0]).expect("served");
		assert!(first.result.is_ok());
		for waiting in &mut responses[1..=MAX_QUEUED_PER_PEER] {
			assert!(answered(waiting).is_none());
		}
		let refused = answered(&mut responses[MAX_QUEUED_PER_PEER + 1]).expect("refused");
		assert_eq!(refused.result, Err(()));

		// Each sent response lets the next request through.
		for waiting in &mut responses[1..=MAX_QUEUED_PER_PEER] {
			first.sent_feedback.take().unwrap().send(()).unwrap();
			handler.pool.run_until_stalled();
			first = answered(waiting).expect("served once the previous response is sent");
			assert!(first.result.is_ok());
		}
	}

	#[test]
	fn the_total_queue_is_capped_across_peers() {
		let mut queue = InboundQueue::default();
		let now = Instant::now();
		for _ in 0..INBOUND_QUEUE_SIZE {
			assert!(queue.push(request(PeerId::random(), vec![]).0, now).is_none());
		}

		let peer = PeerId::random();
		assert!(queue.push(request(peer, vec![]).0, now).is_some());
		assert!(!queue.per_peer.contains_key(&peer));
		assert!(queue.pop().is_some());
		assert!(queue.push(request(peer, vec![]).0, now).is_none());
	}

	#[test]
	fn a_full_queue_makes_room_for_a_less_represented_peer() {
		let mut queue = InboundQueue::default();
		let now = Instant::now();
		let (a, b) = (PeerId::random(), PeerId::random());
		for position in 0..3 {
			admit(&mut queue, request(a, vec![position]).0, now);
		}
		let (tail, mut displaced) = request(a, vec![3]);
		admit(&mut queue, tail, now);
		admit(&mut queue, request(b, vec![0]).0, now);
		for _ in queue.queued..INBOUND_QUEUE_SIZE {
			admit(&mut queue, request(PeerId::random(), vec![]).0, now);
		}

		let (incoming, mut accepted) = request(b, vec![1]);
		admit(&mut queue, incoming, now);
		assert!(answered(&mut accepted).is_none());
		assert_eq!(answered(&mut displaced).unwrap().result, Err(()));
		let (incoming, mut refused) = request(b, vec![2]);
		admit(&mut queue, incoming, now);
		assert_eq!(
			answered(&mut refused).unwrap().result,
			Err(()),
			"swapping queue lengths buys nothing"
		);
		assert_eq!(queue.queued, INBOUND_QUEUE_SIZE);

		let mut served = Vec::new();
		let mut total = 0;
		while let Some((_, next)) = queue.pop() {
			if next.peer == a || next.peer == b {
				served.push((next.peer, next.payload[0]));
			}
			queue.release(next.peer);
			total += 1;
		}
		assert_eq!(served, [(a, 0), (b, 0), (a, 1), (b, 1), (a, 2)]);
		assert_eq!(total, INBOUND_QUEUE_SIZE);
		assert!(queue.is_empty());
	}

	#[test]
	fn a_peer_is_served_again_once_its_response_is_sent() {
		let mut handler = Handler::new(InFlightLimits::default());
		let (a, b) = (PeerId::random(), PeerId::random());
		let (mut first, mut second, mut other) =
			(handler.request(a), handler.request(a), handler.request(b));
		let first = answered(&mut first).expect("served");
		assert!(first.result.is_ok());
		assert!(answered(&mut second).is_none(), "waits while the first response is not sent");
		assert!(answered(&mut other).expect("another peer is served").result.is_ok());

		first.sent_feedback.unwrap().send(()).unwrap();
		handler.pool.run_until_stalled();
		assert!(answered(&mut second).expect("served").result.is_ok());
	}

	#[test]
	fn a_response_the_network_drops_frees_its_peer() {
		let mut handler = Handler::new(InFlightLimits::default());
		let peer = PeerId::random();
		let (mut first, mut second) = (handler.request(peer), handler.request(peer));
		// The network drops the response, and its feedback sender with it.
		drop(answered(&mut first).expect("served"));
		handler.pool.run_until_stalled();
		assert!(answered(&mut second).expect("served").result.is_ok());
	}

	#[test]
	fn a_response_never_reported_sent_frees_its_peer_after_the_timeout() {
		let timeout = Duration::from_millis(50);
		let mut handler = Handler::new(InFlightLimits { timeout, ..Default::default() });
		let peer = PeerId::random();
		let (mut first, mut second) = (handler.request(peer), handler.request(peer));
		// The network keeps the response and never resolves its feedback.
		let _unreported = answered(&mut first).expect("served");
		assert!(answered(&mut second).is_none());
		handler.pool.run_until(Delay::new(timeout * 4));
		assert!(answered(&mut second).expect("served after the timeout").result.is_ok());
	}

	#[test]
	fn response_bytes_in_flight_are_capped_across_peers() {
		let mut handler = Handler::new(InFlightLimits {
			max_bytes: 2 * MAX_RESPONSE_SIZE as usize + 1024,
			..Default::default()
		});
		// An unknown root has a small encoded error response.
		let small =
			messages(channel(2000), 0, polkadot_primitives::StreamsRoot(Default::default()), 0)
				.encode();
		let (incoming, mut response) = request(PeerId::random(), small);
		handler.requests.try_send(incoming).unwrap();
		handler.pool.run_until_stalled();
		let small = answered(&mut response).unwrap();
		assert!(small.result.as_ref().unwrap().len() < 1024);
		let large = answered(&mut handler.request(PeerId::random())).unwrap();
		assert!(large.result.as_ref().unwrap().len() > 1024);

		let reads = handler.store.1.load(Ordering::SeqCst);
		let mut first = handler.request(PeerId::random());
		let mut second = handler.request(PeerId::random());
		assert!(handler.requests.is_empty(), "still admitting requests");
		assert!(answered(&mut first).is_none() && answered(&mut second).is_none());

		small.sent_feedback.unwrap().send(()).unwrap();
		handler.pool.run_until_stalled();
		assert!(answered(&mut first).is_none());
		assert_eq!(handler.store.1.load(Ordering::SeqCst), reads);

		large.sent_feedback.unwrap().send(()).unwrap();
		handler.pool.run_until_stalled();
		let first = answered(&mut first).expect("the first waiting peer keeps its turn");
		assert!(first.result.is_ok());
		assert!(answered(&mut second).is_none());
		first.sent_feedback.unwrap().send(()).unwrap();
		handler.pool.run_until_stalled();
		assert!(answered(&mut second).unwrap().result.is_ok());
	}

	#[test]
	fn small_requests_do_not_wait_for_room_for_a_full_response() {
		// Room for one full response at a time.
		let mut handler = Handler::new(InFlightLimits {
			max_bytes: 2 * MAX_RESPONSE_SIZE as usize,
			..Default::default()
		});
		let _unread = answered(&mut handler.request(PeerId::random())).expect("served");
		let collator = PeerId::random();
		let mut range = handler.request(collator);
		assert!(answered(&mut range).is_none(), "no room for another full response");

		let Ok(MessagesRequest::Range { stream, under, .. }) =
			MessagesRequest::decode(&mut &handler.payload[..])
		else {
			unreachable!("the handler's request is a range")
		};
		let mut send = |peer, payload: MessagesRequest| {
			let (incoming, response) = request(peer, payload.encode());
			handler.requests.try_send(incoming).unwrap();
			handler.pool.run_until_stalled();
			response
		};
		// The proof overtakes the same peer's waiting range.
		let mut proof = send(collator, messages(stream, 0, under, 0));
		let proof = answered(&mut proof).expect("served").result.unwrap();
		assert!(matches!(
			FetchResponse::decode(&mut &proof[..]),
			Ok(Ok(MessagesResponse::Range(range))) if range.payloads.is_empty()
		));
		let mut ack_head = send(PeerId::random(), head(ack(2000), under));
		let ack_head = answered(&mut ack_head).expect("served").result.unwrap();
		assert!(matches!(
			FetchResponse::decode(&mut &ack_head[..]),
			Ok(Ok(MessagesResponse::Head(head))) if head.payload[..] == ACK_HEAD
		));
		// The head of a channel is a payload.
		assert!(answered(&mut send(PeerId::random(), head(stream, under))).is_none());
		assert!(answered(&mut range).is_none());
	}

	#[test]
	fn a_full_response_fits_the_response_size() {
		use codec::{Compact, CompactLen, MaxEncodedLen};
		use cumulus_primitives_spec_messaging::{
			streams_root::TreeStep, MmrExtensionProof, MmrFrontier, StreamProof,
		};
		use cumulus_primitives_spec_messaging_protocol::{
			FetchError, HeadResponse, Lift, RangeResponse, MAX_MESSAGES_PER_RESPONSE,
			MAX_SPECULATIVE_MESSAGE_LEN,
		};
		use sp_core::H256;

		// Each part at its bound; a length prefix is at most that of the largest payload.
		let framing = 2 +
			MmrFrontier::max_encoded_len() +
			MmrExtensionProof::max_encoded_len() +
			StreamProof::max_encoded_len() +
			Compact::<u32>::compact_len(&MAX_MESSAGES_PER_RESPONSE) +
			MAX_MESSAGES_PER_RESPONSE as usize *
				Compact::<u32>::compact_len(&MAX_SPECULATIVE_MESSAGE_LEN);
		assert!(framing.max(FetchError::max_encoded_len() + 1) as u64 <= MAX_FRAMING_BYTES);

		// A response that reaches every bound at once encodes within the size.
		let peaks = vec![H256::repeat_byte(1); 48];
		let full = MmrFrontier::from_parts(peaks.clone(), (1 << 48) - 1).unwrap();
		let count = MAX_MESSAGES_PER_RESPONSE as usize;
		let payload = vec![7u8; MAX_PAYLOAD_BYTES as usize / count];
		let step = TreeStep { split_bit: 0, sibling: H256::repeat_byte(2) };
		let tree_proof = StreamProof { steps: vec![step; 64].try_into().unwrap() };
		let head: FetchResponse = Ok(MessagesResponse::Head(HeadResponse {
			frontier: full.clone(),
			payload: vec![7; MAX_SPECULATIVE_MESSAGE_LEN as usize].try_into().unwrap(),
			tree_proof: tree_proof.clone(),
		}));
		assert!(head.encode().len() as u64 <= MAX_RESPONSE_SIZE);
		let response: FetchResponse = Ok(MessagesResponse::Range(RangeResponse {
			frontier: full,
			payloads: vec![payload; count].try_into().unwrap(),
			lift: Lift {
				extension: MmrExtensionProof {
					leaf_count: 1 << 48,
					connecting_nodes: peaks.try_into().unwrap(),
				},
				tree_proof,
			},
		}));
		assert!(response.encode().len() as u64 <= MAX_RESPONSE_SIZE);
	}

	#[test]
	fn the_handler_returns_once_the_channel_is_closed_and_drained() {
		let (archive, payload) = archive_and_request(Arc::new(MemoryStore::default()));
		let (tx, rx) = async_channel::bounded(16);
		let (incoming, response) = request(PeerId::random(), payload);
		tx.try_send(incoming).unwrap();
		drop(tx);
		futures::executor::block_on(run_request_handler(archive, rx));
		assert!(futures::executor::block_on(response).unwrap().result.is_ok());
	}

	#[test]
	fn queued_requests_expire_at_the_network_timeout() {
		let mut handler = Handler::new(InFlightLimits::default());
		let peer = PeerId::random();
		let first = answered(&mut handler.request(peer)).unwrap();
		let mut fresh = handler.request(peer);
		handler.now.set(handler.now.get() + TIMEOUT - Duration::from_nanos(1));
		first.sent_feedback.unwrap().send(()).unwrap();
		handler.pool.run_until_stalled();
		let fresh = answered(&mut fresh).expect("still within the deadline");
		assert!(fresh.result.is_ok());

		let mut expired = handler.request(peer);
		let reads = handler.store.1.load(Ordering::SeqCst);
		handler.now.set(handler.now.get() + TIMEOUT);
		fresh.sent_feedback.unwrap().send(()).unwrap();
		handler.pool.run_until_stalled();
		assert_eq!(handler.store.1.load(Ordering::SeqCst), reads);
		assert!(expired.try_recv().is_err(), "the handler dropped the expired request");
		assert!(answered(&mut handler.request(peer)).unwrap().result.is_ok());
	}

	#[test]
	fn a_request_the_network_dropped_is_not_answered() {
		let mut handler = Handler::new(InFlightLimits::default());
		let peer = PeerId::random();
		let mut first = answered(&mut handler.request(peer)).expect("served");
		for _ in 0..10 {
			drop(handler.request(peer));
		}
		let reads = handler.store.1.load(Ordering::SeqCst);
		first.sent_feedback.take().unwrap().send(()).unwrap();
		handler.pool.run_until_stalled();
		assert_eq!(
			handler.store.1.load(Ordering::SeqCst),
			reads,
			"no archive reads for dropped requests"
		);
	}
}
