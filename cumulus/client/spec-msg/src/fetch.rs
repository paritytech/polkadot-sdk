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

//! The requester side of the fetch protocol. Responses are verified under the named root.
//! Some refusals are expected, so a refusal is reported only once another peer served the same
//! request; a response that does not verify is always reported.

use crate::{
	metrics::{FetchKind, FetchMetrics, Metrics},
	pool::Binding,
	protocol::{MAX_DECODE_DEPTH, MAX_PAYLOAD_BYTES, TIMEOUT},
	LOG_TARGET,
};
use codec::{DecodeLimit, Encode};
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::{MessagePosition, MmrFrontier, StreamId, StreamsRoot};
use cumulus_primitives_spec_messaging_protocol::{
	verify_channel_messages, verify_messages, FetchError, FetchResponse, HeadResponse,
	MessagesRequest, MessagesResponse, RangeResponse, VerifyError, MAX_MESSAGES_PER_RESPONSE,
	MAX_SPECULATIVE_MESSAGE_LEN,
};
use futures::{future::select_ok, select, Future, FutureExt};
use futures_timer::Delay;
use parking_lot::Mutex;
use sc_network::{
	request_responses::RequestFailure, IfDisconnected, NetworkRequest, PeerId, ProtocolName,
};
use std::{
	collections::{BTreeMap, HashSet},
	sync::Arc,
	time::Duration,
};

/// How often a request checks whether the peer another request is dialing is connected.
const DIAL_RETRY: Duration = Duration::from_millis(100);

/// How a request to one of a source's peers went, for the [`Transport`] to act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
	/// The peer answered with a response that verified.
	Served,
	/// The request failed: the peer could not be reached, did not answer in time, or cut its page
	/// short.
	Failed,
	/// The peer answered with junk, or with a response that does not verify under the root the
	/// request named.
	Bad,
	/// The peer refused, with a [`FetchError`], a request another peer then served.
	Refused,
	/// The peer refused, with a [`FetchError`], a request no peer served. Some refusals are
	/// expected, e.g. of a root too new for every peer, so this alone is no failure; but a peer
	/// that only ever refuses serves nothing.
	Declined,
}

/// How a request reaches a source's collators.
#[async_trait::async_trait]
pub trait Transport: Send + Sync {
	/// The peers that serve `source`, in the order to try them.
	fn peers(&self, source: ParaId) -> Vec<PeerId>;

	/// Send one encoded request to `peer` and return the encoded response.
	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String>;

	/// Note how a request to `source`'s `peer` went. A refusal is reported, as
	/// [`Outcome::Refused`], only when another peer served the request.
	fn report(&self, _source: ParaId, _peer: PeerId, _outcome: Outcome) {}
}

/// Rotates the first peer asked so a slow peer does not delay every round.
pub(crate) struct Rotating<T: ?Sized> {
	inner: Arc<T>,
	rounds: Mutex<BTreeMap<ParaId, usize>>,
}

impl<T: ?Sized> Rotating<T> {
	pub(crate) fn new(inner: Arc<T>) -> Self {
		Self { inner, rounds: Mutex::default() }
	}

	pub(crate) fn next_round(&self, source: ParaId) {
		*self.rounds.lock().entry(source).or_default() += 1;
	}
}

#[async_trait::async_trait]
impl<T: Transport + ?Sized> Transport for Rotating<T> {
	fn peers(&self, source: ParaId) -> Vec<PeerId> {
		let mut peers = self.inner.peers(source);
		if !peers.is_empty() {
			let round = self.rounds.lock().get(&source).copied().unwrap_or_default();
			let by = round % peers.len();
			peers.rotate_left(by);
		}
		peers
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		self.inner.request(peer, request).await
	}

	fn report(&self, source: ParaId, peer: PeerId, outcome: Outcome) {
		self.inner.report(source, peer, outcome)
	}
}

/// [`Transport`] over the node's network, to a static set of peers per source.
pub struct NetworkTransport {
	network: Arc<dyn NetworkRequest + Send + Sync>,
	protocol: ProtocolName,
	peers: BTreeMap<ParaId, Vec<PeerId>>,
	/// The peers one of our requests is dialing.
	dialing: Mutex<HashSet<PeerId>>,
}

impl NetworkTransport {
	/// Keep each peer once per source in first-seen order, even if it has several addresses.
	/// The network must know how to reach the peers, for example as reserved peers.
	pub fn new(
		network: Arc<dyn NetworkRequest + Send + Sync>,
		protocol: ProtocolName,
		mut peers: BTreeMap<ParaId, Vec<PeerId>>,
	) -> Self {
		for ids in peers.values_mut() {
			let mut seen = HashSet::new();
			ids.retain(|id| seen.insert(*id));
		}
		Self { network, protocol, peers, dialing: Mutex::default() }
	}
}

#[async_trait::async_trait]
impl Transport for NetworkTransport {
	fn peers(&self, source: ParaId) -> Vec<PeerId> {
		self.peers.get(&source).cloned().unwrap_or_default()
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		let send = |connect| {
			self.network
				.request(peer, self.protocol.clone(), request.clone(), None, connect)
		};
		// litep2p keeps only the last request to a peer it is dialing, so one request dials and the
		// others wait until the peer is connected.
		let response = async {
			loop {
				match send(IfDisconnected::ImmediateError).await {
					Err(RequestFailure::NotConnected) => {},
					result => return result,
				}
				if self.dialing.lock().insert(peer) {
					sp_core::defer!(self.dialing.lock().remove(&peer););
					return send(IfDisconnected::TryConnect).await;
				}
				Delay::new(DIAL_RETRY).await;
			}
		}
		.map(|result| result.map(|(response, _)| response).map_err(|e| e.to_string()));
		request_with_timeout(response, Delay::new(2 * TIMEOUT)).await
	}
}

/// The network's own timeout starts once the request is sent. litep2p can lose a request while it
/// dials the peer and then never answers it.
async fn request_with_timeout(
	request: impl Future<Output = Result<Vec<u8>, String>>,
	timeout: impl Future<Output = ()>,
) -> Result<Vec<u8>, String> {
	select! {
		response = request.fuse() => response,
		_ = timeout.fuse() => Err("the network never answered the request".into()),
	}
}

/// Why no response was accepted.
#[derive(Debug, PartialEq, Eq)]
pub enum RequestError {
	/// No peer is known for the source.
	NoPeers,
	/// No peer supplied a usable response. Typed refusals distinguish a pruned range from
	/// an unknown root.
	Unserved {
		/// The peers that answered with a [`FetchError`].
		refusals: Vec<(PeerId, FetchError)>,
	},
	/// A response verified under the named root, but from another frontier than the stored one
	/// at the same leaf count: the stream under that root does not run through the stored
	/// frontier. No peer can serve one that does.
	Diverged,
}

/// Ask `source`'s peers in turn until one reply verifies and fills its page.
///
/// Try the next peer if a page stops before the head with room for another maximum-size leaf
/// and the payload count is below the cap. A verified mismatch with `stored` at the same leaf
/// count ends the search with [`RequestError::Diverged`], even on a short page.
pub async fn fetch<T: Transport + ?Sized>(
	transport: &T,
	source: ParaId,
	request: &MessagesRequest,
	stored: Option<&MmrFrontier>,
) -> Result<MessagesResponse, RequestError> {
	fetch_with_metrics(transport, source, request, stored, &Metrics::default(), FetchKind::Other)
		.await
}

/// The instrumented requester. A logical fetch has one outcome even when it tries several peers.
pub(crate) async fn fetch_with_metrics<T: Transport + ?Sized>(
	transport: &T,
	source: ParaId,
	request: &MessagesRequest,
	stored: Option<&MmrFrontier>,
	metrics: &Metrics,
	kind: FetchKind,
) -> Result<MessagesResponse, RequestError> {
	let mut observation = metrics.fetch(source, kind);
	let peers = transport.peers(source);
	let asked = peers.len();
	let reply = fetch_from(transport, source, peers, request, stored, &observation, kind).await;
	observation.finish(match &reply {
		Ok(_) => "success",
		Err(RequestError::NoPeers) => "no_peers",
		Err(RequestError::Diverged) => "diverged",
		Err(RequestError::Unserved { refusals }) => {
			report_refusals(transport, source, refusals, Outcome::Declined);
			let unknown = |(_, e): &(PeerId, FetchError)| matches!(e, FetchError::UnknownStream);
			if kind.expects_unknown_stream() &&
				refusals.len() == asked &&
				refusals.iter().all(unknown)
			{
				"unknown_stream_pending"
			} else {
				"unserved"
			}
		},
	});
	reply
}

/// [`fetch()`] from `peers` only. If none of them serves, the caller reports the refusals.
async fn fetch_from<T: Transport + ?Sized>(
	transport: &T,
	source: ParaId,
	peers: Vec<PeerId>,
	request: &MessagesRequest,
	stored: Option<&MmrFrontier>,
	observation: &FetchMetrics<'_>,
	kind: FetchKind,
) -> Result<MessagesResponse, RequestError> {
	if peers.is_empty() {
		return Err(RequestError::NoPeers);
	}
	let encoded = request.encode();
	let mut refusals = Vec::new();
	for peer in peers {
		let attempt = observation.start_attempt();
		let bytes = match transport.request(peer, encoded.clone()).await {
			Ok(bytes) => bytes,
			Err(e) => {
				attempt.finish("transport_error");
				log::debug!(target: LOG_TARGET, "Peer {peer} of {source:?} did not serve: {e}");
				transport.report(source, peer, Outcome::Failed);
				continue;
			},
		};
		let response =
			match FetchResponse::decode_all_with_depth_limit(MAX_DECODE_DEPTH, &mut &bytes[..]) {
				Ok(Ok(response)) => response,
				Ok(Err(e)) => {
					attempt.finish(match e {
						FetchError::UnknownStream if kind.expects_unknown_stream() => {
							"unknown_stream_pending"
						},
						FetchError::UnknownStream => "unknown_stream",
						FetchError::UnknownRoot => "unknown_root",
						FetchError::OutsideHorizon { .. } => "outside_horizon",
						FetchError::BeyondHead => "beyond_head",
					});
					log::debug!(target: LOG_TARGET, "Peer {peer} of {source:?} refused: {e:?}");
					refusals.push((peer, e));
					continue;
				},
				Err(_) => {
					attempt.finish("decode_error");
					log::debug!(target: LOG_TARGET, "Peer {peer} of {source:?} sent junk");
					transport.report(source, peer, Outcome::Bad);
					continue;
				},
			};
		let verified = match stored {
			Some(stored) => verify_channel_messages(request, &response, stored),
			None => verify_messages(request, &response),
		};
		match verified {
			Ok(()) => {
				if let (MessagesRequest::Range { max_bytes, .. }, MessagesResponse::Range(range)) =
					(request, &response)
				{
					let end = range.frontier.leaf_count() + range.payloads.len() as u64;
					let bytes: u64 = range.payloads.iter().map(|p| p.len() as u64).sum();
					let room = u64::from((*max_bytes).min(MAX_PAYLOAD_BYTES)).saturating_sub(bytes);
					if range.lift.extension.leaf_count > end &&
						range.payloads.len() < MAX_MESSAGES_PER_RESPONSE as usize &&
						room >= u64::from(MAX_SPECULATIVE_MESSAGE_LEN)
					{
						attempt.finish("short_page");
						// An honest server fills a page up to its budget or count cap.
						transport.report(source, peer, Outcome::Failed);
						continue;
					}
				}
				served(transport, source, peer, &refusals);
				attempt.finish("success");
				return Ok(response);
			},
			Err(VerifyError::FrontierMismatch)
				if stored.is_some_and(|stored| {
					response.frontier().leaf_count() == stored.leaf_count()
				}) && verify_messages(request, &response).is_ok() =>
			{
				log::debug!(
					target: LOG_TARGET,
					"Peer {peer} of {source:?} proved {:?} under {:?} does not run through the \
					 stored frontier",
					request.stream(),
					request.under(),
				);
				// The response verifies on its own: the peer served the stream it was asked for.
				served(transport, source, peer, &refusals);
				attempt.finish("diverged");
				return Err(RequestError::Diverged);
			},
			Err(e) => {
				attempt.finish("invalid_proof");
				log::debug!(
					target: LOG_TARGET,
					"Response of peer {peer} of {source:?} does not verify: {e:?}",
				);
				transport.report(source, peer, Outcome::Bad);
			},
		}
	}
	Err(RequestError::Unserved { refusals })
}

/// Report that `peer` served a request, and that each of `refusals` refused it.
fn served<T: Transport + ?Sized>(
	transport: &T,
	source: ParaId,
	peer: PeerId,
	refusals: &[(PeerId, FetchError)],
) {
	transport.report(source, peer, Outcome::Served);
	report_refusals(transport, source, refusals, Outcome::Refused);
}

fn report_refusals<T: Transport + ?Sized>(
	transport: &T,
	source: ParaId,
	refusals: &[(PeerId, FetchError)],
	outcome: Outcome,
) {
	for (refused, _) in refusals {
		transport.report(source, *refused, outcome);
	}
}

pub(crate) async fn fetch_head<T: Transport + ?Sized>(
	transport: &T,
	source: ParaId,
	stream: StreamId,
	under: StreamsRoot,
	metrics: &Metrics,
	kind: FetchKind,
) -> Result<HeadResponse, RequestError> {
	let request = MessagesRequest::Head { stream, under };
	match fetch_with_metrics(transport, source, &request, None, metrics, kind).await? {
		MessagesResponse::Head(head) => Ok(head),
		MessagesResponse::Range(_) => unreachable!("fetch verifies the response variant; qed"),
	}
}

pub(crate) async fn fetch_range<T: Transport + ?Sized>(
	transport: &T,
	source: ParaId,
	stream: StreamId,
	under: StreamsRoot,
	start: MessagePosition,
	max_bytes: u32,
	stored: Option<&MmrFrontier>,
	metrics: &Metrics,
	kind: FetchKind,
) -> Result<RangeResponse, RequestError> {
	let request = MessagesRequest::Range { stream, under, start, max_bytes };
	match fetch_with_metrics(transport, source, &request, stored, metrics, kind).await? {
		MessagesResponse::Range(range) => Ok(range),
		MessagesResponse::Head(_) => unreachable!("fetch verifies the response variant; qed"),
	}
}

/// The lift of `stream` at `end` to `under`, from the first of `source`'s peers to prove it. The
/// replies carry no payloads, so ask all peers at once: a hung one then costs no time.
pub(crate) async fn fetch_lift<T: Transport + ?Sized>(
	transport: &T,
	source: ParaId,
	stream: StreamId,
	under: StreamsRoot,
	end: &MmrFrontier,
	metrics: &Metrics,
) -> Option<Binding> {
	let start = MessagePosition(end.leaf_count());
	let request = MessagesRequest::Range { stream, under, start, max_bytes: 0 };
	let kind = FetchKind::Proof;
	let mut observation = metrics.fetch(source, kind);
	let peers = transport.peers(source);
	if peers.is_empty() {
		observation.finish("no_peers");
		return None;
	}
	let failed = Mutex::new(("unserved", Vec::new()));
	let replies = peers.into_iter().map(|peer| {
		let (request, observation, failed) = (&request, &observation, &failed);
		async move {
			match fetch_from(transport, source, vec![peer], request, Some(end), observation, kind)
				.await
			{
				Ok(MessagesResponse::Range(range)) => return Ok(range.lift),
				Err(RequestError::Unserved { refusals }) => failed.lock().1.extend(refusals),
				Err(RequestError::Diverged) => failed.lock().0 = "diverged",
				_ => {},
			}
			Err(())
		}
		.boxed()
	});
	// Unlike `FuturesUnordered`, this never wakes itself, which would make the caller's stop
	// before it has polled every lift.
	let lift = select_ok(replies).await.ok().map(|(lift, _)| lift);
	let (failure, refusals) = failed.into_inner();
	let result = if lift.is_some() { "success" } else { failure };
	let answered = matches!(result, "success" | "diverged");
	let outcome = if answered { Outcome::Refused } else { Outcome::Declined };
	report_refusals(transport, source, &refusals, outcome);
	observation.finish(result);
	lift
}

#[cfg(test)]
mod tests {
	use super::*;
	use futures::{
		executor::block_on,
		future::{pending, ready},
	};

	#[test]
	fn a_request_the_network_never_answers_times_out() {
		assert!(block_on(request_with_timeout(pending(), ready(()))).is_err());
		let response = Ok(vec![1]);
		assert_eq!(block_on(request_with_timeout(ready(response.clone()), pending())), response);
	}
}
