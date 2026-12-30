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

use crate::{
	fetch::{fetch, NetworkTransport, Transport},
	protocol::{answer, fetch_protocol_config, protocol_name},
	tests::{channel, head, import, messages, payloads, payloads_of, Model, TestArchive},
	Archive, MemoryStore,
};
use codec::Encode;
use cumulus_primitives_core::ParaId;
use cumulus_primitives_spec_messaging::MmrFrontier;
use polkadot_core_primitives::{Block, Hash};
use sc_network::{
	config::{
		FullNetworkConfiguration, IncomingRequest, MultiaddrWithPeerId, NetworkConfiguration,
		OutgoingResponse, Params, Role,
	},
	request_responses::{OutboundFailure, RequestFailure},
	service::traits::NetworkService,
	Litep2pNetworkBackend, NetworkBackend, NotificationMetrics, NotificationService, PeerId,
	ProtocolName,
};
use std::{
	collections::BTreeMap,
	sync::{
		atomic::{AtomicBool, Ordering},
		Arc,
	},
	time::Duration,
};

struct Peer {
	network: Arc<dyn NetworkService>,
	requests: async_channel::Receiver<IncomingRequest>,
	_block_announces: Box<dyn NotificationService>,
}

impl Peer {
	fn start<N: NetworkBackend<Block, Hash>>(
		protocol: &ProtocolName,
		boot_nodes: Vec<MultiaddrWithPeerId>,
	) -> Self {
		let mut local = NetworkConfiguration::new_local();
		local.boot_nodes = boot_nodes;
		let mut config = FullNetworkConfiguration::new(&local, None);
		let (fetch, requests) = fetch_protocol_config::<Block, N>(protocol.clone());
		config.add_request_response_protocol(fetch);
		let (block_announce_config, announcements) = N::notification_config(
			"/block-announces/1".into(),
			vec![],
			1024,
			None,
			Default::default(),
			NotificationMetrics::new(None),
			config.peer_store_handle(),
		);
		let worker = N::new(Params {
			role: Role::Full,
			executor: Box::new(|task| {
				tokio::spawn(task);
			}),
			network_config: config,
			protocol_id: "spec-msg-test".into(),
			genesis_hash: Hash::zero(),
			fork_id: None,
			metrics_registry: None,
			block_announce_config,
			ipfs_config: None,
			notification_metrics: NotificationMetrics::new(None),
		})
		.expect("start loopback network");
		let network = worker.network_service();
		tokio::spawn(worker.run());
		Self { network, requests, _block_announces: announcements }
	}

	async fn answer(&self, archive: &TestArchive, expected: &[u8]) {
		let request = self.requests.recv().await.expect("peer receives the request");
		assert_eq!(request.payload, expected);
		let response = answer(archive, &request.payload).expect("valid archive request");
		request
			.pending_response
			.send(OutgoingResponse {
				result: Ok(response),
				reputation_changes: vec![],
				sent_feedback: None,
			})
			.expect("request is still open");
	}
}

struct CheckTimeout {
	transport: NetworkTransport,
	slow: PeerId,
	timed_out: AtomicBool,
}

#[async_trait::async_trait]
impl Transport for CheckTimeout {
	fn peers(&self, source: ParaId) -> Vec<PeerId> {
		self.transport.peers(source)
	}

	async fn request(&self, peer: PeerId, request: Vec<u8>) -> Result<Vec<u8>, String> {
		if peer != self.slow {
			assert!(
				self.timed_out.load(Ordering::Relaxed),
				"fallback started before the first peer timed out"
			);
		}
		let result = self.transport.request(peer, request).await;
		if peer == self.slow {
			assert_eq!(result, Err(RequestFailure::Network(OutboundFailure::Timeout).to_string()));
			self.timed_out.store(true, Ordering::Relaxed);
		}
		result
	}
}

#[tokio::test]
async fn a_timed_out_range_fetch_tries_the_next_archive_peer() {
	tokio::time::timeout(Duration::from_secs(60), async {
		let protocol = protocol_name(Hash::zero());
		let slow = Peer::start::<Litep2pNetworkBackend>(&protocol, vec![]);
		let healthy = Peer::start::<Litep2pNetworkBackend>(&protocol, vec![]);
		let addresses = [&slow, &healthy]
			.into_iter()
			.map(|peer| MultiaddrWithPeerId {
				peer_id: peer.network.local_peer_id(),
				multiaddr: peer
					.network
					.listen_addresses()
					.into_iter()
					.next()
					.expect("loopback listen address"),
			})
			.collect();
		let requester = Peer::start::<Litep2pNetworkBackend>(&protocol, addresses);
		let source = ParaId::from(1000);
		let first = slow.network.local_peer_id();
		let second = healthy.network.local_peer_id();
		let other = ParaId::from(1001);
		let transport = NetworkTransport::new(
			requester.network.clone(),
			protocol,
			BTreeMap::from([
				(source, vec![first, first, second, first]),
				(other, vec![second, first]),
			]),
		);

		let mut archive = Archive::open(Arc::new(MemoryStore::default()));
		let stream = channel(2000);
		let leaves = payloads(1, 3);
		let root = import(&mut archive, &mut Model::default(), 1, vec![(stream, leaves.clone())]);
		// Establish both connections before testing the request deadline.
		let warmup = head(stream, root).encode();
		for peer in [&slow, &healthy] {
			let id = peer.network.local_peer_id();
			tokio::join!(
				async {
					transport.request(id, warmup.clone()).await.expect("peer must be reachable")
				},
				peer.answer(&archive, &warmup)
			);
		}

		let transport = CheckTimeout { transport, slow: first, timed_out: AtomicBool::new(false) };
		let request = messages(stream, 0, root, u32::MAX);
		let encoded = request.encode();
		let frontier = MmrFrontier::new();
		let serve = async {
			// Dropping the response sender here would refuse the request before it times out.
			let held = slow.requests.recv().await.expect("first peer receives the range");
			assert_eq!(held.payload, encoded);
			healthy.answer(&archive, &encoded).await;
			drop(held);
		};
		let receive = async {
			let response = fetch(&transport, source, &request, Some(&frontier))
				.await
				.expect("healthy peer serves the verified range");
			assert_eq!(payloads_of(response), leaves);
		};
		tokio::join!(receive, serve);
		assert!(slow.requests.is_empty(), "the slow peer received a second range request");
		assert_eq!(transport.peers(source), [first, second]);
		assert_eq!(transport.peers(other), [second, first]);
	})
	.await
	.expect("timeout and fallback must complete");
}

#[tokio::test]
async fn requests_sent_while_dialing_a_peer_are_all_answered() {
	let protocol = protocol_name(Hash::zero());
	let peer = Peer::start::<Litep2pNetworkBackend>(&protocol, vec![]);
	let requester = Peer::start::<Litep2pNetworkBackend>(&protocol, vec![]);
	let id = peer.network.local_peer_id();
	let address = peer.network.listen_addresses().into_iter().next().unwrap();
	requester.network.add_known_address(id, address);
	// The worker handles this after the address.
	requester.network.status().await.unwrap();
	let transport = NetworkTransport::new(
		requester.network.clone(),
		protocol,
		BTreeMap::from([(ParaId::from(1000), vec![id])]),
	);

	let echo = |request: IncomingRequest| {
		let response = OutgoingResponse {
			result: Ok(request.payload),
			reputation_changes: vec![],
			sent_feedback: None,
		};
		request.pending_response.send(response).expect("request is still open");
	};
	let serve = async {
		// Hold the first response until the other requests arrive.
		let first = peer.requests.recv().await.unwrap();
		for _ in 0..2 {
			echo(peer.requests.recv().await.unwrap());
		}
		echo(first);
	};
	let ask = futures::future::join_all((0..3).map(|n| transport.request(id, vec![n])));
	let (answers, ()) =
		tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(ask, serve) })
			.await
			.expect("every request reaches the peer");
	assert_eq!(answers, [Ok(vec![0]), Ok(vec![1]), Ok(vec![2])]);
}
