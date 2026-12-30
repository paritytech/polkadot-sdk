// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Substrate.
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

//! The mock runtime the game and the credits earned in it are both tested on.
//!
//! It is a source file rather than a crate: a pallet's unit tests and the runtime they run on have
//! to be compiled into the same crate, so `indiv-pallet-game` declares this module and
//! `indiv-pallet-nft-credits` includes the same file by path. What differs between the two is left
//! to the including module: the `construct_runtime!` pallet list, an `indiv_pallet_game` alias for
//! the crate the game pallet is in each case, and a `MockNftClaimCredits` type naming who owns the
//! credits. The credits mock adds its own pallet's [`Config`](indiv_pallet_game::Config) on top.
//!
//! Items unused by one of the two are kept rather than pruned, so the runtime stays one runtime.
#![allow(dead_code)]

use super::{
	indiv_pallet_game, Airdrop, AllPalletsWithSystem, Assets, AssetsHolder, Balances,
	ChunksManager, Game, Members, MockNftClaimCredits, OriginCaller, PalletInfo, People,
	RuntimeCall, RuntimeEvent, RuntimeFreezeReason, RuntimeGenesisConfig, RuntimeHoldReason,
	RuntimeOrigin, RuntimeTask, System, Test,
};

use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use frame_support::{
	assert_ok, derive_impl,
	dispatch::{DispatchClass, DispatchErrorWithPostInfo, GetDispatchInfo},
	pallet_prelude::{Get, ValidTransaction},
	parameter_types,
	storage::with_transaction,
	traits::{AsEnsureOriginWithArg, Everything, OriginTrait},
	PalletId,
};
use frame_system::{
	offchain::{CreateAuthorizedTransaction, CreateBare, CreateTransaction, CreateTransactionBase},
	EnsureRoot,
};
use indiv_pallet_game::*;
use indiv_pallet_people::Origin::PersonalAlias;
use indiv_pallet_score::AccountOrPerson;
use indiv_support::traits::{
	CommunicationIdentifier, Context, ContextualAlias, RevisedContextualAlias, RingExponent,
};
use scale_info::TypeInfo;
use sp_core::{ConstU32, ConstU64, ConstUint, H256};
use sp_runtime::{
	offchain::{
		testing::{PoolState, TestOffchainExt, TestTransactionPoolExt},
		OffchainDbExt, OffchainWorkerExt, TransactionPoolExt,
	},
	traits::{
		Applyable, BlakeTwo256, Checkable, DispatchInfoOf, IdentifyAccount, IdentityLookup,
		TransactionExtension as TransactionExtensionTrait, ValidateResult, Verify,
	},
	transaction_validity::{InvalidTransaction, TransactionSource, TransactionValidityError},
	AccountId32, BuildStorage, DispatchError, MultiSignature, Permill, TransactionOutcome, Weight,
};
use sp_statement_store::{runtime_api::StatementSource, Statement, StatementAllowance, Topic};
use std::{
	cell::RefCell,
	sync::{Arc, Mutex},
	time::Duration,
};
use verifiable::{mock::Mock, Alias, GenerateVerifiable};
use xcm::v5::Location;

pub(crate) const DEFAULT_IDENTIFIER_KEY: CommunicationIdentifier = [42u8; 65];

pub fn score_context() -> Context {
	indiv_pallet_score::Pallet::<Test>::score_context()
}

pub fn lite_people_auth_context() -> Context {
	indiv_pallet_people_lite::Pallet::<Test>::auth_context()
}

/// Convert a `u64` to an `AccountId32`.
pub fn id_to_account(id: u64) -> AccountId32 {
	let mut bytes = [0; 32];
	bytes[..8].copy_from_slice(&id.to_le_bytes());
	AccountId32::new(bytes)
}

/// Convert a `u64` to an `Alias`.
pub fn id_to_alias(id: u64) -> Alias {
	let mut bytes = [0; 32];
	bytes[..8].copy_from_slice(&id.to_le_bytes());
	bytes
}

/// A signature type that is always successful for a given account
#[derive(
	PartialEq,
	Eq,
	Clone,
	Encode,
	Decode,
	DecodeWithMemTracking,
	Debug,
	Hash,
	PartialOrd,
	Ord,
	MaxEncodedLen,
	TypeInfo,
)]
pub struct AccountAuthority(pub AccountId32);

impl IdentifyAccount for AccountAuthority {
	type AccountId = AccountId32;
	fn into_account(self) -> Self::AccountId {
		self.0
	}
}

impl Verify for AccountAuthority {
	type Signer = Self;

	fn verify<L: sp_runtime::traits::Lazy<[u8]>>(
		&self,
		_msg: L,
		signer: &<Self::Signer as IdentifyAccount>::AccountId,
	) -> bool {
		self.0 == *signer
	}
}

/// A statement account signature that is valid for its own account over a message in the game's
/// signing context.
#[derive(
	PartialEq, Eq, Clone, Encode, Decode, DecodeWithMemTracking, Debug, MaxEncodedLen, TypeInfo,
)]
pub struct StatementSignature(pub AccountId32);

impl IdentifyAccount for StatementSignature {
	type AccountId = AccountId32;
	fn into_account(self) -> Self::AccountId {
		self.0
	}
}

impl Verify for StatementSignature {
	type Signer = Self;

	fn verify<L: sp_runtime::traits::Lazy<[u8]>>(
		&self,
		mut msg: L,
		signer: &<Self::Signer as IdentifyAccount>::AccountId,
	) -> bool {
		let msg = msg.get();
		let context = indiv_support::context::build_product_context(
			indiv_pallet_game::PRODUCT_NAME,
			&NetworkSuffix::get(),
			indiv_support::context::SIGNING,
		);
		self.0 == *signer && msg.starts_with(&context)
	}
}

/// The play deposit of storage version 2, which the tests of the migration to version 3 seed.
#[frame_support::pallet]
pub mod deposit {
	use frame_support::{pallet_prelude::*, traits::Consideration, DefaultNoBound};
	use sp_runtime::AccountId32;

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	#[derive(
		Encode,
		Decode,
		MaxEncodedLen,
		TypeInfo,
		Clone,
		Debug,
		Eq,
		PartialEq,
		DecodeWithMemTracking,
		DefaultNoBound,
	)]
	pub struct Deposit<AccountId> {
		pub counter: u64,
		pub active: BoundedVec<(AccountId, MockConsideration), ConstU32<100_000>>,
		pub dropped: BoundedVec<MockConsideration, ConstU32<1000>>,
		pub burned: BoundedVec<MockConsideration, ConstU32<100_000>>,
	}
	#[pallet::storage]
	pub type DepositStorage<T: Config> = StorageValue<_, Deposit<T::AccountId>, ValueQuery>;

	#[pallet::config]
	pub trait Config: frame_system::Config {}

	#[derive(
		Encode,
		Decode,
		MaxEncodedLen,
		TypeInfo,
		Clone,
		Copy,
		Debug,
		Eq,
		PartialEq,
		DecodeWithMemTracking,
		Default,
	)]
	pub struct MockConsideration(pub u64);
	impl Consideration<AccountId32, u64> for MockConsideration {
		fn new(who: &AccountId32, _new: u64) -> Result<Self, DispatchError> {
			DepositStorage::<super::Test>::mutate(|deposit| {
				let id = MockConsideration(deposit.counter);
				deposit.counter += 1;
				deposit.active.try_push((who.clone(), id)).unwrap();
				Ok(id)
			})
		}
		fn update(self, _who: &AccountId32, _new: u64) -> Result<Self, DispatchError> {
			DepositStorage::<super::Test>::mutate(|deposit| {
				deposit.active.iter().position(|(_, u)| *u == self).ok_or("not found")?;
				Ok(self)
			})
		}
		fn drop(self, _who: &AccountId32) -> Result<(), DispatchError> {
			DepositStorage::<super::Test>::mutate(|deposit| {
				let index =
					deposit.active.iter().position(|(_, u)| *u == self).ok_or("not found")?;
				let (_, id) = deposit.active.remove(index);
				deposit.dropped.try_push(id).unwrap();

				Ok(())
			})
		}
		fn burn(self, _: &AccountId32) {
			DepositStorage::<super::Test>::mutate(|deposit| {
				let index = deposit.active.iter().position(|(_, u)| *u == self).expect("not found");
				let (_, id) = deposit.active.remove(index);
				deposit.burned.try_push(id).unwrap();
			});
		}
		#[cfg(feature = "runtime-benchmarks")]
		fn ensure_successful(_who: &AccountId32, _amount: u64) {}
	}
}

pub const NOT_FUNDED_ACCOUNT: AccountId32 = AccountId32::new(*b"4321                            ");

#[derive(Clone, Eq, PartialEq, Encode, Decode, TypeInfo, DecodeWithMemTracking, Debug)]
pub struct DenyNotFundedAccount;

impl TransactionExtensionTrait<RuntimeCall> for DenyNotFundedAccount {
	const IDENTIFIER: &'static str = "DenyNotFundedAccount";
	type Implicit = ();
	type Val = ();
	type Pre = ();

	fn weight(&self, _: &RuntimeCall) -> sp_runtime::Weight {
		Default::default()
	}

	fn validate(
		&self,
		origin: RuntimeOrigin,
		_: &RuntimeCall,
		_: &DispatchInfoOf<RuntimeCall>,
		_: usize,
		_: (),
		_: &impl Encode,
		_: TransactionSource,
	) -> ValidateResult<(), RuntimeCall> {
		match origin.caller() {
			OriginCaller::system(frame_system::RawOrigin::Signed(NOT_FUNDED_ACCOUNT)) =>
				Err(InvalidTransaction::Payment.into()),
			_ => Ok((ValidTransaction::default(), (), origin)),
		}
	}

	fn prepare(
		self,
		_: Self::Val,
		_: &RuntimeOrigin,
		_: &RuntimeCall,
		_: &DispatchInfoOf<RuntimeCall>,
		_: usize,
	) -> Result<Self::Pre, TransactionValidityError> {
		Ok(())
	}
}

pub type TransactionExtension = (
	frame_system::AuthorizeCall<Test>,
	indiv_pallet_score::ScoreAsParticipant<Test>,
	DenyNotFundedAccount,
);

pub type Header = sp_runtime::generic::Header<u64, sp_runtime::traits::BlakeTwo256>;
pub type Block = sp_runtime::generic::Block<Header, Extrinsic>;
pub type Extrinsic = sp_runtime::generic::UncheckedExtrinsic<
	AccountId32,
	RuntimeCall,
	AccountAuthority,
	TransactionExtension,
>;

impl<LocalCall> CreateBare<LocalCall> for Test
where
	RuntimeCall: From<LocalCall>,
{
	fn create_bare(call: Self::RuntimeCall) -> Self::Extrinsic {
		Extrinsic::new_bare(call)
	}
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
		(
			frame_system::AuthorizeCall::<Test>::new(),
			indiv_pallet_score::ScoreAsParticipant::new(None),
			DenyNotFundedAccount,
		)
	}
}

#[derive_impl(frame_system::config_preludes::TestDefaultConfig)]
impl frame_system::Config for Test {
	type BaseCallFilter = frame_support::traits::Everything;
	type BlockWeights = MockBlockWeights;
	type BlockLength = ();
	type DbWeight = ();
	type RuntimeOrigin = RuntimeOrigin;
	type RuntimeCall = RuntimeCall;
	type Nonce = u64;
	type Hash = H256;
	type Hashing = BlakeTwo256;
	type AccountId = AccountId32;
	type Lookup = IdentityLookup<Self::AccountId>;
	type Block = Block;
	type RuntimeEvent = RuntimeEvent;
	type BlockHashCount = ConstUint<250>;
	type Version = ();
	type PalletInfo = PalletInfo;
	type AccountData = pallet_balances::AccountData<u64>;
	type OnNewAccount = ();
	type OnKilledAccount = ();
	type SystemWeightInfo = ();
	type SS58Prefix = ConstUint<42>;
	type OnSetCode = ();
	type MaxConsumers = frame_support::traits::ConstU32<16>;
}

impl indiv_pallet_chunks_manager::Config for Test {
	type WeightInfo = ();
	type Chunk = <Mock as GenerateVerifiable>::StaticChunk;
	type PageSize = ConstU32<1024>;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = ChunksBenchmarkHelper;
}

#[cfg(feature = "runtime-benchmarks")]
pub struct ChunksBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_chunks_manager::BenchmarkHelper<()> for ChunksBenchmarkHelper {
	fn chunk_page() -> Vec<()> {
		vec![(); 1024]
	}
}

parameter_types! {
	pub const FlexibleRingExp: RingExponent = RingExponent::R2e9;
	pub const MockCollectionOwner: u32 = 1;
}

impl indiv_pallet_members::Config for Test {
	type WeightInfo = ();
	type Crypto = Mock;
	type Location = u32;
	type ChunksManager = ChunksManager;
	type Clock = Test;
	type MaxCollections = ConstU32<10>;
	type OnboardingQueuePageSize = ConstU32<40>;
	type MaxFlexibleRingExponent = FlexibleRingExp;
	type RingBuildingMemberLimit = ConstU32<100>;
	type OldRootRetentionDuration = ConstU64<600>;
	type OnRingRootChange = ();
	type OffchainWorkerInterval = ConstU64<1>;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = ();
}

#[derive_impl(pallet_balances::config_preludes::TestDefaultConfig)]
impl pallet_balances::Config for Test {
	type Balance = u64;
	type RuntimeEvent = RuntimeEvent;
	type DustRemoval = ();
	type AccountStore = System;
	type WeightInfo = ();
	type MaxLocks = ();
	type ReserveIdentifier = [u8; 8];
	type RuntimeFreezeReason = RuntimeFreezeReason;
}

#[derive_impl(pallet_assets::config_preludes::TestDefaultConfig)]
impl pallet_assets::Config for Test {
	type Balance = u128;
	type AssetId = u32;
	type AssetIdParameter = u32;
	type Currency = Balances;
	type CreateOrigin = AsEnsureOriginWithArg<frame_system::EnsureSigned<AccountId32>>;
	type ForceOrigin = EnsureRoot<AccountId32>;
	type Holder = AssetsHolder;
}

impl pallet_assets_holder::Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type RuntimeHoldReason = RuntimeHoldReason;
}

parameter_types! {
	pub storage PlayerStatementLimit: StatementAllowance = StatementAllowance {
		max_size: 1000,
		max_count: 1000,
	};
}

pub struct MockWeightInfo;
impl WeightInfo for MockWeightInfo {
	fn shuffles_base() -> Weight {
		Weight::from_parts(15, 15)
	}
	fn shuffle_step_insert(_n: u32) -> Weight {
		Weight::from_parts(10, 10)
	}
	fn shuffle_step_retrieve(_n: u32) -> Weight {
		Weight::from_parts(10, 10)
	}
	fn shuffle_step_compute_weights(_i: u32) -> Weight {
		Weight::from_parts(10, 10)
	}
	fn shuffle_step_start_session() -> Weight {
		Weight::from_parts(10, 10)
	}
	fn player_process_step1() -> Weight {
		Weight::from_parts(15, 15)
	}
	fn player_process_step1_inner_loop(_r: u32) -> Weight {
		Weight::from_parts(10, 10)
	}
	fn process_cancelling() -> Weight {
		Weight::from_parts(15, 15)
	}
	fn process_cancelling_step_player(n: u32) -> Weight {
		Weight::from_parts(10, 10).saturating_add(Weight::from_parts(1, 1).saturating_mul(n as u64))
	}
	fn process_cancelling_step_shuffle() -> Weight {
		Weight::from_parts(10, 10)
	}

	// Distinct base values and non-zero per-`n` slopes so the per-branch, count-based
	// pre-dispatch charge is observable in tests.
	fn sign_up_with_account_not_recognized(n: u32) -> Weight {
		Weight::from_parts(100, 100)
			.saturating_add(Weight::from_parts(10, 10).saturating_mul(n as u64))
	}

	fn sign_up_with_account_recognized(n: u32) -> Weight {
		Weight::from_parts(200, 200)
			.saturating_add(Weight::from_parts(10, 10).saturating_mul(n as u64))
	}

	fn sign_up_with_alias(n: u32) -> Weight {
		Weight::from_parts(40, 40)
			.saturating_add(Weight::from_parts(10, 10).saturating_mul(n as u64))
	}

	fn sign_up_with_account_lite_invite(n: u32) -> Weight {
		Weight::from_parts(35, 35)
			.saturating_add(Weight::from_parts(10, 10).saturating_mul(n as u64))
	}

	fn report(e: u32, n: u32) -> Weight {
		// `n` (early enactments) is the refundable axis; `e` (co-player entries) is known
		// exactly pre-dispatch and never refunded. Encode them on separate dimensions so
		// tests can observe the refund on `n` alone.
		Weight::from_parts(n as u64, e as u64)
	}

	// Distinct values so the per-branch refund is observable; `person` is the
	// worst case (the pre-dispatch `.max` charge), `account` the cheaper path.
	fn offboard_account() -> Weight {
		Weight::from_parts(10, 10)
	}
	fn offboard_person() -> Weight {
		Weight::from_parts(20, 20)
	}

	fn kickout() -> Weight {
		Weight::zero()
	}

	fn schedule_games(_n: u32) -> Weight {
		Weight::zero()
	}

	fn remove_scheduled_game() -> Weight {
		Weight::zero()
	}

	// Distinct non-zero values so that a test can give the migration a weight for an exact
	// number of steps.
	fn migrate_v3_player_step() -> Weight {
		Weight::from_parts(7, 7)
	}
	fn migrate_v3_invite_step() -> Weight {
		Weight::from_parts(3, 3)
	}

	fn start_game() -> Weight {
		Weight::zero()
	}
	fn end_registration_shuffle() -> Weight {
		Weight::from_parts(5, 5)
	}
	fn end_registration_cancel(n: u32) -> Weight {
		Weight::from_parts(7, 7).saturating_add(Weight::from_parts(3, 3).saturating_mul(n as u64))
	}
	fn end_reporting() -> Weight {
		Weight::zero()
	}
	fn authorize_game_step() -> Weight {
		Weight::zero()
	}
	fn game_step_base() -> Weight {
		Weight::from_parts(3, 3)
	}

	fn insert_attendance_history() -> Weight {
		Weight::zero()
	}

	fn player_process_step2() -> Weight {
		Weight::from_parts(10, 10)
	}
	fn player_process_step2_inner_loop() -> Weight {
		Weight::from_parts(PLAYER_PROCESS_STEP2_CHUNK as u64, PLAYER_PROCESS_STEP2_CHUNK as u64)
	}
	fn cancel_game() -> Weight {
		Weight::zero()
	}
	fn set_game_phases() -> Weight {
		Weight::zero()
	}
	fn claim_airdrop() -> Weight {
		Weight::zero()
	}
	fn on_game_cancelled(_n: u32) -> Weight {
		Weight::zero()
	}
	fn set_tenure_thresholds() -> Weight {
		Weight::zero()
	}
	/// Non-zero and scales with `n`, so a tenure claim that awards fewer credits than
	/// `MaxTenureThresholds` refunds a measurable amount.
	fn claim_tenure_credits(n: u32) -> Weight {
		Weight::from_parts(600 + 10 * n as u64, 60 + n as u64)
	}
	fn unregister() -> Weight {
		Weight::from_parts(30, 30)
	}
}

parameter_types! {
	pub storage PeopleVoteWeight: u8 = 1;
	pub storage CandidateVoteWeight: u8 = 1;
	pub storage MinGroupSize: u32 = 2;
	pub const MaxTenureThresholds: u32 = 4;
	/// Zero, one and two games.
	pub DefaultTenureThresholds: indiv_pallet_game::TenureThresholdsOf<Test> =
		frame_support::BoundedVec::truncate_from(vec![0, 1, 2]);
}

thread_local! {
	/// The transactions the offchain worker submitted. See [`pool_transactions`].
	static TRANSACTION_POOL: RefCell<alloc::sync::Arc<parking_lot::RwLock<PoolState>>> =
		RefCell::new(alloc::sync::Arc::new(parking_lot::RwLock::new(PoolState {
			transactions: Vec::new(),
		})));
	pub(crate) static AIRDROP_RANDOMNESS: RefCell<Option<([u8; 32], u32)>> =
		const { RefCell::new(Some(([42u8; 32], 1))) };
	pub(crate) static AIRDROP_ACCOUNT_TO_PUBLIC:
		RefCell<alloc::collections::BTreeMap<AccountId32, sp_core::sr25519::Public>> =
		const { RefCell::new(alloc::collections::BTreeMap::new()) };
	/// The events of the blocks already advanced past, which `frame_system` drops when it
	/// initialises the next one. See [`recorded_events`].
	static PAST_EVENTS: RefCell<Vec<RuntimeEvent>> = const { RefCell::new(Vec::new()) };
	/// How many of `System::events()` [`PAST_EVENTS`] already holds, so that recording twice
	/// over one block's events records each of them once.
	static PAST_EVENTS_CURSOR: RefCell<usize> = const { RefCell::new(0) };
}

/// The raw transactions the offchain worker has submitted, without draining them.
pub fn pool_transactions() -> Vec<Vec<u8>> {
	TRANSACTION_POOL.with_borrow(|pool| pool.read().transactions.clone())
}

/// The calls of the transactions the offchain worker has submitted.
pub fn submitted_calls() -> Vec<RuntimeCall> {
	pool_transactions()
		.into_iter()
		.map(|transaction| {
			Extrinsic::decode(&mut &transaction[..]).expect("transaction decodes").function
		})
		.collect()
}

/// Empties the transaction pool, so that a later assertion only sees fresh submissions.
pub fn clear_pool() {
	TRANSACTION_POOL.with_borrow_mut(|pool| pool.write().transactions.clear());
}

/// Every event the test has seen, from the first block to the current one.
///
/// A block's events are the durable record of what the credits of that block were: the pallet
/// keeps their leaves only until the tree is committed, and their slots only until the game
/// ends. Assertions about individual credits therefore outlive the state they came from only
/// here, the same way a wallet's do.
pub fn recorded_events() -> Vec<RuntimeEvent> {
	record_events();
	PAST_EVENTS.with(|past| past.borrow().clone())
}

/// Take the current block's events that [`PAST_EVENTS`] does not hold yet, before
/// `frame_system` drops them with the block.
fn record_events() {
	let events = System::events();
	PAST_EVENTS_CURSOR.with(|cursor| {
		let mut cursor = cursor.borrow_mut();
		// A shorter list than what was recorded means `frame_system` dropped the previous
		// block's events, so the ones now there are all new.
		if events.len() < *cursor {
			*cursor = 0;
		}
		PAST_EVENTS.with(|past| {
			past.borrow_mut()
				.extend(events[*cursor..].iter().map(|record| record.event.clone()))
		});
		*cursor = events.len();
	});
}

/// Forget the events of a previous test running on this thread.
fn reset_recorded_events() {
	PAST_EVENTS.with(|past| past.borrow_mut().clear());
	PAST_EVENTS_CURSOR.with(|cursor| *cursor.borrow_mut() = 0);
}

pub fn register_account_pubkey(account_id: AccountId32, public: sp_core::sr25519::Public) {
	AIRDROP_ACCOUNT_TO_PUBLIC.with(|m| {
		m.borrow_mut().insert(account_id, public);
	});
}

pub struct AccountToPub;
impl sp_runtime::traits::TryConvert<AccountId32, sp_core::sr25519::Public> for AccountToPub {
	fn try_convert(account_id: AccountId32) -> Result<sp_core::sr25519::Public, AccountId32> {
		AIRDROP_ACCOUNT_TO_PUBLIC
			.with(|m| m.borrow().get(&account_id).copied())
			.ok_or(account_id)
	}
}

pub struct MockAirdropRandomness;
impl indiv_support::traits::MomentRandomness<u32> for MockAirdropRandomness {
	fn randomness() -> Option<([u8; 32], u32)> {
		AIRDROP_RANDOMNESS.with(|r| *r.borrow())
	}

	fn current_moment() -> u32 {
		AIRDROP_RANDOMNESS.with(|r| r.borrow().map_or(0, |(_, moment)| moment))
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn set_randomness(randomness: [u8; 32], moment: u32) {
		AIRDROP_RANDOMNESS.with(|r| *r.borrow_mut() = Some((randomness, moment)));
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn set_current_moment(moment: u32) {
		AIRDROP_RANDOMNESS.with(|r| {
			let mut r = r.borrow_mut();
			let value = r.map_or([0u8; 32], |(value, _)| value);
			*r = Some((value, moment));
		});
	}
}

/// Advance the mock airdrop randomness by one block, so a draw awaiting entropy sees a
/// value produced after registration closed.
pub fn advance_airdrop_randomness() {
	AIRDROP_RANDOMNESS.with(|r| {
		let mut r = r.borrow_mut();
		if let Some((value, block_number)) = *r {
			*r = Some((value, block_number + 1));
		}
	});
}

/// Mock membership service.
pub struct MockAirdropMemberService;
impl indiv_support::traits::MembershipProver for MockAirdropMemberService {
	type Crypto = Mock;

	fn verify_membership(
		_identifier: &indiv_support::traits::Identifier,
		_proof: &<Mock as GenerateVerifiable>::Proof,
		_ring_index: indiv_support::traits::RingIndex,
		_revision: indiv_support::traits::RevisionIndex,
		context: indiv_support::traits::Context,
		msg: &[u8],
	) -> Result<indiv_support::traits::ContextualAlias, DispatchError> {
		let alias = alias_from_message(msg);
		Ok(indiv_support::traits::ContextualAlias { context, alias })
	}

	fn verify_memberships_in_ring(
		_identifier: &indiv_support::traits::Identifier,
		_ring_index: indiv_support::traits::RingIndex,
		_revision: indiv_support::traits::RevisionIndex,
		_items: &[indiv_support::traits::RingMembershipProof<
			<Mock as GenerateVerifiable>::Proof,
		>],
	) -> Result<Vec<indiv_support::traits::ContextualAlias>, DispatchError> {
		unimplemented!()
	}

	fn ring_revision(
		_identifier: &indiv_support::traits::Identifier,
		_ring_index: indiv_support::traits::RingIndex,
	) -> Option<indiv_support::traits::RevisionIndex> {
		Some(0)
	}

	fn is_revision_valid(
		_identifier: &indiv_support::traits::Identifier,
		_ring_index: indiv_support::traits::RingIndex,
		_revision: indiv_support::traits::RevisionIndex,
	) -> bool {
		true
	}

	fn revision_source_time(
		_identifier: &indiv_support::traits::Identifier,
		_ring_index: indiv_support::traits::RingIndex,
		_revision: indiv_support::traits::RevisionIndex,
	) -> Option<u64> {
		None
	}

	fn old_root_retention() -> u64 {
		// This mock keeps no root history, so nothing is ever superseded.
		0
	}
}

/// Derive a deterministic 32-byte alias from the message bytes.
///
/// Used in mock membership service.
fn alias_from_message(msg: &[u8]) -> indiv_support::traits::Alias {
	sp_io::hashing::blake2_256(msg)
}

parameter_types! {
	pub AirdropSource: AccountId32 = id_to_account(0xa1d_700);
	pub AirdropPalletId: PalletId = PalletId(*b"pop/adrp");
	pub storage AirdropClearLimit: u32 = 100;
	pub storage AirdropDrawLimit: u32 = 100;
}

/// `Assets + AssetsHolder` combined.
pub type AssetsWithHolder = indiv_support::fungibles::CombineAssetsWithHolder<Assets, AssetsHolder>;

impl indiv_pallet_airdrop::Config for Test {
	type WeightInfo = ();
	type MemberService = MockAirdropMemberService;
	type Suffix = NetworkSuffix;
	type Fungibles = AssetsWithHolder;
	type ManagerOrigin = EnsureRoot<AccountId32>;
	type PalletId = AirdropPalletId;
	type UnixTime = Test;
	type Randomness = MockAirdropRandomness;
	type AccountIdToPublic = AccountToPub;
	type ClearLimit = AirdropClearLimit;
	type DrawLimit = AirdropDrawLimit;
	type OffchainWorkerInterval = ConstU64<1>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = TestAirdropBenchmarkHelper;
}

#[cfg(feature = "runtime-benchmarks")]
pub struct TestAirdropBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_airdrop::benchmarking::BenchmarkHelper<Test> for TestAirdropBenchmarkHelper {
	fn set_unix_time(now: Duration) {
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = now);
	}

	fn create_asset_id_parameter(id: u32) -> u32 {
		id
	}

	fn build_membership_proof(
		_context: &indiv_support::traits::Context,
		_message: &[u8],
		_member_seed: u32,
	) -> (indiv_pallet_airdrop::ProofOf<Test>, indiv_support::traits::Alias) {
		// `MockAirdropMemberService` is permissive: any proof verifies, and the surfaced
		// alias is derived from the message. A default proof is therefore enough.
		(<Mock as GenerateVerifiable>::Proof::default(), [0u8; 32])
	}

	fn account_keypair_for(seed: u32) -> (AccountId32, sp_core::sr25519::Pair) {
		use sp_core::Pair as _;
		let mut entropy = [0u8; 32];
		entropy[28..32].copy_from_slice(&seed.to_le_bytes());
		let pair = sp_core::sr25519::Pair::from_seed(&entropy);
		let public = pair.public();
		let account_id: AccountId32 = id_to_account(seed as u64);
		register_account_pubkey(account_id.clone(), public);
		(account_id, pair)
	}
}

/// Default airdrop prize used by test schedules.
pub fn test_airdrop_prize() -> indiv_pallet_airdrop::types::AirdropPrize<u32, u128> {
	indiv_pallet_airdrop::types::AirdropPrize {
		asset_id: TEST_AIRDROP_ASSET_ID,
		asset_amount: 1_000,
		max_winners: 100,
		winner_cap: Permill::from_percent(50),
	}
}

/// `n` airdrops built from [`test_airdrop_prize`], drawn one day apart, for test schedules.
pub fn test_airdrops(
	n: u32,
) -> frame_support::BoundedVec<GameAirdrop<u32, u128>, ConstU32<{ MAX_GAME_AIRDROPS as u32 }>> {
	(0..n)
		.map(|i| GameAirdrop {
			draw_offset: i * 86_400,
			claim_window: TEST_AIRDROP_CLAIM_WINDOW as u32,
			prize: test_airdrop_prize(),
		})
		.collect::<Vec<_>>()
		.try_into()
		.expect("n is bounded by MAX_GAME_AIRDROPS")
}

/// Default claim window used by test schedules.
pub const TEST_AIRDROP_CLAIM_WINDOW: u64 = 7 * 24 * 60 * 60;

#[cfg(feature = "runtime-benchmarks")]
pub struct BenchHelper {}

#[cfg(feature = "runtime-benchmarks")]
use frame_benchmarking::account;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_game::benchmarking::BenchmarkHelper<StatementSignature, AccountId32, u32>
	for BenchHelper
{
	type V2PlayDepositFootprint = u64;
	type V2PlayDeposit = deposit::MockConsideration;

	fn create_account(seed: u64) -> AccountId32 {
		account("acc", 0, seed as u32)
	}

	fn sign_account(seed: u64, _msg: &[u8]) -> StatementSignature {
		StatementSignature(Self::create_account(seed))
	}

	fn set_valid_time() {
		MOCK_UNIX_TIME.with(|mock| *mock.borrow_mut() = Default::default());
	}

	fn set_time(now: core::time::Duration) {
		MOCK_UNIX_TIME.with(|mock| *mock.borrow_mut() = now);
	}

	fn airdrop_asset_id() -> u32 {
		TEST_AIRDROP_ASSET_ID
	}
}

parameter_types! {
	/// The shuffle duration the mock ships, in seconds.
	///
	/// It equals `MinStepPhaseDuration`, the floor the pallet enforces. Overridable so a test
	/// can drive `integrity_test` below that floor.
	pub storage MockShuffleDuration: u32 = 2;
	/// The player process duration the mock ships, in seconds.
	///
	/// It equals `MinStepPhaseDuration`, the floor the pallet enforces. Overridable so a test
	/// can drive `integrity_test` below that floor.
	pub storage MockPlayerProcessDuration: u32 = 2;
}

pub struct GamePhaseDurations;
impl Get<PhaseDurationValues> for GamePhaseDurations {
	fn get() -> PhaseDurationValues {
		PhaseDurationValues {
			registration: 2,
			shuffle: MockShuffleDuration::get(),
			post_shuffle_margin: 1,
			reporting: 2,
			player_process: MockPlayerProcessDuration::get(),
		}
	}
}

impl deposit::Config for Test {}

impl indiv_pallet_people::Config for Test {
	type WeightInfo = ();
	type AccountContexts = Everything;
	type OnboardingQueuePageSize = ConstUint<512>;
	type MemberService = Members;
	type Clock = Test;
	type CollectionOwner = MockCollectionOwner;
	type RingExponent = FlexibleRingExp;
	type StaleAliasCleanupInterval = ConstUint<5>;
	type SelfInclusionDelay = ConstUint<3600>;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = ();
}

parameter_types! {
	pub NetworkSuffix: indiv_support::context::ProductContextNetworkSuffix =
		b"paseo".to_vec().try_into().expect("network suffix fits");
	pub const LiteCollectionOwner: u32 = 2;
	pub const LiteRingExp: RingExponent = RingExponent::R2e9;
	pub const LitePeoplePotId: PalletId = PalletId(*b"plitefee");
	pub const LitePersonRegistrationFee: u64 = 10;
}

/// The contexts in which lite people may bind an account, see
/// [`indiv_pallet_people_lite::Config::AccountContexts`]. The score context is needed for a lite
/// person to invite an account to play with `sign_up_with_account_lite_invite`.
pub struct LiteAccountContexts;
impl frame_support::traits::Contains<Context> for LiteAccountContexts {
	fn contains(context: &Context) -> bool {
		context == &score_context()
	}
}

impl indiv_pallet_people_lite::Config for Test {
	type WeightInfo = ();
	type Currency = Balances;
	type PotId = LitePeoplePotId;
	type RegistrationFee = LitePersonRegistrationFee;
	type MaxLitePeople = ConstU32<{ u32::MAX }>;
	type Clock = Test;
	type PaidRegistrationThreshold = ConstU32<0>;
	type PaidRegistrationPeriod = ConstU32<0>;
	type PaidRegistrationsPerPeriod = ConstU32<0>;
	type Suffix = NetworkSuffix;
	type AttestationAllowanceManager = EnsureRoot<Self::AccountId>;
	type MemberService = Members;
	type CollectionOwner = LiteCollectionOwner;
	type LiteRingExponent = LiteRingExp;
	type LiteOnboardingSize = ConstU32<7>;
	type AttestationSignature = MultiSignature;
	type LiteConsumerRegistrar = ();
	type AccountContexts = LiteAccountContexts;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = ();
}

parameter_types! {
	pub const ScorePotId: PalletId = PalletId(*b"scorepot");
	pub const BalancesLocation: Location = Location::here();
}

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_score::benchmarking::BenchmarkHelper<Test> for Test {
	fn create_member(_seed: u64) -> [u8; 32] {
		unimplemented!()
	}
	fn setup_currency() {}
}

impl indiv_pallet_score::Config for Test {
	type WeightInfo = ();
	type Suffix = NetworkSuffix;
	type EnsurePerson = indiv_pallet_people::EnsurePersonalAliasInContext<Test>;
	type ScorePotId = ScorePotId;
	type Currency = Balances;
	type CurrencyLocationInfo = BalancesLocation;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	type MaxPayoutRoundSchedules = ConstUint<10>;
	type OffchainWorkInterval = ConstUint<1>;
	type People = People;
	type Crypto = Mock;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = Test;
}

thread_local! {
	pub static MOCK_UNIX_TIME: RefCell<Duration> = RefCell::new(Default::default());
}
impl frame_support::traits::UnixTime for Test {
	fn now() -> Duration {
		MOCK_UNIX_TIME.with(|mock| *mock.borrow())
	}
}

/// The statements a test's externalities hold, standing in for the node's statement store.
///
/// One per test, not one per process: `cargo test` runs tests as threads of one process, and a
/// store shared between them lets one test's statements show up in another's assertions.
/// [`mock_statement_store`] hands out the current thread's, which [`new_test_ext`] replaces.
pub struct MockStatementStore(Mutex<Vec<(sp_statement_store::Hash, Statement)>>);

impl sp_statement_store::StatementStore for MockStatementStore {
	fn posted(
		&self,
		_match_all_topics: &[Topic],
		_dest: [u8; 32],
	) -> sp_statement_store::Result<Vec<Vec<u8>>> {
		unimplemented!();
	}
	fn submit(
		&self,
		_statement: Statement,
		_source: StatementSource,
	) -> sp_statement_store::SubmitResult {
		unimplemented!();
	}
	fn remove(&self, hash: &sp_statement_store::Hash) -> sp_statement_store::Result<()> {
		self.0.lock().unwrap().retain(|(h, _)| h != hash);
		Ok(())
	}
	fn statement(
		&self,
		_hash: &sp_statement_store::Hash,
	) -> sp_statement_store::Result<Option<Statement>> {
		unimplemented!();
	}
	fn statements(&self) -> sp_statement_store::Result<Vec<(sp_statement_store::Hash, Statement)>> {
		Ok(self.0.lock().unwrap().clone())
	}
	fn broadcasts(&self, _match_all_topics: &[Topic]) -> sp_statement_store::Result<Vec<Vec<u8>>> {
		unimplemented!();
	}
	fn posted_clear(
		&self,
		_match_all_topics: &[Topic],
		_dest: [u8; 32],
	) -> sp_statement_store::Result<Vec<Vec<u8>>> {
		unimplemented!();
	}
	fn posted_stmt(
		&self,
		_match_all_topics: &[Topic],
		_dest: [u8; 32],
	) -> sp_statement_store::Result<Vec<Vec<u8>>> {
		unimplemented!();
	}
	fn broadcasts_stmt(
		&self,
		_match_all_topics: &[Topic],
	) -> sp_statement_store::Result<Vec<Vec<u8>>> {
		unimplemented!();
	}
	fn posted_clear_stmt(
		&self,
		_match_all_topics: &[Topic],
		_dest: [u8; 32],
	) -> sp_statement_store::Result<Vec<Vec<u8>>> {
		unimplemented!();
	}
	fn remove_by(&self, who: [u8; 32]) -> sp_statement_store::Result<()> {
		use sp_statement_store::Proof;
		let mut guard = self.0.lock().unwrap();
		guard.retain(|(_, stmt)| {
			match stmt.proof() {
				Some(Proof::Ed25519 { signer, .. }) => *signer != who,
				Some(Proof::Sr25519 { signer, .. }) => *signer != who,
				// For ECDSA or None, conservatively keep the statement.
				_ => true,
			}
		});
		Ok(())
	}

	fn take_recent_statements(
		&self,
	) -> sp_statement_store::Result<Vec<(u64, sp_statement_store::Hash, Statement)>> {
		unimplemented!();
	}

	fn has_statement(&self, _: &sp_statement_store::Hash) -> bool {
		unimplemented!();
	}
	fn admission_watermark(&self) -> sp_statement_store::Result<u64> {
		unimplemented!();
	}
	fn admitted_statements(
		&self,
		_cursor: u64,
		_watermark: u64,
		_scan_limit: usize,
		_filter: &mut dyn FnMut(
			&sp_statement_store::Hash,
			&[u8],
			&Statement,
		) -> sp_statement_store::FilterDecision,
	) -> sp_statement_store::Result<sp_statement_store::AdmittedBatch> {
		unimplemented!();
	}
	fn statements_by_hashes(
		&self,
		_hashes: &[sp_statement_store::Hash],
		_filter: &mut dyn FnMut(
			&sp_statement_store::Hash,
			&[u8],
			&Statement,
		) -> sp_statement_store::FilterDecision,
	) -> sp_statement_store::Result<(Vec<(sp_statement_store::Hash, Statement)>, usize)> {
		unimplemented!();
	}
	fn hashes_by_topic(
		&self,
		_from: &sp_statement_store::HashWalkCursor,
		_scan_limit: usize,
		_wanted: &mut dyn FnMut(&Topic) -> bool,
	) -> sp_statement_store::Result<sp_statement_store::HashesBatch> {
		unimplemented!();
	}
	fn known_short_hashes(&self, _short_hashes: &[sp_statement_store::ShortHash]) -> Vec<bool> {
		unimplemented!();
	}
}

impl MockStatementStore {
	pub fn add_stmt(&self, stmt: Statement) {
		self.0.lock().unwrap().push((stmt.hash(), stmt));
	}
	/// The statements held, in the order they were added.
	pub fn statements(&self) -> Vec<Statement> {
		self.0.lock().unwrap().iter().map(|(_, statement)| statement.clone()).collect()
	}
}

thread_local! {
	/// See [`MockStatementStore`].
	static MOCK_STATEMENT_STORE: RefCell<Arc<MockStatementStore>> =
		RefCell::new(Arc::new(MockStatementStore(Mutex::new(Default::default()))));
}

/// The statement store the current test's externalities are wired to.
pub fn mock_statement_store() -> Arc<MockStatementStore> {
	MOCK_STATEMENT_STORE.with_borrow(Arc::clone)
}

pub fn new_test_ext() -> sp_io::TestExternalities {
	use codec::Encode;

	reset_recorded_events();
	// A thread runs one test after another under `cargo test`, so the store is replaced rather
	// than cleared: a test starts with nothing another one left behind.
	MOCK_STATEMENT_STORE
		.with_borrow_mut(|store| *store = Arc::new(MockStatementStore(Mutex::new(Vec::new()))));

	// Create a page of chunks and compute its hash
	let chunks: Vec<<Mock as GenerateVerifiable>::StaticChunk> = [(); 1024].to_vec();
	let encoded_chunks = chunks.encode();
	let page_hash = sp_io::hashing::blake2_256(&encoded_chunks);

	let c = RuntimeGenesisConfig {
		system: Default::default(),
		chunks_manager: indiv_pallet_chunks_manager::GenesisConfig::<Test> {
			encoded_chunk_page_hashes: vec![(RingExponent::R2e9.exponent(), vec![page_hash])],
			..Default::default()
		},
		..Default::default()
	}
	.build_storage()
	.unwrap();
	let mut ext = sp_io::TestExternalities::from(c);
	ext.register_extension(sp_statement_store::runtime_api::StatementStoreExt::new(
		mock_statement_store(),
	));
	// The offchain worker submits the credit tree deliveries as authorized transactions, so it
	// needs somewhere to submit them to.
	let (offchain, _offchain_state) = TestOffchainExt::new();
	let (pool, pool_state) = TestTransactionPoolExt::new();
	TRANSACTION_POOL.set(pool_state);
	ext.register_extension(OffchainDbExt::new(offchain.clone()));
	ext.register_extension(OffchainWorkerExt::new(offchain));
	ext.register_extension(TransactionPoolExt::new(pool));
	// 100k active members yields a personhood threshold of 21 and absence grace ratio (1, 6).
	ext.execute_with(|| {
		// `runtime_integrity_tests` reads the declared default of 2. Tests lower it to 1 to
		// schedule groups of two.
		MinGroupSize::set(&1);
		indiv_pallet_members::ActiveMembers::<Test>::insert(
			indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
			100_000,
		);
		indiv_pallet_score::PersonhoodThreshold::<Test>::put(21);
		indiv_pallet_score::AbsenceGraceRatio::<Test>::put((1u8, 6u8));
	});
	// Setup the airdrop environment.
	ext.execute_with(|| {
		use frame_support::traits::fungibles::{Create, Inspect, Mutate};
		let asset_id: u32 = TEST_AIRDROP_ASSET_ID;
		let pot = indiv_pallet_airdrop::Pallet::<Test>::airdrop_pot_id();
		<Assets as Create<AccountId32>>::create(asset_id, pot.clone(), true, 1u128)
			.expect("create airdrop asset");
		let min = <Assets as Inspect<AccountId32>>::minimum_balance(asset_id);
		<Assets as Mutate<AccountId32>>::mint_into(asset_id, &pot, min).expect("seed pot ED");
		indiv_pallet_airdrop::SupportedAssets::<Test>::insert(asset_id, min);
		<Assets as Mutate<AccountId32>>::mint_into(asset_id, &AirdropSource::get(), u128::MAX / 2)
			.expect("fund airdrop source");
	});
	ext
}

/// Asset id used by [`test_airdrop_prize`].
pub const TEST_AIRDROP_ASSET_ID: u32 = 7777;

/// We gather both error into a single type in order to do `assert_ok` and `assert_err` safely.
/// Otherwise, we can easily miss the inner error in a `Resut<Resut<_, _>, _>`.
#[derive(Debug, Eq, PartialEq, Clone)]
pub enum TransactionExecutionError {
	Validity(TransactionValidityError),
	// This ignores the post info.
	Dispatch(DispatchErrorWithPostInfo),
}

impl TransactionExecutionError {
	#[allow(unused)]
	pub fn unwrap_dispatch(self) -> DispatchErrorWithPostInfo {
		let Self::Dispatch(error) = self else {
			panic!("validity error unwrapped as dispatch");
		};
		error
	}
}

impl From<DispatchErrorWithPostInfo> for TransactionExecutionError {
	fn from(e: DispatchErrorWithPostInfo) -> Self {
		TransactionExecutionError::Dispatch(e)
	}
}

impl From<TransactionValidityError> for TransactionExecutionError {
	fn from(e: TransactionValidityError) -> Self {
		TransactionExecutionError::Validity(e)
	}
}

impl From<DispatchError> for TransactionExecutionError {
	fn from(e: DispatchError) -> Self {
		TransactionExecutionError::Dispatch(e.into())
	}
}

impl From<InvalidTransaction> for TransactionExecutionError {
	fn from(e: InvalidTransaction) -> Self {
		TransactionExecutionError::Validity(e.into())
	}
}

/// Execute a bare extrinsic with the given call.
pub fn exec_tx(x: Extrinsic, source: TransactionSource) -> Result<(), TransactionExecutionError> {
	let info = x.get_dispatch_info();
	let len = x.encoded_size();

	let checked = Checkable::check(x, &frame_system::ChainContext::<Test>::default())?;

	// validation is always rollbacked in production.
	with_transaction(|| {
		let valid = checked.validate::<Test>(source, &info, len);

		TransactionOutcome::Rollback(Result::<_, DispatchError>::Ok(valid))
	})
	.unwrap()?;

	checked.apply::<Test>(&info, len)??;

	Ok(())
}

/// Execute a bare extrinsic with the given call.
#[allow(unused)]
pub fn exec_bare_tx(call: impl Into<RuntimeCall>) -> Result<(), TransactionExecutionError> {
	let x = Extrinsic::new_bare(call.into());

	exec_tx(x, TransactionSource::External)
}

/// Execute a signed extrinsic with the participant transaction extension and the given call.
pub fn exec_participant_tx(
	account: AccountId32,
	nonce: u64,
	call: impl Into<RuntimeCall>,
) -> Result<(), TransactionExecutionError> {
	let x = Extrinsic::new_signed(
		call.into(),
		account.clone(),
		AccountAuthority(account),
		(
			frame_system::AuthorizeCall::<Test>::new(),
			indiv_pallet_score::ScoreAsParticipant::<Test>::new(Some(
				indiv_pallet_score::ScoreAsParticipantData { nonce },
			)),
			DenyNotFundedAccount,
		),
	);

	exec_tx(x, TransactionSource::External)
}

#[allow(clippy::too_many_arguments)]
pub fn run_game_scenario<F>(
	schedule: GameSchedule<u32, u128>,
	players: &[AccountOrPerson<AccountId32>],
	report_generator: F,
) where
	F: Fn(&AccountOrPerson<AccountId32>) -> Option<FullReport<Test>> + Copy,
{
	run_game_scenario_with_phase(
		schedule,
		|| {
			for p in players {
				match p {
					AccountOrPerson::Account(acc) => {
						assert_ok!(sign_up_account(acc.clone()));
					},
					AccountOrPerson::Person(alias) => {
						let account = AccountId32::new(*alias);
						assert_ok!(Game::sign_up_with_alias(
							runtime_origin_for_alias(alias),
							DEFAULT_IDENTIFIER_KEY,
							account.clone(),
							StatementSignature(account),
							None,
						));
					},
				}
			}
		},
		|| {
			for p in players {
				if let Some(full_report) = report_generator(p) {
					match p {
						AccountOrPerson::Account(acc) => {
							assert_ok!(Game::report(
								RuntimeOrigin::signed(acc.clone()),
								full_report
							));
						},
						AccountOrPerson::Person(alias) => {
							assert_ok!(Game::report(runtime_origin_for_alias(alias), full_report));
						},
					}
				}
			}
		},
	)
}

// A helper that runs a full game scenario: "schedule" -> "sign_up" -> "report" -> "process".
#[allow(clippy::too_many_arguments)]
pub fn run_game_scenario_with_phase<FS, FR>(
	schedule: GameSchedule<u32, u128>,
	sign_up_fn: FS,
	report_fn: FR,
) where
	FS: FnOnce(),
	FR: FnOnce(),
{
	// Reaching the game the way a live chain does: the game is scheduled, then the `start_game`
	// step opens its registration. The clock stays where it is. The setup therefore happens before
	// the registration phase ends.
	assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![schedule.clone()]));
	advance_process();
	assert!(indiv_pallet_game::Game::<Test>::exists(), "the scheduled game opened");

	let registration_ends = GameTimes::<Test>::registration_end(&schedule);
	let report_ends = GameTimes::<Test>::reporting_end(&schedule);

	// Execute the sign-up phase using the user-supplied closure
	sign_up_fn();

	// Move time -> end registration -> transition
	MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((registration_ends + 1) as u64));
	advance_process(); // registration to shuffle
	advance_process(); // shuffle to report

	// Move time to game day, when reports open
	let game_play_time = GameTimes::<Test>::game_play_time(&schedule);
	MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(game_play_time as u64));

	// Now do your `report_fn` (the user-supplied closure)
	report_fn();

	// Move time beyond `report_ends` -> transition -> process
	MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((report_ends + 1) as u64));
	advance_process(); // report to player process step1
	advance_process(); // step1 to step2
	advance_process(); // step2 to step3
	advance_process(); // step3 to done
}

parameter_types! {
	/// A block weight limit a test sets to bound the game step budget. See
	/// [`advance_process_with_weights`].
	pub storage MockBlockWeight: Option<Weight> = None;
}

/// The block weights: the frame defaults, or the limit a test set as the whole block.
pub struct MockBlockWeights;
impl Get<frame_system::limits::BlockWeights> for MockBlockWeights {
	fn get() -> frame_system::limits::BlockWeights {
		let Some(weight) = MockBlockWeight::get() else { return Default::default() };
		// The whole block goes to non-mandatory extrinsics with no base costs. `max_extrinsic` is
		// therefore `weight` itself.
		frame_system::limits::BlockWeights::builder()
			.base_block(Weight::zero())
			.for_class(DispatchClass::all(), |weights| weights.base_extrinsic = Weight::zero())
			.for_class(DispatchClass::non_mandatory(), |weights| weights.max_total = Some(weight))
			.avg_block_initialization(sp_runtime::Perbill::zero())
			.build_or_panic()
	}
}

/// Dispatches the due game step, if any, as the authorized transaction the offchain worker
/// submits.
pub fn dispatch_next_step() {
	let Some(step) = Game::next_step() else { return };
	let call = Game::next_step_call(step, System::block_number());
	let tx = <Test as CreateAuthorizedTransaction<RuntimeCall>>::create_authorized_transaction(
		call.into(),
	);
	exec_tx(tx, TransactionSource::Local).expect("the due game step is valid");
}

/// Advances one block and runs the due game step, if any, at the step budget `block_weight`
/// gives. That budget is half of `block_weight`, as `OcwWeightBudget` takes half of the block's
/// `max_extrinsic`.
pub fn advance_process_with_weights(block_weight: Weight) {
	MockBlockWeight::set(&Some(block_weight));
	advance_process();
	MockBlockWeight::set(&None);
}

/// Advances one block and runs the due game step, if any, with an unbounded step budget.
pub fn advance_process() {
	record_events();
	System::run_to_block::<AllPalletsWithSystem>(System::block_number() + 1);
	dispatch_next_step();
}

pub fn run_game_scenario_with_hooks<F>(
	schedule: GameSchedule<u32, u128>,
	players: &[AccountOrPerson<AccountId32>],
	report_generator: F,
) where
	F: Fn(&AccountOrPerson<AccountId32>) -> Option<FullReport<Test>> + Copy,
{
	let registration_ends = GameTimes::<Test>::registration_end(&schedule);
	let game_play_time = GameTimes::<Test>::game_play_time(&schedule);
	let report_ends = GameTimes::<Test>::reporting_end(&schedule);

	// Sign up
	for p in players {
		match p {
			AccountOrPerson::Account(acc) => {
				assert_ok!(sign_up_account(acc.clone()));
			},
			AccountOrPerson::Person(alias) => {
				let account = AccountId32::new(*alias);
				assert_ok!(Game::sign_up_with_alias(
					runtime_origin_for_alias(alias),
					DEFAULT_IDENTIFIER_KEY,
					account.clone(),
					StatementSignature(account),
					None,
				));
			},
		}
	}

	// Move time, end registration, shuffle
	MOCK_UNIX_TIME.with(|v| *v.borrow_mut() = Duration::from_secs(registration_ends as u64 + 1));
	advance_process(); // register to shuffle
	advance_process(); // shuffle to report

	// Move time to game day
	MOCK_UNIX_TIME.with(|v| *v.borrow_mut() = Duration::from_secs(game_play_time as u64));

	// Each player does some report
	for p in players {
		if let AccountOrPerson::Account(acc) = p {
			if let Some(full_report) = report_generator(p) {
				assert_ok!(Game::report(RuntimeOrigin::signed(acc.clone()), full_report));
			}
		}
	}

	// Move time to after report_ends, transition, process
	MOCK_UNIX_TIME.with(|v| *v.borrow_mut() = Duration::from_secs(report_ends as u64 + 1));
	advance_process(); // report to player process step1
	advance_process(); // step1 to step2
	advance_process(); // step2 to step3
	advance_process(); // step3 to done
	advance_process(); // done to next game
}

pub fn run_basic_game_scenario_with_hooks(
	schedule: GameSchedule<u32, u128>,
	players: &[AccountOrPerson<AccountId32>],
) {
	run_game_scenario_with_hooks(schedule, players, |_player| {
		Some(vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap())
	});
}

/// Create a runtime origin as a lite alias in the given context.
pub fn runtime_origin_for_lite_alias_in_context(
	alias: &Alias,
	context: &indiv_support::traits::Context,
) -> RuntimeOrigin {
	indiv_pallet_people_lite::Origin::LiteAlias(RevisedContextualAlias {
		revision: 0,
		ring: 0,
		ca: ContextualAlias { context: *context, alias: *alias },
	})
	.into()
}

/// Create a runtime origin as a lite alias in the score context.
pub fn runtime_origin_for_lite_alias(alias: &Alias) -> RuntimeOrigin {
	runtime_origin_for_lite_alias_in_context(alias, &score_context())
}

/// Signs the new or archived `account` up for the current game with a lite invite.
pub fn sign_up_with_lite_invite(
	account: AccountId32,
) -> frame_support::dispatch::DispatchResultWithPostInfo {
	sign_up_with_lite_invite_for_airdrops(account, None)
}

/// Signs the new or archived `account` up for the current game with a lite invite, and enters it
/// into the airdrop draw with `airdrops`.
///
/// Each account has its own lite person, whose alias is the bytes of the account.
pub fn sign_up_with_lite_invite_for_airdrops(
	account: AccountId32,
	airdrops: Option<AirdropVrfs<AirdropProofOf<Test>>>,
) -> frame_support::dispatch::DispatchResultWithPostInfo {
	Game::sign_up_with_account_lite_invite(
		runtime_origin_for_lite_alias(account.as_ref()),
		account,
		DEFAULT_IDENTIFIER_KEY,
		airdrops,
	)
}

/// Signs `account` up for the current game with the call that its player state requires.
///
/// An active player uses `sign_up_with_account`. A new or archived account uses a lite invite.
pub fn sign_up_account(
	account: AccountId32,
) -> frame_support::dispatch::DispatchResultWithPostInfo {
	if Players::<Test>::contains_key(AccountOrPerson::Account(account.clone())) {
		Game::sign_up_with_account(RuntimeOrigin::signed(account), DEFAULT_IDENTIFIER_KEY, None)
	} else {
		sign_up_with_lite_invite(account)
	}
}

/// Create a valid runtime origin as a personal alias in the score context.
pub fn runtime_origin_for_alias(alias: &Alias) -> RuntimeOrigin {
	PersonalAlias(RevisedContextualAlias {
		revision: 0,
		ring: 0,
		ca: ContextualAlias { context: score_context(), alias: *alias },
	})
	.into()
}

/// Generate a mock key pair for testing
pub fn mock_key(
	id: u64,
) -> (<Mock as GenerateVerifiable>::Member, <Mock as GenerateVerifiable>::Secret) {
	let mut entropy = [0u8; 32];
	entropy[0..8].copy_from_slice(&id.to_le_bytes());
	let secret = Mock::new_secret(entropy);
	let member = Mock::member_from_secret(&secret);
	(member, secret)
}

/// The game's own configuration, which the credits mock shares: the pallet is the same in both, and
/// only who owns the credits differs.
impl indiv_pallet_game::Config for Test {
	type NftClaimCredits = MockNftClaimCredits;
	type MaxTenureThresholds = MaxTenureThresholds;
	type DefaultTenureThresholds = DefaultTenureThresholds;
	type WeightInfo = MockWeightInfo;
	type UnixTime = Test;
	type MaxRounds = ConstUint<10>;
	type MaxGroupSize = ConstUint<10>;
	type MinGroupSize = MinGroupSize;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	type EnsureLiteAlias = indiv_pallet_people_lite::EnsureLiteAliasInContext<Test>;
	type NonPlayingKickoutTime = ConstUint<1000>;
	type DefaultPhaseDurations = GamePhaseDurations;
	type MinStepPhaseDuration = ConstUint<2>;
	type MaxGameSchedules = ConstUint<5>;
	type MaxAttendanceHistoryDepth = ConstUint<2>;
	type PlayerStatementLimit = PlayerStatementLimit;
	type AccountSignature = StatementSignature;
	type PeopleVoteWeight = PeopleVoteWeight;
	type CandidateVoteWeight = CandidateVoteWeight;
	type AirdropAssetId = u32;
	type AirdropAssetBalance = u128;
	type Airdrop = Airdrop;
	type AirdropSource = AirdropSource;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = BenchHelper;
}
