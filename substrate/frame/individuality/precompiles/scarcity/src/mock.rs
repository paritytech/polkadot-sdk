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
	derive_impl, parameter_types,
	traits::{fungible::HoldConsideration, ConstU16, ConstU32, ConstU64, LinearStoragePrice},
};
use indiv_precompile_support::test_helpers::{
	map_account as map_account_shared, precompile_address,
};
use sp_runtime::{traits::Identity, AccountId32, BuildStorage};

pub use indiv_precompile_support::test_helpers::{
	id_to_account, MockNow, MockReviveTime, MockUnixTime,
};

type Block = frame_system::mocking::MockBlock<Test>;

/// Address prefix of the per-collection precompile in this mock.
pub const COLLECTION_PREFIX: u16 = 0x0520;
/// Fixed address index of the factory precompile in this mock.
pub const FACTORY_INDEX: u16 = 0x0521;

frame_support::construct_runtime!(
	pub enum Test
	{
		System: frame_system,
		Balances: pallet_balances,
		Scarcity: indiv_pallet_scarcity,
		Revive: pallet_revive,
	}
);

#[derive_impl(frame_system::config_preludes::TestDefaultConfig)]
impl frame_system::Config for Test {
	type Block = Block;
	type AccountId = AccountId32;
	type Lookup = sp_runtime::traits::IdentityLookup<Self::AccountId>;
	type AccountData = pallet_balances::AccountData<u64>;
	// Mirrors the runtime, so tests see the address semantics production has.
	type OnNewAccount = pallet_revive::AutoMapper<Test>;
	type OnKilledAccount = pallet_revive::AutoMapper<Test>;
}

#[derive_impl(pallet_balances::config_preludes::TestDefaultConfig)]
impl pallet_balances::Config for Test {
	type AccountStore = System;
}

parameter_types! {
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
	// Nothing in this mock keys state by a collection or its owner, so neither deletion nor a
	// handover needs a cleanup hook.
	type OnCollectionDeleted = ();
	type OnCollectionOwnerChanged = ();
	// Mirrors the runtime: a mint makes its purse key addressable to the contract environment.
	type OnPurseOccupied = crate::MapPurseKey<Test>;
	type MetadataPolicy = crate::Erc721MetadataPolicy<Test>;
	type ContractAccounts = crate::ReviveContracts<Test>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = ();
}

#[derive_impl(pallet_revive::config_preludes::TestDefaultConfig)]
impl pallet_revive::Config for Test {
	type AddressMapper = pallet_revive::AccountId32Mapper<Self>;
	type AutoMap = frame_support::traits::ConstBool<true>;
	type Balance = u64;
	type Currency = Balances;
	type Precompiles =
		(ScarcityCollection<Self, COLLECTION_PREFIX>, ScarcityFactory<Self, FACTORY_INDEX>);
	type UploadOrigin = frame_system::EnsureSigned<AccountId32>;
	type InstantiateOrigin = frame_system::EnsureSigned<AccountId32>;
	type Time = MockReviveTime;
}

/// The per-collection precompile address of `collection` under [`COLLECTION_PREFIX`].
pub fn collection_address(collection: CollectionId) -> H160 {
	let mut address = precompile_address::<ScarcityCollection<Test, COLLECTION_PREFIX>>().0;
	address[0..4].copy_from_slice(&collection.to_be_bytes());
	H160(address)
}

/// The factory precompile's fixed address under [`FACTORY_INDEX`].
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
