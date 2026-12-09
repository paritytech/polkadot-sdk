// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// 	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Checks that the [block building limits](cumulus_client_service::block_building_limits) leave
//! enough of the runtime's stack unused for `validate_block`.
//!
//! [`assert_stack_margin`] builds the block with the deepest nested call that the block building
//! limits allow and runs `validate_block` on it.
//!
//! Other limits, like the decoding depth of nested calls, can stop a block from getting deeper
//! before the stack runs out. Building and `validate_block` therefore both leave
//! [`BASELINE_STACK_RESERVE`] bytes of the stack unused, so that the stack runs out first. The
//! additional stack of `validate_block` does not depend on the size of the stack.

use codec::Encode;
use cumulus_client_service::block_building_limits;
use cumulus_primitives_core::{ParachainBlockData, PersistedValidationData, RelayParentOffsetApi};
use cumulus_primitives_parachain_inherent::{ParachainInherentData, INHERENT_IDENTIFIER};
use cumulus_test_relay_sproof_builder::RelayStateSproofBuilder;
use polkadot_parachain_primitives::primitives::{BlockData, HeadData, ValidationParams};
use sc_consensus_aura::{find_pre_digest, standalone::slot_author};
use sc_executor::{BlockBuildingLimits, WasmExecutor};
use sp_api::{ConstructRuntimeApi, ProofRecorder, ProvideRuntimeApi};
use sp_block_builder::BlockBuilder;
use sp_blockchain::HeaderBackend;
use sp_consensus_aura::{
	sr25519::{AuthorityId, AuthorityPair},
	AuraApi, Slot, AURA_ENGINE_ID,
};
use sp_core::{
	storage::well_known_keys,
	traits::{CallContext, CodeExecutor, RuntimeCode, WrappedRuntimeCode},
	H256,
};
use sp_crypto_hashing::blake2_256;
use sp_externalities::Extensions;
use sp_runtime::{
	generic,
	traits::{BlakeTwo256, Header as HeaderT},
	Digest, DigestItem, OpaqueExtrinsic,
};
use sp_trie::proof_size_extension::ProofSizeExt;
use substrate_test_client::{client, GenesisInit, Sr25519Keyring, Storage, TestClientBuilder};

type Header = generic::Header<u32, BlakeTwo256>;
type Block = generic::Block<Header, OpaqueExtrinsic>;
type HostFunctions = (
	sp_io::SubstrateHostFunctions,
	cumulus_primitives_proof_size_hostfunction::storage_proof_size::HostFunctions,
);
type Backend = substrate_test_client::Backend<Block>;
type Executor = client::LocalCallExecutor<Block, Backend, WasmExecutor<HostFunctions>>;
type Client<RuntimeApi> = client::Client<Backend, Executor, Block, RuntimeApi>;

/// Duration of a relay chain slot.
const RELAY_SLOT_DURATION_MILLIS: u64 = 6_000;

/// Relay chain slot at which the blocks are built.
const RELAY_SLOT: u64 = 1_000_000;

/// Maximum PoV size the blocks are built for.
const MAX_POV_SIZE: u32 = 10 * 1024 * 1024;

/// Bytes of the stack that building and `validate_block` leave unused, see the [crate]
/// documentation.
const BASELINE_STACK_RESERVE: u32 = 512 * 1024;

/// Depth up to which [`deepest`] searches for a depth that does not work.
const MAX_DEPTH: u32 = 1 << 20;

/// Asserts that `validate_block` accepts the deepest block that the block building limits allow,
/// see the [crate] documentation.
///
/// - `RuntimeApi`: the client side of the runtime APIs of `wasm`.
/// - `wasm`: the parachain runtime.
/// - `genesis_preset`: the genesis preset the blocks build on. Its Aura authorities have to be
///   well-known keys.
/// - `para_id`: the parachain id that `genesis_preset` sets.
/// - `extrinsics(depth, genesis_hash)`: returns the extrinsics of a block. Their stack usage has to
///   grow with `depth`. Signing them needs the `genesis_hash`.
pub fn assert_stack_margin<RuntimeApi>(
	wasm: &[u8],
	genesis_preset: &str,
	para_id: u32,
	extrinsics: impl Fn(u32, H256) -> Vec<OpaqueExtrinsic>,
) where
	RuntimeApi: ConstructRuntimeApi<Block, Client<RuntimeApi>> + Send + Sync + 'static,
	RuntimeApi::RuntimeApi:
		BlockBuilder<Block> + AuraApi<Block, AuthorityId> + RelayParentOffsetApi<Block>,
{
	let genesis = genesis_storage(wasm, genesis_preset);
	let limits = block_building_limits();
	let limited = TestParachain::new(
		genesis.clone(),
		para_id,
		BlockBuildingLimits {
			stack_reserve: limits.stack_reserve + BASELINE_STACK_RESERVE,
			..limits
		},
	);
	let baseline = TestParachain::new(
		genesis,
		para_id,
		BlockBuildingLimits { stack_reserve: BASELINE_STACK_RESERVE, ..limits },
	);
	let genesis_hash = limited.client.info().genesis_hash;
	let build = |parachain: &TestParachain<RuntimeApi>, depth| {
		parachain.build_block(extrinsics(depth, genesis_hash))
	};

	let depth = deepest(|depth| build(&limited, depth).is_some());
	println!("Deepest block that can be built: {depth}");

	assert!(
		build(&baseline, depth + 1).is_some(),
		"The stack reserve does not limit the depth, depth {} fails with the baseline reserve",
		depth + 1,
	);

	let block = build(&limited, depth).expect("`depth` can be built; qed");
	if let Err(error) = validate_block(wasm, BASELINE_STACK_RESERVE, block) {
		panic!("`validate_block` rejects the deepest block that can be built at depth {depth}: {error}");
	}
}

/// Returns the largest depth for which `works` returns `true`.
///
/// `works` has to return `true` for depth `0` and switch from `true` to `false` only once, at most
/// at [`MAX_DEPTH`]. Doubling the depth finds a depth that does not work, then a binary search
/// between it and the depth before finds the largest depth that works.
fn deepest(works: impl Fn(u32) -> bool) -> u32 {
	assert!(works(0), "Depth 0 has to work");

	let mut fails_at = 1;
	while works(fails_at) {
		assert!(fails_at < MAX_DEPTH, "Depth {MAX_DEPTH} has to fail");
		fails_at *= 2;
	}

	let mut works_at = fails_at / 2;
	while fails_at - works_at > 1 {
		let depth = works_at + (fails_at - works_at) / 2;
		if works(depth) {
			works_at = depth;
		} else {
			fails_at = depth;
		}
	}

	works_at
}

/// Returns the genesis state of `wasm` for `genesis_preset`.
fn genesis_storage(wasm: &[u8], genesis_preset: &str) -> Storage {
	let mut storage = sc_chain_spec::GenesisConfigBuilderRuntimeCaller::<HostFunctions>::new(wasm)
		.get_storage_for_named_preset(Some(&genesis_preset.into()))
		.expect("Builds the genesis state");
	storage.top.insert(well_known_keys::CODE.to_vec(), wasm.to_vec());
	storage
}

/// Genesis state of a [`TestParachain`].
#[derive(Default)]
struct Genesis(Storage);

impl GenesisInit for Genesis {
	fn genesis_storage(&self) -> Storage {
		self.0.clone()
	}
}

/// Block built on top of the genesis block.
struct BuiltBlock {
	data: ParachainBlockData<Block>,
	parent_head: HeadData,
	relay_parent_storage_root: H256,
}

/// Client of a parachain, which builds blocks on top of the genesis block.
struct TestParachain<RuntimeApi> {
	client: Client<RuntimeApi>,
	para_id: u32,
}

impl<RuntimeApi> TestParachain<RuntimeApi>
where
	RuntimeApi: ConstructRuntimeApi<Block, Client<RuntimeApi>> + Send + Sync + 'static,
	RuntimeApi::RuntimeApi:
		BlockBuilder<Block> + AuraApi<Block, AuthorityId> + RelayParentOffsetApi<Block>,
{
	fn new(genesis: Storage, para_id: u32, limits: BlockBuildingLimits) -> Self {
		let executor = WasmExecutor::<HostFunctions>::builder()
			.with_allow_missing_host_functions(true)
			.with_block_building_limits(limits)
			.build();

		let mut builder =
			TestClientBuilder::<Block, Executor, Backend, Genesis>::with_default_backend();
		*builder.genesis_init_mut() = Genesis(genesis);
		let client = builder.build_with_native_executor(executor).0;

		Self { client, para_id }
	}

	/// Builds a block with `extrinsics`, returns `None` if one of them fails.
	fn build_block(&self, extrinsics: Vec<OpaqueExtrinsic>) -> Option<BuiltBlock> {
		let parent = self.client.info().genesis_hash;
		let parent_header =
			self.client.header(parent).ok().flatten().expect("The genesis header exists");
		let parent_head = HeadData(parent_header.encode());
		let runtime_api = self.client.runtime_api();
		let slot_duration = runtime_api.slot_duration(parent).expect("Gets the slot duration");
		let relay_parent_offset =
			runtime_api.relay_parent_offset(parent).expect("Gets the relay parent offset");

		let timestamp = RELAY_SLOT * RELAY_SLOT_DURATION_MILLIS;
		let slot = Slot::from(timestamp / slot_duration.as_millis());

		let mut sproof_builder = RelayStateSproofBuilder::default();
		sproof_builder.para_id = self.para_id.into();
		sproof_builder.included_para_head = Some(parent_head.clone());
		sproof_builder.current_slot = RELAY_SLOT.into();
		let (relay_parent_storage_root, relay_chain_state, relay_parent_descendants) =
			sproof_builder.into_state_root_proof_and_descendants(relay_parent_offset.into());

		let proof_recorder = ProofRecorder::<Block>::default();
		let mut extensions = Extensions::default();
		extensions.register(ProofSizeExt::new(proof_recorder.clone()));

		let mut block_builder = sc_block_builder::BlockBuilderBuilder::new(&self.client)
			.on_parent_block(parent)
			.with_parent_block_number(0)
			.with_proof_recorder(Some(proof_recorder.clone()))
			.with_inherent_digests(Digest {
				logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, slot.encode())],
			})
			.with_extra_extensions(extensions)
			.build()
			.expect("Creates the block builder");

		let mut inherent_data = sp_inherents::InherentData::new();
		inherent_data
			.put_data(sp_timestamp::INHERENT_IDENTIFIER, &timestamp)
			.expect("Puts the timestamp");
		inherent_data
			.put_data(
				INHERENT_IDENTIFIER,
				&ParachainInherentData {
					validation_data: PersistedValidationData {
						parent_head: parent_head.clone(),
						relay_parent_number: 1,
						relay_parent_storage_root,
						max_pov_size: MAX_POV_SIZE,
					},
					relay_chain_state,
					downward_messages: Default::default(),
					horizontal_messages: Default::default(),
					relay_parent_descendants,
					collator_peer_id: None,
				},
			)
			.expect("Puts the parachain inherent data");

		block_builder
			.create_inherents(inherent_data)
			.expect("Creates the inherents")
			.into_iter()
			.for_each(|inherent| block_builder.push(inherent).expect("Pushes the inherent"));

		for extrinsic in extrinsics {
			block_builder.push(extrinsic).ok()?;
		}

		let block = block_builder.build().expect("Builds the block").block;
		let proof = proof_recorder
			.drain_storage_proof()
			.into_compact_proof::<BlakeTwo256>(*parent_header.state_root())
			.expect("Creates the compact proof");

		Some(BuiltBlock {
			data: ParachainBlockData::new(vec![self.seal(block)], proof, None),
			parent_head,
			relay_parent_storage_root,
		})
	}

	/// Seals `block` by the Aura author of its slot.
	fn seal(&self, mut block: Block) -> Block {
		let slot = find_pre_digest::<Block>(&block.header).expect("The block has a slot");
		let authorities = self
			.client
			.runtime_api()
			.authorities(*block.header.parent_hash())
			.expect("Gets the authorities");
		let author =
			slot_author::<AuthorityPair>(slot, &authorities).expect("The slot has an author");
		let signature = Sr25519Keyring::from_public(author.as_ref())
			.expect("The author is a well-known key")
			.sign(block.header.hash().as_ref());

		block.header.digest.push(DigestItem::Seal(AURA_ENGINE_ID, signature.encode()));
		block
	}
}

/// Runs `validate_block` of the parachain runtime `wasm` on `block`, leaving `stack_reserve` bytes
/// of the stack unused.
fn validate_block(wasm: &[u8], stack_reserve: u32, block: BuiltBlock) -> Result<(), String> {
	let executor = WasmExecutor::<HostFunctions>::builder()
		.with_allow_missing_host_functions(true)
		.with_block_building_limits(BlockBuildingLimits { stack_reserve, logical_stack_max: None })
		.build();
	let params = ValidationParams {
		block_data: BlockData(block.data.encode()),
		parent_head: block.parent_head,
		relay_parent_number: 1,
		relay_parent_storage_root: block.relay_parent_storage_root,
	};
	let runtime_code = RuntimeCode {
		code_fetcher: &WrappedRuntimeCode(wasm.into()),
		heap_pages: None,
		hash: blake2_256(wasm).to_vec(),
	};

	let mut ext = sp_io::TestExternalities::default();
	executor
		.call(
			&mut ext.ext(),
			&runtime_code,
			"validate_block",
			&params.encode(),
			// The block building context applies the stack reserve.
			CallContext::Onchain { import: false },
		)
		.0
		.map(drop)
		.map_err(|error| error.to_string())
}
