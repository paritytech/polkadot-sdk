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

//! The Cumulus [`CollatorService`] is a utility struct for performing common
//! operations used in parachain consensus/authoring.

use cumulus_primitives_core::{
	bundle_provides,
	relay_chain::Hash as RelayHash,
	signals::{split_at_separator, ump_signal_tail},
	CollationInfo, CollectCollationInfo, ParachainBlockData, SchedulingProof,
};

use cumulus_primitives_spec_messaging::{ConsumptionRecord, LiftsBySource};
use cumulus_primitives_spec_messaging_protocol::MessagingInherentData;
use sc_client_api::BlockBackend;
use sp_api::{ApiExt, ProvideRuntimeApi, StorageProof};
use sp_consensus::BlockStatus;
use sp_runtime::traits::{Block as BlockT, HashingFor, Header as HeaderT, Zero};

use cumulus_client_consensus_common::ParachainCandidate;
use polkadot_node_primitives::{BlockData, Collation, MaybeCompressedPoV, PoV};

use codec::Encode;
use std::sync::Arc;
/// The logging target.
const LOG_TARGET: &str = "cumulus-collator";

/// What the speculative-messaging node side supplies for a collation: the blocks' consumption
/// records, in bundle order, and the lifts binding them to committed source roots.
#[derive(Debug, Default)]
pub struct SpecMsgInputs {
	/// One record per block, in bundle order.
	pub records: Vec<ConsumptionRecord>,
	/// The lifts the PoV carries; empty when the blocks consumed nothing.
	pub lifts: LiftsBySource,
}

/// Supplies consumption and proofs for the relay fork selected by the collator.
#[async_trait::async_trait]
pub trait SpecMsgProvider<Block: BlockT>: Send + Sync {
	/// Plan new consumption at the selected relay parent.
	async fn inherent_data(
		&self,
		parent: Block::Hash,
		relay_parent: RelayHash,
	) -> MessagingInherentData;

	/// Bind sealed consumption at this submission's relay context.
	async fn assemble(
		&self,
		blocks: &[Block],
		relay_parent: RelayHash,
	) -> Result<SpecMsgInputs, String>;
}

/// Utility functions generally applicable to writing collators for Cumulus.
#[async_trait::async_trait]
pub trait ServiceInterface<Block: BlockT> {
	/// The messaging provider, when the node runs speculative messaging.
	fn spec_msg(&self) -> Option<&dyn SpecMsgProvider<Block>> {
		None
	}

	/// Checks the status of the given block hash in the Parachain.
	///
	/// Returns `true` if the block could be found and is good to be build on.
	fn check_block_status(&self, hash: Block::Hash, header: &Block::Header) -> bool;

	/// Build a full [`Collation`] from a given [`ParachainCandidate`]. This requires
	/// that the underlying block has been fully imported into the underlying client,
	/// as implementations will fetch underlying runtime API data.
	///
	/// `scheduling_proof` is `Some` for V3 candidates (produces [`ParachainBlockData::V2`])
	/// and `None` for legacy candidates (produces [`ParachainBlockData::V1`]).
	///
	/// This also returns the unencoded parachain block data, in case that is desired.
	async fn build_collation(
		&self,
		relay_parent: RelayHash,
		parent_header: &Block::Header,
		block_hash: Block::Hash,
		candidate: ParachainCandidate<Block>,
		scheduling_proof: Option<SchedulingProof>,
	) -> Option<(Collation, ParachainBlockData<Block>)>;

	/// Build a multi-block collation.
	///
	/// Does the same as [`Self::build_collation`], but includes multiple blocks into one collation.
	/// The given `parent_header` should be the header from the parent of the first block.
	///
	/// `scheduling_proof` is `Some` for V3 candidates (produces [`ParachainBlockData::V2`])
	/// and `None` for legacy candidates (produces [`ParachainBlockData::V1`]).
	async fn build_multi_block_collation(
		&self,
		relay_parent: RelayHash,
		parent_header: &Block::Header,
		blocks: Vec<Block>,
		proof: StorageProof,
		scheduling_proof: Option<SchedulingProof>,
	) -> Option<(Collation, ParachainBlockData<Block>)>;

	/// Directly announce a block on the network.
	fn announce_block(&self, block_hash: Block::Hash, data: Option<Vec<u8>>);
}

/// The [`CollatorService`] provides common utilities for parachain consensus and authoring.
///
/// This includes logic for checking the block status of arbitrary parachain headers
/// gathered from the relay chain state, creating full [`Collation`]s to be shared with validators,
/// and distributing new parachain blocks along the network.
pub struct CollatorService<Block: BlockT, BS, RA> {
	block_status: Arc<BS>,
	announce_block: Arc<dyn Fn(Block::Hash, Option<Vec<u8>>) + Send + Sync>,
	runtime_api: Arc<RA>,
	spec_msg: Option<Arc<dyn SpecMsgProvider<Block>>>,
}

impl<Block: BlockT, BS, RA> Clone for CollatorService<Block, BS, RA> {
	fn clone(&self) -> Self {
		Self {
			block_status: self.block_status.clone(),
			announce_block: self.announce_block.clone(),
			runtime_api: self.runtime_api.clone(),
			spec_msg: self.spec_msg.clone(),
		}
	}
}

impl<Block, BS, RA> CollatorService<Block, BS, RA>
where
	Block: BlockT,
	BS: BlockBackend<Block>,
	RA: ProvideRuntimeApi<Block>,
	RA::Api: CollectCollationInfo<Block>,
{
	/// Create a new instance.
	pub fn new(
		block_status: Arc<BS>,
		announce_block: Arc<dyn Fn(Block::Hash, Option<Vec<u8>>) + Send + Sync>,
		runtime_api: Arc<RA>,
	) -> Self {
		Self { block_status, announce_block, runtime_api, spec_msg: None }
	}

	/// Supply speculative-messaging records and lifts to every collation. Only nodes that run
	/// speculative messaging need this.
	pub fn with_spec_msg(mut self, provider: Arc<dyn SpecMsgProvider<Block>>) -> Self {
		self.spec_msg = Some(provider);
		self
	}

	/// Checks the status of the given block hash in the Parachain.
	///
	/// Returns `true` if the block could be found and is good to be build on.
	pub fn check_block_status(&self, hash: Block::Hash, header: &Block::Header) -> bool {
		match self.block_status.block_status(hash) {
			Ok(BlockStatus::Queued) => {
				tracing::debug!(
					target: LOG_TARGET,
					block_hash = ?hash,
					"Skipping candidate production, because block is still queued for import.",
				);
				false
			},
			Ok(BlockStatus::InChainWithState) => true,
			Ok(BlockStatus::InChainPruned) => {
				tracing::error!(
					target: LOG_TARGET,
					"Skipping candidate production, because block `{:?}` is already pruned!",
					hash,
				);
				false
			},
			Ok(BlockStatus::KnownBad) => {
				tracing::error!(
					target: LOG_TARGET,
					block_hash = ?hash,
					"Block is tagged as known bad and is included in the relay chain! Skipping candidate production!",
				);
				false
			},
			Ok(BlockStatus::Unknown) => {
				if header.number().is_zero() {
					tracing::error!(
						target: LOG_TARGET,
						block_hash = ?hash,
						"Could not find the header of the genesis block in the database!",
					);
				} else {
					tracing::debug!(
						target: LOG_TARGET,
						block_hash = ?hash,
						"Skipping candidate production, because block is unknown.",
					);
				}
				false
			},
			Err(e) => {
				tracing::error!(
					target: LOG_TARGET,
					block_hash = ?hash,
					error = ?e,
					"Failed to get block status.",
				);
				false
			},
		}
	}

	/// Fetch the collation info from the runtime.
	///
	/// Returns `Ok(Some((CollationInfo, ApiVersion)))` on success, `Err(_)` on error or `Ok(None)`
	/// if the runtime api isn't implemented by the runtime. `ApiVersion` being the version of the
	/// [`CollectCollationInfo`] runtime api.
	pub fn fetch_collation_info(
		&self,
		block_hash: Block::Hash,
		header: &Block::Header,
	) -> Result<Option<(CollationInfo, u32)>, sp_api::ApiError> {
		let runtime_api = self.runtime_api.runtime_api();

		let api_version =
			match runtime_api.api_version::<dyn CollectCollationInfo<Block>>(block_hash)? {
				Some(version) => version,
				None => {
					tracing::error!(
						target: LOG_TARGET,
						"Could not fetch `CollectCollationInfo` runtime api version."
					);
					return Ok(None);
				},
			};

		let collation_info = if api_version < 2 {
			#[allow(deprecated)]
			runtime_api
				.collect_collation_info_before_version_2(block_hash)?
				.into_latest(header.encode().into())
		} else {
			runtime_api.collect_collation_info(block_hash, header)?
		};

		Ok(Some((collation_info, api_version)))
	}

	/// Build a full [`Collation`] from a given [`ParachainCandidate`]. This requires
	/// that the underlying block has been fully imported into the underlying client,
	/// as it fetches underlying runtime API data.
	///
	/// This also returns the unencoded parachain block data, in case that is desired.
	fn build_multi_block_collation(
		&self,
		parent_header: &Block::Header,
		blocks: Vec<Block>,
		proof: StorageProof,
		spec_msg_inputs: SpecMsgInputs,
		scheduling_proof: Option<SchedulingProof>,
	) -> Option<(Collation, ParachainBlockData<Block>)> {
		let compact_proof =
			match proof.into_compact_proof::<HashingFor<Block>>(*parent_header.state_root()) {
				Ok(proof) => proof,
				Err(e) => {
					tracing::error!(target: "cumulus-collator", "Failed to compact proof: {:?}", e);
					return None;
				},
			};

		// We are always using the `api_version` of the parent block. The `api_version` can only
		// change with a runtime upgrade and this is when we want to observe the old
		// `api_version`. Because this old `api_version` is the one used to validate this
		// block. Otherwise, we already assume the `api_version` is higher than what the relay
		// chain will use and this will lead to validation errors.
		let api_version = self
			.runtime_api
			.runtime_api()
			.api_version::<dyn CollectCollationInfo<Block>>(parent_header.hash())
			.ok()
			.flatten()?;
		let mut upward_messages = Vec::new();
		let mut upward_message_signals = Vec::<Vec<u8>>::with_capacity(4);
		let mut horizontal_messages = Vec::new();
		let mut new_validation_code = None;
		let mut processed_downward_messages = 0;
		let mut hrmp_watermark = None;
		let mut head_data = None;

		for block in &blocks {
			// Create the parachain block data for the validators.
			let (collation_info, _api_version) = self
				.fetch_collation_info(block.hash(), block.header())
				.map_err(|e| {
					tracing::error!(
						target: LOG_TARGET,
						error = ?e,
						"Failed to collect collation info.",
					)
				})
				.ok()
				.flatten()?;

			let (messages, signals) = split_at_separator(collation_info.upward_messages);

			upward_messages.extend(messages);
			upward_message_signals.extend(signals);
			horizontal_messages.extend(collation_info.horizontal_messages);

			if let Some(new_code) = collation_info.new_validation_code {
				if new_validation_code.replace(new_code).is_some() {
					tracing::warn!(
						target: LOG_TARGET,
						block = ?block.hash(),
						"Overwriting validation code from an earlier block in the bundle.",
					);
				}
			}
			processed_downward_messages += collation_info.processed_downward_messages;
			hrmp_watermark = Some(collation_info.hrmp_watermark);
			head_data = Some(collation_info.head_data);
		}

		// Sort by recipient as required by the relay chain rules.
		horizontal_messages.sort_by(|a, b| a.recipient.cmp(&b.recipient));

		let signed = scheduling_proof
			.as_ref()
			.and_then(|proof| proof.signed_scheduling_info.as_ref());
		let provides = bundle_provides(blocks.iter().map(|block| block.header().digest()))
			.map_err(|error| tracing::error!(target: LOG_TARGET, %error, "Invalid SPMS digest."))
			.ok()?;

		let tail = ump_signal_tail(
			&upward_message_signals,
			signed,
			provides,
			&spec_msg_inputs.records,
			Some(&spec_msg_inputs.lifts),
		)
		.map_err(|error| tracing::error!(target: LOG_TARGET, %error, "Invalid UMP signals."))
		.ok()?;
		let consuming = spec_msg_inputs.records.iter().filter(|r| !r.entries.is_empty()).count();
		if consuming > 0 {
			tracing::debug!(
				target: LOG_TARGET,
				consuming,
				signals = tail.len(),
				"Collation carries a `Requires` over the consumption of {consuming} blocks.",
			);
		}
		upward_messages.extend(tail);

		// Lifts ride in the PoV, which needs the V3 format; without them, keep the older ones.
		let block_data = if spec_msg_inputs.lifts.is_empty() {
			ParachainBlockData::<Block>::new(blocks, compact_proof, scheduling_proof)
		} else {
			ParachainBlockData::<Block>::new_with_lifts(
				blocks,
				compact_proof,
				scheduling_proof,
				spec_msg_inputs.lifts,
			)
		};

		let pov = polkadot_node_primitives::maybe_compress_pov(PoV {
			block_data: BlockData(if api_version >= 3 {
				block_data.encode()
			} else {
				let block_data = block_data.as_v0();

				if block_data.is_none() {
					tracing::error!(
						target: LOG_TARGET,
						"Trying to submit a collation with multiple blocks is not supported by the current runtime."
					);
				}

				block_data?.encode()
			}),
		});

		let upward_messages = upward_messages
			.try_into()
			.map_err(|e| {
				tracing::error!(
					target: LOG_TARGET,
					error = ?e,
					"Number of upward messages should not be greater than `MAX_UPWARD_MESSAGE_NUM`",
				)
			})
			.ok()?;
		let horizontal_messages = horizontal_messages
			.try_into()
			.map_err(|e| {
				tracing::error!(
					target: LOG_TARGET,
					error = ?e,
					"Number of horizontal messages should not be greater than `MAX_HORIZONTAL_MESSAGE_NUM`",
				)
			})
			.ok()?;

		let collation = Collation {
			upward_messages,
			new_validation_code,
			processed_downward_messages,
			horizontal_messages,
			// If these are `None`, there was no block.
			hrmp_watermark: hrmp_watermark?,
			head_data: head_data?,
			proof_of_validity: MaybeCompressedPoV::Compressed(pov),
		};

		Some((collation, block_data))
	}
}

#[async_trait::async_trait]
impl<Block, BS, RA> ServiceInterface<Block> for CollatorService<Block, BS, RA>
where
	Block: BlockT,
	BS: BlockBackend<Block> + Send + Sync,
	RA: ProvideRuntimeApi<Block> + Send + Sync,
	RA::Api: CollectCollationInfo<Block>,
{
	fn spec_msg(&self) -> Option<&dyn SpecMsgProvider<Block>> {
		self.spec_msg.as_deref()
	}

	fn check_block_status(&self, hash: Block::Hash, header: &Block::Header) -> bool {
		CollatorService::check_block_status(self, hash, header)
	}

	async fn build_collation(
		&self,
		relay_parent: RelayHash,
		parent_header: &Block::Header,
		_: Block::Hash,
		candidate: ParachainCandidate<Block>,
		scheduling_proof: Option<SchedulingProof>,
	) -> Option<(Collation, ParachainBlockData<Block>)> {
		ServiceInterface::build_multi_block_collation(
			self,
			relay_parent,
			parent_header,
			vec![candidate.block],
			candidate.proof,
			scheduling_proof,
		)
		.await
	}

	fn announce_block(&self, block_hash: Block::Hash, data: Option<Vec<u8>>) {
		(self.announce_block)(block_hash, data)
	}

	async fn build_multi_block_collation(
		&self,
		relay_parent: RelayHash,
		parent_header: &<Block as BlockT>::Header,
		blocks: Vec<Block>,
		proof: StorageProof,
		scheduling_proof: Option<SchedulingProof>,
	) -> Option<(Collation, ParachainBlockData<Block>)> {
		// On resubmission the sealed block keeps its relay parent, but the new attempt
		// selects its own parent at the configured relay-parent offset.
		let at = scheduling_proof
			.as_ref()
			.map_or(relay_parent, |proof| proof.internal_scheduling_parent_header.hash());
		// Skip a collation whose sealed consumption the PVF could not verify.
		let inputs = match self.spec_msg() {
			Some(provider) => provider
				.assemble(&blocks, at)
				.await
				.map_err(|error| {
					tracing::warn!(
						target: LOG_TARGET, %error, ?at,
						"Failed to assemble speculative-messaging lifts."
					);
				})
				.ok()?,
			None => SpecMsgInputs::default(),
		};
		CollatorService::build_multi_block_collation(
			self,
			parent_header,
			blocks,
			proof,
			inputs,
			scheduling_proof,
		)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use cumulus_primitives_core::signals::SignalError;
	use cumulus_test_client::{
		runtime::{Block, PARACHAIN_ID},
		BuildBlockBuilder, ClientBlockImportExt, DefaultTestClientBuilderExt, TestClientBuilder,
		TestClientBuilderExt,
	};
	use cumulus_test_relay_sproof_builder::RelayStateSproofBuilder;
	use futures::executor::block_on;
	use parking_lot::Mutex;
	use polkadot_primitives::{
		Hash, Header as RelayHeader, Id as ParaId, RequiresSet, StreamsRoot, UMPSignal,
	};
	use sp_consensus::BlockOrigin;

	/// A block that consumed `n` messages of one channel stream from source 2000, and the identity
	/// lift binding them to the source's committed `StreamsRoot`.
	fn consumed(n: u64) -> (SpecMsgInputs, StreamsRoot) {
		use cumulus_primitives_spec_messaging::{
			streams_root::{gen_stream_proof, streams_root},
			Interval, MmrExtensionProof, MmrFrontier, MmrRoot, RequiresLift, StreamId,
		};
		use std::collections::BTreeMap;

		let source = ParaId::from(2000u32);
		let stream = StreamId::Channel { recipient: ParaId::from(1000u32), domain: 0, num: 0 };
		let mut frontier = MmrFrontier::new();
		for i in 0..n {
			frontier.append(Hash::from_low_u64_be(i + 1));
		}
		let entries = BTreeMap::from([(stream, frontier.root().0)]);
		let committed = streams_root(&entries).unwrap();
		let (_, tree_proof) = gen_stream_proof(&entries, stream).unwrap();
		let record = ConsumptionRecord {
			entries: BTreeMap::from([(
				source,
				vec![(stream, Interval { start: MmrRoot(Hash::zero()), end: frontier.clone() })],
			)]),
		};
		let lift = RequiresLift {
			advances: Vec::new(),
			extension: MmrExtensionProof::identity(&frontier),
			tree_proof,
		};
		let lifts = LiftsBySource::try_from(BTreeMap::from([(source, vec![lift])])).unwrap();
		(SpecMsgInputs { records: vec![record], lifts }, committed)
	}

	#[test]
	fn a_consuming_collation_appends_requires() {
		let (inputs, committed) = consumed(5);
		let tail = ump_signal_tail(&[], None, None, &inputs.records, Some(&inputs.lifts)).unwrap();
		let requires = RequiresSet::try_from_iter([(ParaId::from(2000u32), committed)]).unwrap();
		assert_eq!(tail.last(), Some(&UMPSignal::Requires(requires).encode()));
	}

	#[test]
	fn records_without_lifts_fail_requires_synthesis() {
		let (inputs, _) = consumed(1);
		assert!(matches!(
			ump_signal_tail(&[], None, None, &inputs.records, Some(&LiftsBySource::default())),
			Err(SignalError::RequiresSynthesis(_))
		));
	}

	/// Records the relay block of each [`SpecMsgProvider::assemble`] call.
	#[derive(Default)]
	struct Recorder {
		at: Mutex<Vec<RelayHash>>,
		fail: bool,
	}

	#[async_trait::async_trait]
	impl SpecMsgProvider<Block> for Recorder {
		async fn inherent_data(&self, _: Hash, _: RelayHash) -> MessagingInherentData {
			unreachable!("the block is already built")
		}
		async fn assemble(&self, _: &[Block], at: RelayHash) -> Result<SpecMsgInputs, String> {
			self.at.lock().push(at);
			if self.fail {
				return Err("no lift".into());
			}
			Ok(SpecMsgInputs::default())
		}
	}

	#[test]
	fn a_collation_binds_consumption_at_its_relay_context_or_is_skipped() {
		let client = Arc::new(TestClientBuilder::new().build());
		let parent = client.header(client.chain_info().genesis_hash).unwrap().unwrap();
		let relay_state = RelayStateSproofBuilder {
			para_id: PARACHAIN_ID.into(),
			included_para_head: Some(parent.encode().into()),
			..Default::default()
		};
		let builder = client
			.init_block_builder_builder()
			.with_relay_sproof_builder(relay_state)
			.build();
		let block = builder.block_builder.build().unwrap().block;
		let proof = builder.proof_recorder.drain_storage_proof();
		block_on(client.import(BlockOrigin::Own, block.clone())).unwrap();

		let relay_parent = RelayHash::repeat_byte(1);
		let scheduling_parent = RelayHeader::new(
			7,
			Default::default(),
			Default::default(),
			Default::default(),
			Default::default(),
		);
		let v3 = SchedulingProof {
			header_chain: Vec::new(),
			internal_scheduling_parent_header: scheduling_parent.clone(),
			signed_scheduling_info: None,
		};
		for (scheduling_proof, at) in [(None, relay_parent), (Some(v3), scheduling_parent.hash())] {
			for fail in [false, true] {
				let provider = Arc::new(Recorder { fail, ..Default::default() });
				let service =
					CollatorService::new(client.clone(), Arc::new(|_, _| ()), client.clone())
						.with_spec_msg(provider.clone());
				let collation = block_on(ServiceInterface::build_multi_block_collation(
					&service,
					relay_parent,
					&parent,
					vec![block.clone()],
					proof.clone(),
					scheduling_proof.clone(),
				));
				assert_eq!(collation.is_none(), fail);
				assert_eq!(*provider.at.lock(), [at]);
			}
		}
	}
}
