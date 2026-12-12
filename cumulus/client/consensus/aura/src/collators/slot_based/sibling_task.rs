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

//! Submits V3 segments again under sibling scheduling parents, in a task of its own so a main
//! submission never waits for sibling work here. Both tasks feed the same collation-generation
//! queue, so a sibling copy can still be handled before a later core's main segment.

use std::{path::PathBuf, sync::Arc, time::Instant};

use cumulus_client_collator::service::ServiceInterface as CollatorServiceInterface;
use cumulus_client_consensus_common::ValidationCodeHashProvider;
use cumulus_primitives_core::SchedulingProof;
use cumulus_relay_chain_interface::RelayChainInterface;
use futures::{future::Either, prelude::*};
use polkadot_primitives::CoreIndex;
use sc_utils::mpsc::TracingUnboundedReceiver;
use sp_runtime::traits::Block as BlockT;

use super::{
	collation_task::CollationSubmitter,
	message::CollationParts,
	scheduling::{SiblingParams, SiblingResolver},
};

const LOG_TARGET: &str = "aura::cumulus::sibling_task";

/// A submitted V3 segment, to submit again under the siblings of its scheduling parent.
pub(super) struct SiblingRequest<Block: BlockT> {
	/// The core the segment was submitted for.
	pub core_index: CoreIndex,
	/// The segment's headers, oldest first, to rebuild its parts from the resubmission store.
	pub headers: Vec<Block::Header>,
	/// The main submission's proof; only its header chain is swapped per sibling.
	pub proof: SchedulingProof,
	/// Bundles in the segment that were freshly built; logs only.
	pub fresh: usize,
	/// The slot inputs for finding the siblings.
	pub params: SiblingParams,
}

impl<Block: BlockT> SiblingRequest<Block> {
	pub(super) fn new(
		core_index: CoreIndex,
		resubmittable_headers: &[Block::Header],
		bundle: Option<&CollationParts<Block>>,
		proof: SchedulingProof,
		params: SiblingParams,
	) -> Self {
		let fresh_headers = bundle.into_iter().flat_map(|parts| &parts.blocks).map(|b| b.header());
		Self {
			core_index,
			headers: resubmittable_headers.iter().chain(fresh_headers).cloned().collect(),
			proof,
			fresh: usize::from(bundle.is_some()),
			params,
		}
	}
}

/// Parameters for the sibling task.
pub struct Params<Block: BlockT, RClient, CS, Backend, CHP> {
	/// A handle to the relay-chain client.
	pub relay_client: RClient,
	/// Segments the collation task submitted.
	pub requests: TracingUnboundedReceiver<SiblingRequest<Block>>,
	/// Collator service interface
	pub collator_service: CS,
	/// When set, the collator will export every produced `POV` to this folder.
	pub export_pov: Option<PathBuf>,
	/// The para client's backend, used to rebuild segments from the resubmission store.
	pub para_backend: Arc<Backend>,
	/// Validation code hash provider, used while rebuilding segments.
	pub code_hash_provider: CHP,
}

/// Submit each requested segment again under the siblings of its scheduling parent, if any.
pub async fn run_sibling_task<Block, RClient, CS, Backend, CHP>(
	Params {
		relay_client,
		mut requests,
		collator_service,
		export_pov,
		para_backend,
		code_hash_provider,
	}: Params<Block, RClient, CS, Backend, CHP>,
) where
	Block: BlockT,
	CS: CollatorServiceInterface<Block> + Send + Sync + 'static,
	RClient: RelayChainInterface + 'static,
	Backend: sc_client_api::Backend<Block> + 'static,
	CHP: ValidationCodeHashProvider<Block::Hash> + Send + Sync + 'static,
{
	let Ok(overseer_handle) = relay_client.overseer_handle() else {
		tracing::error!(target: LOG_TARGET, "Failed to get overseer handle.");
		return;
	};
	let mut submitter = CollationSubmitter::new(
		overseer_handle,
		collator_service,
		export_pov,
		para_backend,
		code_hash_provider,
	);
	let mut siblings = SiblingResolver::new(relay_client);
	siblings.ensure_subscribed().await;

	while let Some(request) = next_request(&mut requests, &mut siblings).await {
		if Instant::now() >= request.params.valid_until {
			let core_index = request.core_index;
			tracing::debug!(target: LOG_TARGET, ?core_index, "Sibling submission too late.");
			continue;
		}
		let chains = siblings.resolve(&request.proof, &request.params).await;
		if !chains.is_empty() {
			submitter.submit_to_siblings(request, chains).await;
		}
		siblings.ensure_subscribed().await;
	}
}

/// The next request, recording relay imports while waiting for it: they are the only source of
/// siblings that never became best.
async fn next_request<Block: BlockT, RelayClient: RelayChainInterface + 'static>(
	requests: &mut TracingUnboundedReceiver<SiblingRequest<Block>>,
	siblings: &mut SiblingResolver<RelayClient>,
) -> Option<SiblingRequest<Block>> {
	loop {
		let absorb = siblings.absorb_next();
		futures::pin_mut!(absorb);
		// Not `select!`: it skips a closed channel, which would wait on imports forever.
		if let Either::Left((request, _)) = future::select(requests.next(), absorb).await {
			return request;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::collators::slot_based::tests::{relay_header_with_slot, TestRelayClient};
	use cumulus_test_client::runtime::Block;
	use sp_runtime::traits::Header as _;

	/// Headers are the resubmitted ones, oldest first, then the fresh bundle's.
	#[test]
	fn request_lists_resubmitted_then_fresh_headers() {
		let header = |number| {
			<Block as BlockT>::Header::new(
				number,
				Default::default(),
				Default::default(),
				Default::default(),
				Default::default(),
			)
		};
		let fresh = CollationParts {
			relay_parent: Default::default(),
			parent_header: header(2),
			blocks: vec![Block::new(header(3), vec![]), Block::new(header(4), vec![])],
			proof: sp_api::StorageProof::empty(),
			validation_code_hash: polkadot_primitives::Hash::default().into(),
			validation_data: Default::default(),
			relay_parent_session: 0,
		};
		let proof =
			SchedulingProof::new(vec![], relay_header_with_slot(1, Default::default(), 1), None);
		let params = SiblingParams {
			relay_production_slot: Default::default(),
			max_relay_parent_session_age: 0,
			valid_until: Instant::now(),
		};
		let numbers = |request: SiblingRequest<Block>| {
			(request.headers.iter().map(|h| *h.number()).collect::<Vec<_>>(), request.fresh)
		};

		let resubmitted = [header(1), header(2)];
		let request = SiblingRequest::new(
			CoreIndex(0),
			&resubmitted,
			Some(&fresh),
			proof.clone(),
			params.clone(),
		);
		assert_eq!(numbers(request), (vec![1, 2, 3, 4], 1));
		let request = SiblingRequest::new(CoreIndex(0), &resubmitted, None, proof, params);
		assert_eq!(numbers(request), (vec![1, 2], 0));
	}

	/// Relay imports arriving while waiting for a request are recorded, and a closed channel ends
	/// the wait.
	#[tokio::test]
	async fn next_request_records_imports_while_idle() {
		let (import_tx, import_rx) = futures::channel::mpsc::unbounded();
		let mut siblings = SiblingResolver::with_imports(
			TestRelayClient::new(Default::default()),
			Box::pin(import_rx),
		);
		let (tx, mut rx) = sc_utils::mpsc::tracing_unbounded::<SiblingRequest<Block>>("test", 16);

		{
			let next = next_request(&mut rx, &mut siblings);
			futures::pin_mut!(next);
			assert!(futures::poll!(next.as_mut()).is_pending());
			let import = relay_header_with_slot(1, Default::default(), 1);
			import_tx.unbounded_send(import).expect("receiver is alive; qed");
			// Absorbs the import and keeps waiting for a request.
			assert!(futures::poll!(next.as_mut()).is_pending());
			drop(tx);
			assert!(next.await.is_none());
		}
		assert_eq!(siblings.recorded(), 1);
	}
}
