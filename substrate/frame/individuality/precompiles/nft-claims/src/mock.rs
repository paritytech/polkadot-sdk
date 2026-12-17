// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Individuality.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

pub use super::*;

use frame_support::{
	derive_impl, ensure, parameter_types,
	traits::{
		fungible::HoldConsideration, ConstU16, ConstU32, ConstU64, ConstU8, LinearStoragePrice,
	},
};
use frame_system::{
	offchain::{CreateAuthorizedTransaction, CreateTransaction, CreateTransactionBase},
	AuthorizeCall,
};
use indiv_pallet_nft_claims::{CollectionSelector, Selection, SelectionError};
use indiv_precompile_scarcity::{ScarcityCollection, ScarcityFactory};
use indiv_precompile_support::test_helpers::{
	map_account as map_account_shared, precompile_address,
};
use indiv_support::{credit_trees::NftClaimCredit, identity::AccountOrPerson};
use sp_runtime::{testing::UintAuthorityId, traits::Identity, AccountId32, BuildStorage, Weight};
use xcm::latest::{Junction::Parachain, Location};

pub use indiv_precompile_support::test_helpers::{id_to_account, MockNow, MockUnixTime};

/// The nft-claims pallet submits authorized calls from its offchain worker. Its `Config` therefore
/// needs a runtime that builds such a transaction, which a `MockBlock` does not.
pub type TransactionExtension = AuthorizeCall<Test>;
pub type Header = sp_runtime::generic::Header<u64, sp_runtime::traits::BlakeTwo256>;
pub type Block = sp_runtime::generic::Block<Header, Extrinsic>;
pub type Extrinsic = sp_runtime::generic::UncheckedExtrinsic<
	AccountId32,
	RuntimeCall,
	UintAuthorityId,
	TransactionExtension,
>;

/// Fixed address index of the minter-registration precompile in this mock.
pub const MINTER_INDEX: u16 = 0x0522;
/// Address prefix of the per-collection Scarcity precompile in this mock.
pub const COLLECTION_PREFIX: u16 = 0x0520;
/// Fixed address index of the Scarcity factory precompile in this mock.
pub const FACTORY_INDEX: u16 = 0x0521;

frame_support::construct_runtime!(
	pub enum Test
	{
		System: frame_system,
		Balances: pallet_balances,
		Scarcity: indiv_pallet_scarcity,
		NftClaims: indiv_pallet_nft_claims,
		Revive: pallet_revive,
	}
);

#[derive_impl(frame_system::config_preludes::TestDefaultConfig)]
impl frame_system::Config for Test {
	type Block = Block;
	type AccountId = AccountId32;
	type Lookup = sp_runtime::traits::IdentityLookup<Self::AccountId>;
	type AccountData = pallet_balances::AccountData<u64>;
	// These tests register minters and mint nothing, so no purse key needs auto-mapping and the
	// account hooks the runtime wires for that are left off.
}

impl<LocalCall> CreateTransactionBase<LocalCall> for Test
where
	RuntimeCall: From<LocalCall>,
{
	type Extrinsic = Extrinsic;
	type RuntimeCall = RuntimeCall;
}

impl<LocalCall> CreateTransaction<LocalCall> for Test
where
	RuntimeCall: From<LocalCall>,
{
	type Extension = TransactionExtension;

	fn create_transaction(
		call: <Self as CreateTransactionBase<LocalCall>>::RuntimeCall,
		extension: Self::Extension,
	) -> Self::Extrinsic {
		Extrinsic::new_transaction(call, extension)
	}
}

impl<LocalCall> CreateAuthorizedTransaction<LocalCall> for Test
where
	RuntimeCall: From<LocalCall>,
{
	fn create_extension() -> Self::Extension {
		AuthorizeCall::new()
	}
}

#[derive_impl(pallet_balances::config_preludes::TestDefaultConfig)]
impl pallet_balances::Config for Test {
	type AccountStore = System;
}

parameter_types! {
	pub MockGameChainLocation: Location = Location::new(1, [Parachain(1000)]);
	pub const ScarcityHoldReason: RuntimeHoldReason =
		RuntimeHoldReason::Scarcity(indiv_pallet_scarcity::HoldReason::StorageDeposit);
}

type StoragePrice = LinearStoragePrice<ConstU64<1>, ConstU64<1>, u64>;
type Consideration = HoldConsideration<AccountId32, Balances, ScarcityHoldReason, Identity, u64>;

impl indiv_pallet_scarcity::Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type WeightInfo = ();
	type UnixTime = MockUnixTime;
	type Balance = u64;
	type Consideration = Consideration;
	type CollectionDeposit = StoragePrice;
	type ItemDeposit = StoragePrice;
	type InstanceDeposit = StoragePrice;
	type MetadataDeposit = StoragePrice;
	type MaxKeyLen = ConstU32<32>;
	type MaxValueLen = ConstU32<256>;
	type MaxCollectionMetadata = ConstU32<16>;
	type MaxItemMetadata = ConstU32<16>;
	type MaxInstanceMetadata = ConstU32<3>;
	type LockPeriod = ConstU64<60>;
	type MaxTransferPriority = ConstU64<1_000_000>;
	type MaximumMoves = ConstU16<16>;
	type MaxPledgeDuration = ConstU64<3_600>;
	type OnCollectionDeleted = indiv_pallet_nft_claims::ClearCollectionMinter<Test>;
	type OnCollectionOwnerChanged = indiv_pallet_nft_claims::ClearCollectionMinter<Test>;
	// The runtime maps a mint's destination here. These tests cover the registration surface
	// and mint nothing, so the hook would never run.
	type OnPurseOccupied = ();
	// These tests store no metadata, so the runtime's ERC-721 policy would never be consulted.
	type MetadataPolicy = ();
	type ContractAccounts = ();
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = ();
}

parameter_types! {
	/// Whether the mock selector accepts a contract selection as deployed code. Stands in for
	/// the runtime adapter's code check, which this mock cannot perform without deploying
	/// real contracts.
	pub storage MinterContractValid: bool = true;
}

/// Stands in for the runtime's contract adapter. Registration only calls `validate`;
/// claims are outside this crate's surface, so `select` is never asked.
pub struct MockSelector;
impl CollectionSelector<AccountId32> for MockSelector {
	fn max_weight(_collection: CollectionId) -> Weight {
		Weight::from_parts(1_000_000, 5_000)
	}

	fn contract_max_weight() -> Weight {
		Weight::from_parts(1_000_000, 5_000)
	}

	fn validate(_contract: H160) -> Result<(), DispatchError> {
		ensure!(
			MinterContractValid::get(),
			indiv_pallet_nft_claims::Error::<Test>::MinterNotAContract
		);
		Ok(())
	}

	fn select(
		_owner: AccountId32,
		_contract: H160,
		_collection: CollectionId,
		_credit: NftClaimCredit,
	) -> Result<Selection, SelectionError> {
		Err(SelectionError {
			error: DispatchError::Other("no claims are dispatched in this mock"),
			weight_consumed: Weight::zero(),
		})
	}
}

#[cfg(feature = "runtime-benchmarks")]
pub struct MockBenchmarkHelper;
#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_nft_claims::BenchmarkHelper<AccountId32> for MockBenchmarkHelper {
	fn prepare_collection(
		owner: &AccountId32,
		collection: CollectionId,
		item: indiv_pallet_scarcity::ItemIndex,
	) {
		map_account(owner);
		while indiv_pallet_scarcity::NextCollectionId::<Test>::get() <= collection {
			indiv_pallet_scarcity::Pallet::<Test>::do_create_collection(owner.clone())
				.expect("collection is created; qed");
		}
		while indiv_pallet_scarcity::Collections::<Test>::get(collection)
			.expect("the collection was just created; qed")
			.next_item_index <=
			item
		{
			indiv_pallet_scarcity::Pallet::<Test>::do_define_item(
				owner.clone(),
				collection,
				indiv_pallet_scarcity::Transferability::Transferable,
				Vec::new(),
			)
			.expect("item is defined; qed");
		}
	}

	fn prepare_contract(_owner: &AccountId32) -> H160 {
		H160::repeat_byte(1)
	}

	fn set_unix_time(secs: u64) {
		MockNow::set(secs);
	}

	fn open_game_chain_channel(_max_message_size: u32) {
		// Nothing in this crate removes a tree, so the pallet sends no deletion message.
	}
}

impl indiv_pallet_nft_claims::Config for Test {
	type WeightInfo = ();
	// Tree delivery and claims are outside this crate's surface, so their origins never
	// resolve in this mock.
	type EnsureGameChainOrigin = frame_system::EnsureNever<()>;
	type MaxTreesPerMessage = ConstU32<4>;
	type EnsureClaimant = frame_system::EnsureNever<AccountOrPerson<AccountId32>>;
	type Nfts = Scarcity;
	type CollectionSelector = MockSelector;
	type MaxProofNodes = ConstU32<16>;
	// No tree reaches this mock, so the bitmap this sizes is never written.
	type MaxCreditsPerTree = ConstU32<12>;
	type UnixTime = MockUnixTime;
	type TreeTtl = ConstU64<{ 30 * 24 * 60 * 60 }>;
	type MaxQueuedTreeDeletions = ConstU32<8>;
	type MaxTreeDeletionsPerMessage = ConstU32<4>;
	// Nothing in this crate removes a tree, so the pallet sends no deletion.
	type XcmRouter = ();
	type GameChainLocation = MockGameChainLocation;
	type GameChainPalletIndex = ConstU8<42>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = MockBenchmarkHelper;
}

#[derive_impl(pallet_revive::config_preludes::TestDefaultConfig)]
impl pallet_revive::Config for Test {
	type AddressMapper = pallet_revive::AccountId32Mapper<Self>;
	type Balance = u64;
	type Currency = Balances;
	type Precompiles = (
		NftClaimsMinter<Self, MINTER_INDEX>,
		ScarcityCollection<Self, COLLECTION_PREFIX>,
		ScarcityFactory<Self, FACTORY_INDEX>,
	);
	type UploadOrigin = frame_system::EnsureSigned<AccountId32>;
	type InstantiateOrigin = frame_system::EnsureSigned<AccountId32>;
}

/// The minter-registration precompile's fixed address.
pub fn minter_address() -> H160 {
	precompile_address::<NftClaimsMinter<Test, MINTER_INDEX>>()
}

/// The Scarcity factory precompile's fixed address.
pub fn factory_address() -> H160 {
	precompile_address::<ScarcityFactory<Test, FACTORY_INDEX>>()
}

/// Fund `account` and register its H160-to-AccountId32 mapping with `pallet-revive`.
pub fn map_account(account: &AccountId32) {
	map_account_shared::<Test>(account)
}

pub fn new_test_ext() -> sp_io::TestExternalities {
	let t = RuntimeGenesisConfig {
		system: Default::default(),
		balances: Default::default(),
		revive: Default::default(),
	}
	.build_storage()
	.unwrap();

	let mut ext: sp_io::TestExternalities = t.into();
	ext.execute_with(|| {
		System::set_block_number(1);
		MockNow::set(1_700_000_000);
	});
	ext
}
