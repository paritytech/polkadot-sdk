// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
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

//! Configuration of the Individuality pallets.
//!
//! The pallets are made for parachains, and kitchensink is a solo chain. These choices recur:
//!
//! - XCM: kitchensink has no XCM router and no parachain system. Messages go to [`NoopXcmSender`],
//!   the HRMP channels are those of [`NoHrmpChannels`], and a sibling parachain is the `Parachain`
//!   origin of `polkadot_runtime_parachains::origin`.
//! - Assets: `Assets` names an asset by a `u32`, not by a `Location`.
//! - Dynamic parameters: the values that a parachain runtime keeps in `pallet_parameters` are
//!   constants, so that the `RuntimeParameters` of kitchensink stay as they are.

use super::*;
use cumulus_primitives_core::{ChannelInfo, ChannelStatus, GetChannelInfo};
use frame_support::{
	dispatch::GetDispatchInfo,
	pallet_prelude::PhantomData,
	traits::{ConstI8, ConstU8, ConstUint, ContainsPair, Footprint, Randomness},
	weights::WeightToFee,
};
use indiv_pallet_game::PhaseDurationValues;
use indiv_pallet_origin_restriction::Allowance;
#[cfg(feature = "runtime-benchmarks")]
use indiv_pallet_proof_of_ink::ReferralTicket;
use indiv_pallet_resources::types::LongTermStorageAllocation;
#[cfg(feature = "runtime-benchmarks")]
use indiv_support::traits::{PersonalId, RingIndex};
use indiv_support::{
	crypto::{BandersnatchVrfVerifiable, GenerateVerifiable},
	fungibles::CombineAssetsWithHolder,
	traits::{Alias, Context, MomentRandomness},
};
use polkadot_parachain_primitives::primitives::Sibling;
use sp_statement_store::StatementAllowance;
use staging_xcm::v5::{
	Junction::{GeneralIndex, PalletInstance, Parachain},
	Location,
};

#[cfg(feature = "runtime-benchmarks")]
use alloc::boxed::Box;

pub const ASSET_HUB_ID: u32 = 1000;
pub const PEOPLE_ID: u32 = 1004;

parameter_types! {
	pub const NextAssetHubParaId: ParaId = ParaId::new(ASSET_HUB_ID);
}

pub struct NoopXcmSender;
impl staging_xcm::v5::SendXcm for NoopXcmSender {
	type Ticket = ();

	fn validate(
		_destination: &mut Option<Location>,
		_message: &mut Option<staging_xcm::v5::Xcm<()>>,
	) -> staging_xcm::v5::SendResult<Self::Ticket> {
		Ok(((), staging_xcm::v5::Assets::new()))
	}

	fn deliver(
		_ticket: Self::Ticket,
	) -> Result<staging_xcm::v5::XcmHash, staging_xcm::v5::SendError> {
		Ok([0u8; 32])
	}
}

#[cfg(feature = "runtime-benchmarks")]
parameter_types! {
	/// The size of the largest message that every HRMP channel carries, once a benchmark opened
	/// the channels.
	pub storage BenchmarkChannelMessageSize: Option<u32> = None;
}

/// The HRMP channels of the pallets, in place of `ParachainSystem`. This chain has none, so every
/// channel is closed. The benchmarks open all channels at once.
pub struct NoHrmpChannels;
impl NoHrmpChannels {
	#[cfg(feature = "runtime-benchmarks")]
	fn max_message_size() -> Option<u32> {
		BenchmarkChannelMessageSize::get()
	}

	#[cfg(not(feature = "runtime-benchmarks"))]
	fn max_message_size() -> Option<u32> {
		None
	}
}
impl GetChannelInfo for NoHrmpChannels {
	fn get_channel_status(id: ParaId) -> ChannelStatus {
		match Self::get_channel_info(id) {
			Some(info) => {
				ChannelStatus::Ready(info.max_message_size as usize, info.max_message_size as usize)
			},
			None => ChannelStatus::Closed,
		}
	}

	fn get_channel_info(_id: ParaId) -> Option<ChannelInfo> {
		Self::max_message_size().map(|max_message_size| ChannelInfo {
			max_capacity: 1_000,
			max_total_size: 1_000_000,
			max_message_size,
			msg_count: 0,
			total_size: 0,
		})
	}
}

#[cfg(feature = "runtime-benchmarks")]
parameter_types! {
	/// The randomness that a benchmark set, which replaces that of [`ParentHashRandomness`].
	pub storage BenchmarkRandomness: Option<([u8; 32], BlockNumber)> = None;
	/// The moment that a benchmark set, which replaces that of [`ParentHashRandomness`].
	pub storage BenchmarkMoment: Option<BlockNumber> = None;
}

/// The randomness of the airdrops, in place of
/// `indiv_pallet_relay_randomness::RelayBlockRandomness`, which needs a parachain system.
///
/// It is the hash of the parent block. Its moment is the number of the parent block: the block
/// from which on the chain knows the hash. The author of a block chooses its hash, so this suits
/// a development chain only.
pub struct ParentHashRandomness;
impl MomentRandomness<BlockNumber> for ParentHashRandomness {
	fn randomness() -> Option<([u8; 32], BlockNumber)> {
		#[cfg(feature = "runtime-benchmarks")]
		{
			if let Some(randomness) = BenchmarkRandomness::get() {
				return Some(randomness);
			}
		}

		// The genesis block has no parent.
		let parent = System::block_number().checked_sub(1)?;
		Some((System::parent_hash().into(), parent))
	}

	fn current_moment() -> BlockNumber {
		#[cfg(feature = "runtime-benchmarks")]
		{
			if let Some(moment) = BenchmarkMoment::get() {
				return moment;
			}
		}

		System::block_number()
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn set_randomness(randomness: [u8; 32], moment: BlockNumber) {
		BenchmarkRandomness::set(&Some((randomness, moment)));
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn set_current_moment(moment: BlockNumber) {
		BenchmarkMoment::set(&Some(moment));
	}
}

const SECONDS_PER_DAY: u32 = 24 * 60 * 60;

// Values that a parachain runtime keeps in `pallet_parameters`. They are constants, so that the
// `RuntimeParameters` of kitchensink stay as they are.
parameter_types! {
	pub AccountsApiAllowance: StatementAllowance =
		StatementAllowance { max_size: 50 * 1024, max_count: 2 };
	pub NotificationAllowance: StatementAllowance =
		StatementAllowance { max_size: 5 * 1024 / 2, max_count: 1 };
	pub LitePersonStatementLimit: StatementAllowance =
		StatementAllowance { max_size: 100 * 1024, max_count: 50 };
	pub PersonStatementLimit: StatementAllowance =
		StatementAllowance { max_size: 1024 * 1024, max_count: 200 };
	pub PlayerStatementLimit: StatementAllowance =
		StatementAllowance { max_size: 1_000_000, max_count: 1_000_000 };
	pub const StmtStoreSlotsPerPeriod: u32 = 70;
	pub const LiteStmtStoreSlotsPerPeriod: u32 = 50;
	pub const StmtStoreCleanupLimit: u32 = 50;
	pub const StmtStoreGraceWindow: u32 = 2 * 24 * 60 * 60;
	pub const NotificationSlotsPerPeriod: u8 = 70;
	pub const LiteNotificationSlotsPerPeriod: u8 = 50;
	pub const NotificationPeriodDuration: u32 = SECONDS_PER_DAY;

	pub const LongTermStoragePeriodDuration: u32 = 14 * 24 * 60 * 60;
	pub const LongTermStorageGraceWindow: u32 = 60 * 60;
	pub const LongTermStorageClaimsPerPeriod: u8 = 100;
	pub const LongTermStorageCleanupLimit: u32 = 20;
	pub LongTermStorageAllowanceForPeople: LongTermStorageAllocation =
		LongTermStorageAllocation { transactions: 100, bytes: 8 * 1024 * 1024 };
	pub LongTermStorageAllowanceForLitePeople: LongTermStorageAllocation =
		LongTermStorageAllocation { transactions: 10, bytes: 4 * 1024 * 1024 };

	pub PeopleAirdropsPrizeSource: AccountId = PalletId(*b"pop/pads").into_account_truncating();

	/// Non-refundable native fee required to register as a lite person.
	pub const LitePersonRegistrationFee: Balance = 75 * DOLLARS;
	/// Number of lite people from which paid registrations are throttled.
	pub const LitePaidRegistrationThreshold: u32 = 20_000;
	/// Length of a paid registration period in seconds.
	pub const LitePaidRegistrationPeriod: u32 = SECONDS_PER_DAY;
	/// Number of paid registrations accepted per period once the threshold is reached.
	pub const LitePaidRegistrationsPerPeriod: u32 = 10;
	/// Maximum number of lite people, attested and paid together.
	pub const MaxLitePeople: u32 = 100_000;
}

// The pallets of the People chain.

pub const EXTERNAL_ASSET_ID: u32 = 50_000_413;

parameter_types! {
	pub DefaultNetworkSuffix: indiv_support::context::ProductContextNetworkSuffix =
		b"kitchensink".to_vec().try_into().expect("default network suffix fits; qed");
	pub const StaleAliasCleanupInterval: BlockNumber = 5 * MINUTES;
	pub const ExternalAssetId: u32 = EXTERNAL_ASSET_ID;
	pub ExternalAssetLocation: Location = Location::new(
		0,
		[PalletInstance(39), GeneralIndex(EXTERNAL_ASSET_ID as u128)],
	);
}

impl indiv_pallet_network_suffix::Config for Runtime {
	type UpdateOrigin = EnsureRoot<Self::AccountId>;
	type DefaultSuffix = DefaultNetworkSuffix;
	type WeightInfo = indiv_pallet_network_suffix::weights::SubstrateWeight<Runtime>;
}

pub type AssetsWithHolder = CombineAssetsWithHolder<Assets, AssetsHolder>;

pub type NativeAndAssetsWithHolder =
	UnionOf<Balances, AssetsWithHolder, NativeFromLeft, NativeOrWithId<u32>, AccountId>;

pub type FungibleExternalAsset = ItemOf<AssetsWithHolder, ExternalAssetId, AccountId>;

#[cfg(feature = "runtime-benchmarks")]
pub struct BenchmarkClock;
#[cfg(feature = "runtime-benchmarks")]
impl frame_support::traits::UnixTime for BenchmarkClock {
	fn now() -> core::time::Duration {
		let now = pallet_timestamp::Now::<Runtime>::get();
		core::time::Duration::from_millis(now)
	}
}

#[cfg(not(feature = "runtime-benchmarks"))]
pub type RuntimeClock = Timestamp;
#[cfg(feature = "runtime-benchmarks")]
pub type RuntimeClock = BenchmarkClock;

// The `AccountContexts` type, which must implement `trait Contains` and return true only for the
// contexts the runtime supports. Every pallet configured with
// `indiv_pallet_people::EnsurePersonalAliasInContext` needs its context here, otherwise no account
// can be bound to an alias in that context and the pallet's person origin is unreachable.
pub struct AccountContexts;
impl frame_support::traits::Contains<Context> for AccountContexts {
	fn contains(l: &Context) -> bool {
		l == &indiv_pallet_mob_rule::MOB_CONTEXT ||
			l == &indiv_pallet_score::Pallet::<Runtime>::score_context() ||
			l == &indiv_pallet_resources::Pallet::<Runtime>::resources_context() ||
			l == &indiv_pallet_people_airdrops::Pallet::<Runtime>::people_airdrops_context()
	}
}

parameter_types! {
	/// Controls the ring size for the people members collection, used for anonymous ring VRF
	/// proofs. `R2e9` maps to the small Bandersnatch ring setting. The underlying `2^9`
	/// domain reserves 257 slots for proof-system overhead (blinding and internal rows),
	/// so the effective member capacity is 255.
	pub const MembersFlexibleRingExponent: indiv_support::traits::RingExponent =
		indiv_support::traits::RingExponent::R2e9;
	pub const RecyclerRingExponent: indiv_support::traits::RingExponent =
		indiv_support::traits::RingExponent::R2e10;
	pub const PaidUnloadTokenRingExponent: indiv_support::traits::RingExponent =
		indiv_support::traits::RingExponent::R2e10;
	/// The owner of the people collection. This is set to the people pallet's own location.
	pub PeopleCollectionOwner: Location = Location::new(0, [PalletInstance(104)]);
	/// The owner of the lite people collection. This matches the `PeopleLite` pallet index.
	pub LitePeopleCollectionOwner: Location = Location::new(0, [PalletInstance(105)]);
	pub const LitePeopleRingExponent: indiv_support::traits::RingExponent =
		indiv_support::traits::RingExponent::R2e9;
	pub const LitePeopleOnboardingSize: u32 = 3;
	/// Pallet identifier used to derive the account that receives lite-person registration fees.
	pub const LitePeoplePotId: PalletId = PalletId(*b"plitefee");
	pub const ChunkPageSize: u32 = 255;
	/// Self-inclusion delay: 60 minutes.
	pub const SelfInclusionDelayValue: u64 = 3600;
}

impl indiv_pallet_chunks_manager::Config for Runtime {
	type WeightInfo = indiv_pallet_chunks_manager::weights::SubstrateWeight<Runtime>;
	type Chunk = <BandersnatchVrfVerifiable as GenerateVerifiable>::StaticChunk;
	type PageSize = ChunkPageSize;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = benchmark_utils::ChunksManagerBenchHelper;
}

impl indiv_pallet_members::Config for Runtime {
	type WeightInfo = indiv_pallet_members::weights::SubstrateWeight<Runtime>;
	type Crypto = BandersnatchVrfVerifiable;
	type Location = staging_xcm::v5::Location;
	type ChunksManager = ChunksManager;
	type Clock = RuntimeClock;
	type MaxCollections = ConstU32<100>;
	type OnboardingQueuePageSize = ConstU32<255>;
	type MaxFlexibleRingExponent = MembersFlexibleRingExponent;
	type RingBuildingMemberLimit = ConstU32<100>;
	/// 10 minutes in seconds for old root retention.
	type OldRootRetentionDuration = ConstU64<600>;
	type OnRingRootChange = MembersNotifier;
	type OffchainWorkerInterval = ConstU32<1>;
	type ManagerOrigin = EnsureRoot<AccountId>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = benchmark_utils::MembersBenchHelper;
}

impl indiv_pallet_people::Config for Runtime {
	type WeightInfo = indiv_pallet_people::weights::SubstrateWeight<Runtime>;
	type MemberService = Members;
	type Clock = RuntimeClock;
	type RingExponent = MembersFlexibleRingExponent;
	type CollectionOwner = PeopleCollectionOwner;
	type AccountContexts = AccountContexts;
	type OnboardingQueuePageSize = ConstU32<30>;
	type StaleAliasCleanupInterval = StaleAliasCleanupInterval;
	type SelfInclusionDelay = SelfInclusionDelayValue;
	type ManagerOrigin = EnsureRoot<AccountId>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = benchmark_utils::PeopleBenchHelper;
}

impl indiv_pallet_dummy_dim::Config for Runtime {
	type WeightInfo = indiv_pallet_dummy_dim::weights::SubstrateWeight<Runtime>;
	type UpdateOrigin = EnsureRoot<AccountId>;
	type MaxPersonBatchSize = ConstU32<1000>;
	type People = People;
}

#[cfg(feature = "runtime-benchmarks")]
pub mod benchmark_utils {
	use super::*;
	use alloc::vec::Vec;
	use frame_support::{
		pallet_prelude::PalletInfoAccess,
		traits::fungibles::{Create, Inspect},
	};
	use indiv_support::genesis::ring_verifier_builder_params;
	use verifiable::ring::RingDomainSize;

	pub fn member_from_seed(
		seed: u64,
	) -> <BandersnatchVrfVerifiable as GenerateVerifiable>::Member {
		let mut entropy = [0u8; 32];
		entropy[..8].copy_from_slice(&seed.to_le_bytes()[..]);
		let secret = BandersnatchVrfVerifiable::new_secret(entropy);
		BandersnatchVrfVerifiable::member_from_secret(&secret)
	}

	pub fn ensure_external_asset_exists() {
		if !Assets::asset_exists(ExternalAssetId::get()) {
			<Assets as Create<_>>::create(
				ExternalAssetId::get(),
				ParaId::new(<Assets as PalletInfoAccess>::index() as u32).into_account_truncating(),
				true,
				1u32.into(),
			)
			.expect("Failed to create asset");
		}
	}

	pub fn initialize_chunks(
		domain_size: RingDomainSize,
	) -> Vec<<BandersnatchVrfVerifiable as GenerateVerifiable>::StaticChunk> {
		ring_verifier_builder_params(domain_size)
	}

	pub struct ChunksManagerBenchHelper;

	impl
		indiv_pallet_chunks_manager::BenchmarkHelper<
			<BandersnatchVrfVerifiable as GenerateVerifiable>::StaticChunk,
		> for ChunksManagerBenchHelper
	{
		fn chunk_page() -> Vec<<BandersnatchVrfVerifiable as GenerateVerifiable>::StaticChunk> {
			let chunks = ring_verifier_builder_params(RingDomainSize::Domain16);
			chunks.into_iter().take(ChunkPageSize::get() as usize).collect()
		}
	}

	pub struct MembersBenchHelper;

	impl
		indiv_pallet_members::BenchmarkHelper<
			<BandersnatchVrfVerifiable as GenerateVerifiable>::StaticChunk,
		> for MembersBenchHelper
	{
		fn initialize_chunks(
			ring_size: indiv_support::traits::RingExponent,
		) -> Vec<<BandersnatchVrfVerifiable as GenerateVerifiable>::StaticChunk> {
			let domain_size: RingDomainSize =
				ring_size.try_into().expect("ring_size should be convertible to RingDomainSize");
			ring_verifier_builder_params(domain_size)
		}
		fn set_time(now: core::time::Duration) {
			pallet_timestamp::Now::<Runtime>::put(now.as_millis() as u64);
		}
		fn set_valid_time() {
			let duration = core::time::Duration::from_secs(5);
			pallet_timestamp::Now::<Runtime>::put(duration.as_millis() as u64);
		}
	}

	pub struct PeopleBenchHelper;

	impl
		indiv_pallet_people::BenchmarkHelper<
			<BandersnatchVrfVerifiable as GenerateVerifiable>::StaticChunk,
		> for PeopleBenchHelper
	{
		fn valid_account_context() -> Context {
			indiv_pallet_mob_rule::MOB_CONTEXT
		}

		fn worst_case_account_context() -> Context {
			indiv_pallet_resources::Pallet::<Runtime>::resources_context()
		}

		fn initialize_chunks() -> Vec<<BandersnatchVrfVerifiable as GenerateVerifiable>::StaticChunk>
		{
			initialize_chunks(RingDomainSize::Domain11)
		}
	}

	pub struct ResourcesBenchHelper;

	impl indiv_pallet_resources::benchmarking::BenchmarkHelper<Runtime> for ResourcesBenchHelper {
		fn set_time(now: core::time::Duration) {
			pallet_timestamp::Now::<Runtime>::put(now.as_millis() as u64);
		}

		/// Signs with sr25519 through the host keystore. The fixed seed derives the same key on
		/// every call, so a benchmark that signs after looking up the account signs for that
		/// account.
		fn sign_message(message: &[u8]) -> (sp_runtime::AccountId32, MultiSignature) {
			use sp_io::crypto::{sr25519_generate, sr25519_sign};
			use sp_runtime::traits::IdentifyAccount;
			let public = sr25519_generate(0.into(), Some(b"//ResourcesBenchHelper".to_vec()));
			let account = sp_runtime::MultiSigner::Sr25519(public).into_account();
			let signature = sr25519_sign(0.into(), &public, message)
				.expect("the benchmark keystore signs with a key it generated; qed");
			(account, MultiSignature::Sr25519(signature))
		}
	}

	pub struct MembersNotifierBenchHelper;

	impl indiv_pallet_members_notifier::benchmarking::BenchmarkHelper<Runtime>
		for MembersNotifierBenchHelper
	{
		fn init() {
			// Timestamp must exceed ReplayCooldownSeconds (60s) so
			// request_replay benchmark passes the cooldown check.
			pallet_timestamp::Now::<Runtime>::put(120_000u64);

			// Opens the channels of `NoHrmpChannels`, so that the benchmarks that send XCM succeed.
			BenchmarkChannelMessageSize::set(&Some(100_000));
		}

		fn setup_ring_roots(count: u32) {
			use indiv_support::traits::{Identifier, RingExponent, RingMode};
			use verifiable::ring::RingDomainSize;

			// Creating a valid intermediate and root using the smallest domain size.
			let intermediate = BandersnatchVrfVerifiable::start_members(RingDomainSize::Domain11);
			let root = BandersnatchVrfVerifiable::finish_members(intermediate.clone());

			// Matching the test_identifier helper from the notifier benchmarking module.
			fn test_identifier(index: u32) -> Identifier {
				let mut id = [0u8; 32];
				id[..4].copy_from_slice(&index.to_be_bytes());
				id
			}
			assert_eq!(
				test_identifier(0xDEADBEEF),
				hex_literal::hex!(
					"deadbeef00000000000000000000000000000000000000000000000000000000"
				),
				"test_identifier drifted — sync with pallets/members-notifier/src/benchmarking.rs",
			);

			// Populating ring roots for all identifiers that benchmarks may reference.
			// Benchmarks spread pending updates across MaxCollections identifiers.
			let max_collections =
				<Runtime as indiv_pallet_members_notifier::Config>::MaxCollections::get();
			for coll in 0..max_collections {
				let identifier = test_identifier(coll);
				// `RingRootsProvider` reports no roots for an identifier without a collection.
				indiv_pallet_members::Collections::<Runtime>::insert(
					identifier,
					indiv_pallet_members::types::CollectionInfo {
						owner: indiv_pallet_members::types::CollectionOwner::External(
							PeopleCollectionOwner::get(),
						),
						mode: RingMode::Flexible,
						// `R2e9` has the `Domain11` domain of the roots below.
						ring_size: RingExponent::R2e9,
						self_inclusion_delay: None,
					},
				);
				for i in 0..count {
					let ring_root = indiv_pallet_members::RingRoot::<Runtime> {
						root: root.clone(),
						revision: 0,
						intermediate: intermediate.clone(),
					};
					indiv_pallet_members::Root::<Runtime>::insert(identifier, i, ring_root);
				}
				indiv_pallet_members::CurrentRingIndex::<Runtime>::insert(identifier, count - 1);
			}
		}

		fn set_max_message_size(size: u32) {
			// The channels of `NoHrmpChannels` share one message size. Shrinking it triggers the
			// worst-case chunking path in `send_batch`.
			BenchmarkChannelMessageSize::set(&Some(size));
		}
	}
}

parameter_types! {
	pub const MobRulePotId: PalletId = PalletId(*b"MobRwrds");
	pub const MinTurnoutPercentage: Percent = Percent::from_percent(10);
	pub const VotingPenaltyDuration: BlockNumber = DAYS;
	pub const OffchainWorkInterval: BlockNumber = 5 * MINUTES;
	pub const MinimumVoterThreshold: u32 = 3;
}

impl indiv_pallet_mob_rule::Config for Runtime {
	type WeightInfo = indiv_pallet_mob_rule::weights::SubstrateWeight<Runtime>;
	type Currency = FungibleExternalAsset;
	type CurrencyLocationInfo = ExternalAssetLocation;
	type Clock = RuntimeClock;
	type EnsurePerson = indiv_pallet_people::EnsurePersonalAliasInContext<Runtime>;
	type MaxVoteClaimDuration = ConstU64<86_400>;
	type MinCaseDuration = ConstU32<{ 10 * 60 }>;
	type MaxVotingDuration = ConstU32<{ 20 * 60 }>;
	type MinTurnoutNominal = ConstU32<1>;
	type MinTurnoutPercentage = MinTurnoutPercentage;
	type MaxPayoutRoundSchedules = ConstU32<5>;
	type VotingPenaltyDuration = VotingPenaltyDuration;
	type InterventionOrigin = EnsureRoot<AccountId>;
	type PotId = MobRulePotId;
	type MaxVotesClaimable = ConstU32<10>;
	type OffchainWorkInterval = OffchainWorkInterval;
	type CleanVotesBatchSize = ConstU32<1000>;
	type VotesOpenForClaimsDuration = ConstU32<{ 10 * 60 }>;
	type MinimumVoterThreshold = MinimumVoterThreshold;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = MobRuleBenchHelper;
}

#[cfg(feature = "runtime-benchmarks")]
pub struct MobRuleBenchHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_mob_rule::benchmarking::BenchmarkHelper<Runtime> for MobRuleBenchHelper {
	fn set_valid_time() {
		// Needed to allow for all time-based constraints.
		// Max voting duration (20 minutes) + Max claim duration (86_400s == 24h) + buffer.
		let sufficient_time = (20 * 60 + 86_400 + 3600) * 1000u64; // in ms
		pallet_timestamp::Now::<Runtime>::put(sufficient_time);
	}

	fn setup_currency() {
		benchmark_utils::ensure_external_asset_exists();
	}
}

parameter_types! {
	pub const ProofOfInkBaseDeposit: Balance = 100 * CENTS;
	pub const ProofOfInkByteDeposit: Balance = CENTS;
	pub const ProofOfInkHoldReason: RuntimeHoldReason =
		RuntimeHoldReason::ProofOfInk(indiv_pallet_proof_of_ink::HoldReason::ProofOfInk);
	pub const ProofOfInkPotId: PalletId = PalletId(*b"PoIPot__");
}

#[cfg(feature = "runtime-benchmarks")]
pub struct PoIBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_proof_of_ink::BenchmarkHelper<Runtime> for PoIBenchmarkHelper {
	fn create_tickets(seed: u64) -> BoundedVec<ReferralTicket<AccountId>, ConstU32<10>> {
		let (_, ticket) = Self::create_ticket(seed);

		BoundedVec::<ReferralTicket<AccountId>, ConstU32<10>>::try_from(vec![ReferralTicket {
			ticket,
		}])
		.expect("one ticket is within the bound of ten; qed")
	}

	fn create_ticket(seed: u64) -> (MultiSigner, AccountId) {
		use sp_core::Pair;
		use sp_runtime::traits::IdentifyAccount;
		let mut entropy = [0u8; 32];
		entropy[..8].copy_from_slice(&seed.to_le_bytes()[..]);
		let pair = sp_core::ed25519::Pair::from_seed(&entropy);
		let account = pair.public().into_account().into();
		let signer: MultiSigner = pair.public().into();
		(signer, account)
	}

	fn sign(seed: u64, msg: &[u8]) -> MultiSignature {
		let mut entropy = [0u8; 32];
		entropy[..8].copy_from_slice(&seed.to_le_bytes()[..]);
		// sp-core doesn't expose the signing for the runtime, so we use the underlying library
		let secret = ed25519_zebra::SigningKey::from(entropy);
		sp_core::ed25519::Signature::from_raw(secret.sign(msg).into()).into()
	}

	fn build_person_origin(personal_id: PersonalId) -> RuntimeOrigin {
		indiv_pallet_people::Origin::PersonalIdentity(personal_id).into()
	}

	fn setup_currency() {
		benchmark_utils::ensure_external_asset_exists();
	}
}

impl indiv_pallet_proof_of_ink::Config for Runtime {
	type WeightInfo = indiv_pallet_proof_of_ink::weights::SubstrateWeight<Runtime>;
	type Deposit = HoldConsideration<
		AccountId,
		Balances,
		ProofOfInkHoldReason,
		LinearStoragePrice<ProofOfInkBaseDeposit, ProofOfInkByteDeposit, Balance>,
	>;
	type People = People;
	type EnsurePerson = indiv_pallet_people::EnsurePersonalIdentity<Runtime>;
	type TicketSignature = MultiSignature;
	type TicketPublic = MultiSigner;
	type Ticket = AccountId;
	type Oracle = MobRule;
	type Randomness = SubjectBlockRandommess<Runtime>;
	// There is no Bulletin chain to store on, so this allocates no storage.
	type DataStore = ();
	type MaxActiveReferrals = ConstU32<10>;
	type MaxRetryAttempts = ConstU32<1>;
	type MaxReimbursementValues = ConstU32<50>;
	type Currency = FungibleExternalAsset;
	type PotId = ProofOfInkPotId;
	type InvitationsOrigin = EnsureRoot<Self::AccountId>;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	type Crypto = BandersnatchVrfVerifiable;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = PoIBenchmarkHelper;
}

parameter_types! {
	pub const ScorePotId: PalletId = PalletId(*b"scorepot");
}

#[cfg(feature = "runtime-benchmarks")]
pub struct ScoreBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_score::benchmarking::BenchmarkHelper<Runtime> for ScoreBenchmarkHelper {
	fn create_member(seed: u64) -> indiv_pallet_score::MemberOf<Runtime> {
		benchmark_utils::member_from_seed(seed)
	}
	fn setup_currency() {
		benchmark_utils::ensure_external_asset_exists();
	}
}

impl indiv_pallet_score::Config for Runtime {
	type WeightInfo = indiv_pallet_score::weights::SubstrateWeight<Runtime>;
	type Suffix = NetworkSuffix;
	type EnsurePerson = indiv_pallet_people::EnsurePersonalAliasInContext<Runtime>;
	type ScorePotId = ScorePotId;
	type Currency = FungibleExternalAsset;
	type CurrencyLocationInfo = ExternalAssetLocation;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	type MaxPayoutRoundSchedules = ConstU32<10>;
	type OffchainWorkInterval = ConstU32<2>;
	type People = People;
	type Crypto = BandersnatchVrfVerifiable;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = ScoreBenchmarkHelper;
}

parameter_types! {
	pub const PlayDepositReason: RuntimeHoldReason =
		RuntimeHoldReason::Game(indiv_pallet_game::HoldReason::PlayDeposit);
	pub GameAirdropSource: AccountId = PalletId(*b"pop/gads").into_account_truncating();
}

/// The play deposit of storage version 2 of the game, which the game's migration to version 3
/// releases.
///
/// This runtime never held this deposit and runs no such migration. Only the benchmark helper of
/// the game names it.
pub type V2PlayDeposit = HoldConsideration<
	AccountId,
	Balances,
	PlayDepositReason,
	sp_runtime::traits::Identity,
	Balance,
>;

impl indiv_pallet_game::Config for Runtime {
	const TESTNET: bool = true;
	type WeightInfo = indiv_pallet_game::weights::SubstrateWeight<Runtime>;
	// The game benchmarks sweep `1..=MaxGroupSize` and `1..=MaxRounds` for their linear
	// regressions. The production bounds (6/3) are too small to fit accurate per-player and
	// per-round slopes, so the benchmarking build widens them to 10. The fitted weight
	// formulas stay valid at the production bounds, which only interpolate within the measured
	// range.
	#[cfg(not(feature = "runtime-benchmarks"))]
	type MaxGroupSize = ConstU32<6>;
	#[cfg(feature = "runtime-benchmarks")]
	type MaxGroupSize = ConstU32<10>;
	type UnixTime = RuntimeClock;
	#[cfg(not(feature = "runtime-benchmarks"))]
	type MaxRounds = ConstU32<3>;
	#[cfg(feature = "runtime-benchmarks")]
	type MaxRounds = ConstU32<10>;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	type EnsureLiteAlias = indiv_pallet_people_lite::EnsureLiteAliasInContext<Runtime>;
	type NonPlayingKickoutTime = ConstU32<{ 90 * DAYS }>;
	type MaxGameSchedules = ConstU32<12>;
	type MaxAttendanceHistoryDepth = ConstU32<12>;
	type NftClaimCredits = NftCredits;
	type MaxTenureThresholds = MaxTenureThresholds;
	type DefaultTenureThresholds = DefaultTenureThresholds;
	type DefaultPhaseDurations = GamePhaseDurations;
	// Two jumps of the block timestamp. That covers the fewest steps a phase needs:
	// `end_registration` then one `advance_shuffle` for the shuffle, `end_reporting` then two
	// `process_players` for the player process.
	type MinStepPhaseDuration = ConstU32<{ 2 * (SLOT_DURATION / 1_000) as u32 }>;
	type AccountSignature = Signature;
	type PlayerStatementLimit = PlayerStatementLimit;
	type PeopleVoteWeight = ConstUint<2>;
	type CandidateVoteWeight = ConstUint<1>;
	type MinGroupSize = ConstUint<1>;
	type AirdropAssetId = <Runtime as pallet_assets::Config<Instance1>>::AssetId;
	type AirdropAssetBalance = Balance;
	type Airdrop = Airdrop;
	type AirdropSource = GameAirdropSource;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = GamePalletBenchmarkHelper;
}

/// What the credits benchmarks cannot set up themselves: only the runtime knows how its HRMP
/// channels are made.
#[cfg(feature = "runtime-benchmarks")]
pub struct NftCreditsBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_nft_credits::benchmarking::BenchmarkHelper for NftCreditsBenchmarkHelper {
	fn set_unix_time(secs: u64) {
		// `pallet_timestamp` holds the clock in milliseconds, and its `set` is an inherent, so this
		// writes the value straight to storage.
		pallet_timestamp::Now::<Runtime>::put(secs.saturating_mul(1_000));
	}

	fn open_nft_claims_channel(max_message_size: u32) {
		// Opens the channels of `NoHrmpChannels` with this message size.
		BenchmarkChannelMessageSize::set(&Some(max_message_size));
	}
}

impl indiv_pallet_nft_credits::Config for Runtime {
	type WeightInfo = indiv_pallet_nft_credits::weights::SubstrateWeight<Runtime>;
	type XcmRouter = NoopXcmSender;
	type NftClaimsParaId = NextAssetHubParaId;
	// Matches the `NftClaims` index in this runtime.
	type NftClaimsPalletIndex = ConstU8<124>;
	type ChannelInfo = NoHrmpChannels;
	type MaxQueuedCreditTrees = ConstU32<256>;
	type MaxCreditTreesPerMessage = ConstU32<32>;
	type ReplayCooldownSeconds = ConstU64<60>;
	type NftClaimsRemoteWeight = NftClaimsRemoteWeight;
	type MaxCreditBlocksPerClaimant = ConstU32<256>;
	type AwardRetentionTtl = ClaimsChainTreeTtl;
	type EnsureClaimsChainOrigin = EnsureClaimsChainSibling;
	type MaxTreeDeletionsPerMessage = ConstU32<64>;
	type ClaimsChainTreeTtl = ClaimsChainTreeTtl;
	type MaxRootsPerSweep = ConstU32<64>;
	type MaxAwardBlocksPerSweep = ConstU32<8>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = NftCreditsBenchmarkHelper;
}

parameter_types! {
	pub const ClaimsChainTreeTtl: u64 = 90 * 24 * 60 * 60;
	/// The tenure credits a player earns in one game at most. Each takes a credit slot after the
	/// game's 18 report slots, out of the 128 a claimant has per game.
	pub const MaxTenureThresholds: u32 = 8;
	pub DefaultTenureThresholds: BoundedVec<indiv_pallet_game::GamesAttended, MaxTenureThresholds> =
		BoundedVec::truncate_from(vec![0, 1, 2, 4, 8, 13]);
}

/// Origin check for the parachain the credit trees are delivered to. Only that chain may name the
/// roots this chain deletes.
pub struct EnsureClaimsChainSibling;
impl frame_support::traits::EnsureOrigin<RuntimeOrigin> for EnsureClaimsChainSibling {
	type Success = ();

	fn try_origin(o: RuntimeOrigin) -> Result<Self::Success, RuntimeOrigin> {
		let claims_chain = <Runtime as indiv_pallet_nft_credits::Config>::NftClaimsParaId::get();
		match o.clone().into() {
			Ok(parachains_origin::Origin::Parachain(id)) if id == claims_chain => Ok(()),
			_ => Err(o),
		}
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn try_successful_origin() -> Result<RuntimeOrigin, ()> {
		let claims_chain = <Runtime as indiv_pallet_nft_credits::Config>::NftClaimsParaId::get();
		Ok(parachains_origin::Origin::Parachain(claims_chain).into())
	}
}

parameter_types! {
	pub const HonourPointFreezeDuration: indiv_pallet_honour::Seconds = 24 * 60 * 60;
	pub const HonourCallMortality: indiv_pallet_honour::Seconds = 5 * 60;
}

#[cfg(feature = "runtime-benchmarks")]
pub struct HonourBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_honour::benchmarking::BenchmarkHelper<Runtime> for HonourBenchmarkHelper {
	fn set_time(now: indiv_pallet_honour::Seconds) {
		pallet_timestamp::Now::<Runtime>::put(now.saturating_mul(1_000));
	}

	fn seed_and_create_proof(
		contexts: &[Context],
		message: &[u8],
	) -> indiv_pallet_honour::RingProofOf<Runtime> {
		use alloc::{vec, vec::Vec};
		use indiv_support::traits::{AppendOnlyMembers, RingMode};
		use verifiable::ring::RingDomainSize;

		let ring_exponent = <Runtime as indiv_pallet_people::Config>::RingExponent::get();
		let ring_index: RingIndex = 0;

		// Build a one-member people ring in the configured member service. Mirrors the targeted
		// setup used by `indiv_pallet_people`'s own proof benchmarks (`create_collection` +
		// `add_members` + `onboard_all_and_build_ring`) rather than the full `process_maintenance`
		// sweep, which is heavier and runs once per benchmark repeat.
		Members::create_collection(
			PeopleCollectionOwner::get(),
			indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
			1,
			RingMode::Flexible,
			ring_exponent,
			None,
		)
		.expect("benchmark: people collection must be created");

		let secret = BandersnatchVrfVerifiable::new_secret(sp_crypto_hashing::twox_256(
			b"honour-bench-voter",
		));
		let member = BandersnatchVrfVerifiable::member_from_secret(&secret);

		Members::add_members(indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER, vec![member])
			.expect("benchmark: ring member must be added");
		Members::initialize_chunks(ring_exponent);
		Members::onboard_all_and_build_ring(
			indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
			ring_index,
		)
		.expect("benchmark: people ring must be built");

		// Open a commitment against the ring members the member service just baked in.
		let ring_members =
			Members::ring_members(indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER, ring_index);
		let domain: RingDomainSize =
			ring_exponent.try_into().expect("people ring exponent maps to a domain size");
		let commitment = BandersnatchVrfVerifiable::open(domain, &member, ring_members.into_iter())
			.expect("benchmark: commitment must open");

		let contexts: Vec<&[u8]> = contexts.iter().map(|c| &c[..]).collect();
		let (proof, _) = BandersnatchVrfVerifiable::create_multi_context(
			commitment, &secret, &contexts, message,
		)
		.expect("benchmark: proof creation must succeed");
		proof
	}
}

impl indiv_pallet_honour::Config for Runtime {
	type WeightInfo = indiv_pallet_honour::weights::SubstrateWeight<Runtime>;
	type MemberService = Members;
	type Clock = Timestamp;
	type PointFreezeDuration = HonourPointFreezeDuration;
	type CallMortality = HonourCallMortality;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = HonourBenchmarkHelper;
}

parameter_types! {
	pub const AirdropPalletId: PalletId = PalletId(*b"pop/adrp");
}

impl indiv_pallet_airdrop::Config for Runtime {
	type WeightInfo = indiv_pallet_airdrop::weights::SubstrateWeight<Runtime>;
	type MemberService = Members;
	type Suffix = NetworkSuffix;
	type Fungibles = AssetsWithHolder;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	type PalletId = AirdropPalletId;
	type UnixTime = RuntimeClock;
	type Randomness = ParentHashRandomness;
	type AccountIdToPublic = AccountIdToSr25519Public;
	type ClearLimit = ConstU32<100>;
	type DrawLimit = ConstU32<100>;
	type OffchainWorkerInterval = ConstU32<1>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = AirdropBenchmarkHelper;
}

/// Direct byte-level reinterpretation of an `AccountId32` as an sr25519 public key.
pub struct AccountIdToSr25519Public;
impl sp_runtime::traits::TryConvert<AccountId, sp_core::sr25519::Public>
	for AccountIdToSr25519Public
{
	fn try_convert(account: AccountId) -> Result<sp_core::sr25519::Public, AccountId> {
		let raw: [u8; 32] = account.clone().into();
		Ok(sp_core::sr25519::Public::from_raw(raw))
	}
}

#[cfg(feature = "runtime-benchmarks")]
pub struct AirdropBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_airdrop::benchmarking::BenchmarkHelper<Runtime> for AirdropBenchmarkHelper {
	fn set_unix_time(now: core::time::Duration) {
		pallet_timestamp::Now::<Runtime>::put(now.as_millis() as u64);
	}

	fn create_asset_id_parameter(
		id: u32,
	) -> <Runtime as pallet_assets::Config<Instance1>>::AssetId {
		// Ensure the asset exists so the airdrop pallet's pot can hold/transfer.
		use frame_support::traits::fungibles::Create;
		if !<Assets as frame_support::traits::fungibles::Inspect<AccountId>>::asset_exists(id) {
			let owner: AccountId = ParaId::new(PEOPLE_ID).into_account_truncating();
			<Assets as Create<AccountId>>::create(id, owner, true, 1u32.into())
				.expect("create asset for airdrop bench");
		}
		id
	}

	fn build_membership_proof(
		context: &indiv_support::traits::Context,
		message: &[u8],
		member_seed: u32,
	) -> (indiv_pallet_airdrop::ProofOf<Runtime>, indiv_support::traits::Alias) {
		use indiv_support::{
			crypto::BandersnatchSuite,
			genesis::ring_verifier_builder_params,
			traits::{RingMode, PEOPLE_IDENTIFIER},
		};
		use verifiable::ring::RingDomainSize;

		type Crypto = BandersnatchVrfVerifiable;

		let ring_exponent = MembersFlexibleRingExponent::get();
		let domain: RingDomainSize =
			ring_exponent.try_into().expect("RingExponent → RingDomainSize");
		let chunks = ring_verifier_builder_params::<BandersnatchSuite>(domain);

		let mut entropy = [0u8; 32];
		entropy[..4].copy_from_slice(&member_seed.to_le_bytes());
		let secret = Crypto::new_secret(entropy);
		let member = Crypto::member_from_secret(&secret);

		// Build a single-member ring with `member`. The resulting `members` value is the on-chain
		// ring root we seed below so verification at `(PEOPLE_IDENTIFIER, ring=0, rev=0)` succeeds.
		let mut intermediate = Crypto::start_members(domain);
		Crypto::push_members(&mut intermediate, core::iter::once(member), |range| {
			Ok(chunks[range].to_vec())
		})
		.expect("push_members for single bench member");
		let members = Crypto::finish_members(intermediate.clone());

		// Seed the Members pallet so `verify_membership(PEOPLE_IDENTIFIER, 0, 0, ...)`
		// works.
		if indiv_pallet_members::Collections::<Runtime>::get(PEOPLE_IDENTIFIER).is_none() {
			indiv_pallet_members::Collections::<Runtime>::insert(
				PEOPLE_IDENTIFIER,
				indiv_pallet_members::types::CollectionInfo {
					owner: indiv_pallet_members::types::CollectionOwner::External(
						PeopleCollectionOwner::get(),
					),
					mode: RingMode::Flexible,
					ring_size: ring_exponent,
					self_inclusion_delay: Some(SelfInclusionDelayValue::get()),
				},
			);
		}
		indiv_pallet_members::Root::<Runtime>::insert(
			PEOPLE_IDENTIFIER,
			0u32,
			indiv_pallet_members::types::RingRoot {
				root: members.clone(),
				revision: 0,
				intermediate,
			},
		);

		let commitment =
			Crypto::open(domain, &member, core::iter::once(member)).expect("open commitment");
		let (proof, _aliases) =
			Crypto::create_multi_context(commitment, &secret, &[&context[..]], message)
				.expect("create membership proof");
		let alias = Crypto::alias_in_context(&secret, &context[..]).expect("alias_in_context");
		(proof, alias)
	}

	fn account_keypair_for(seed: u32) -> (AccountId, sp_core::sr25519::Pair) {
		use sp_core::Pair as _;
		use sp_runtime::traits::IdentifyAccount;
		let mut entropy = [0u8; 32];
		entropy[..4].copy_from_slice(&seed.to_le_bytes());
		let pair = sp_core::sr25519::Pair::from_seed(&entropy);
		let account_id: AccountId = MultiSigner::Sr25519(pair.public()).into_account();
		(account_id, pair)
	}
}

impl indiv_pallet_people_airdrops::Config for Runtime {
	type WeightInfo = indiv_pallet_people_airdrops::weights::SubstrateWeight<Runtime>;
	type Suffix = NetworkSuffix;
	type EnsurePerson = indiv_pallet_people::EnsurePersonalAliasInContext<Runtime>;
	type AirdropAssetId = <Runtime as pallet_assets::Config<Instance1>>::AssetId;
	type AirdropAssetBalance = Balance;
	type Airdrop = Airdrop;
	type ManagerOrigin = EnsureRoot<Self::AccountId>;
	type PrizeSource = PeopleAirdropsPrizeSource;
	type Randomness = ParentHashRandomness;
	type UnixTime = RuntimeClock;
	type MaxScheduleBatch = ConstU32<16>;
	type MaxRegisterBatch = ConstU32<16>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = PeopleAirdropsBenchmarkHelper;
}

/// Benchmark hooks for the people-airdrops pallet: places draws into lifecycle phases by writing
/// the airdrop pallet's storage directly, since the `Airdrop` trait deliberately cannot.
#[cfg(feature = "runtime-benchmarks")]
pub struct PeopleAirdropsBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_people_airdrops::benchmarking::BenchmarkHelper<Runtime>
	for PeopleAirdropsBenchmarkHelper
{
	fn fund_prize_source(
		source: &AccountId,
		draws: u32,
	) -> alloc::vec::Vec<indiv_pallet_people_airdrops::AirdropEventInfoOf<Runtime>> {
		use frame_support::traits::fungibles::Mutate;
		use indiv_pallet_airdrop::{benchmarking::BenchmarkHelper as _, pallet::SupportedAssets};
		const BENCH_ASSET_BASE: u32 = 42;
		const BENCH_PRIZE: Balance = 1_000;
		// `UnixTime::now` is read on the claim path; make sure it is past genesis.
		if pallet_timestamp::Now::<Runtime>::get() == 0 {
			Self::set_unix_time(1);
		}
		let pot = indiv_pallet_airdrop::Pallet::<Runtime>::airdrop_pot_id();
		// One distinct asset per draw so a batch schedule touches distinct asset storage per draw
		// (see the `BenchmarkHelper` trait doc).
		(0..draws)
			.map(|i| {
				let asset_id =
					AirdropBenchmarkHelper::create_asset_id_parameter(BENCH_ASSET_BASE + i);
				// Mirror `enable_asset`: mark the asset supported and keep the pot's asset account
				// alive.
				if !SupportedAssets::<Runtime>::contains_key(&asset_id) {
					Assets::mint_into(asset_id, &pot, 1).expect("fund pot ed");
					SupportedAssets::<Runtime>::insert(&asset_id, 1u128);
				}
				Assets::mint_into(asset_id, source, BENCH_PRIZE).expect("fund prize source");
				indiv_pallet_people_airdrops::AirdropEventInfoOf::<Runtime> {
					product_name: Default::default(),
					prize: indiv_pallet_airdrop::types::AirdropPrize {
						asset_id,
						asset_amount: BENCH_PRIZE,
						max_winners: 1,
						winner_cap: sp_runtime::Permill::one(),
					},
					registration_starts: 100,
					draw_time: 200,
					end_time: 300,
				}
			})
			.collect()
	}

	fn open_registration(event_id: &indiv_pallet_airdrop::types::EventId) {
		indiv_pallet_airdrop::pallet::Events::<Runtime>::mutate(event_id, |event| {
			if let Some(event) = event {
				event.status =
					indiv_pallet_airdrop::types::Status::Registering { total_participants: 0 };
			}
		});
	}

	fn start_claiming(event_id: &indiv_pallet_airdrop::types::EventId) {
		use indiv_pallet_airdrop::pallet::{Registrations, Winners};
		let registrations =
			Registrations::<Runtime>::iter_prefix(event_id).collect::<alloc::vec::Vec<_>>();
		for (slot, entry) in &registrations {
			Winners::<Runtime>::insert(event_id, entry.clone(), *slot);
		}
		indiv_pallet_airdrop::pallet::Events::<Runtime>::mutate(event_id, |event| {
			if let Some(event) = event {
				event.status = indiv_pallet_airdrop::types::Status::Claiming {
					total_participants: registrations.len() as u32,
					effective_winners: registrations.len() as u32,
					claimed: 0,
				};
			}
		});
	}

	fn count_registrations(event_id: &indiv_pallet_airdrop::types::EventId) -> u32 {
		indiv_pallet_airdrop::pallet::Registrations::<Runtime>::iter_prefix(event_id).count() as u32
	}

	fn count_winners(event_id: &indiv_pallet_airdrop::types::EventId) -> u32 {
		indiv_pallet_airdrop::pallet::Winners::<Runtime>::iter_prefix(event_id).count() as u32
	}

	fn set_unix_time(now_secs: u64) {
		pallet_timestamp::Now::<Runtime>::put(now_secs * 1_000);
	}
}

#[cfg(feature = "runtime-benchmarks")]
pub struct GamePalletBenchmarkHelper {}

#[cfg(feature = "runtime-benchmarks")]
impl GamePalletBenchmarkHelper {
	fn sign(seed: u64, msg: &[u8]) -> Signature {
		let mut entropy = [0u8; 32];
		entropy[..8].copy_from_slice(&seed.to_le_bytes()[..]);
		// sp-core doesn't expose the signing for the runtime, so we use the underlying library
		let secret = ed25519_zebra::SigningKey::from(entropy);
		sp_core::ed25519::Signature::from_raw(secret.sign(msg).into()).into()
	}

	fn create_account_id(seed: u64) -> AccountId {
		use sp_core::Pair;
		use sp_runtime::traits::IdentifyAccount;
		let mut entropy = [0u8; 32];
		entropy[..8].copy_from_slice(&seed.to_le_bytes()[..]);
		let pair = sp_core::ed25519::Pair::from_seed(&entropy);
		pair.public().into_account().into()
	}
}

#[cfg(feature = "runtime-benchmarks")]
impl
	indiv_pallet_game::BenchmarkHelper<
		Signature,
		AccountId,
		<Runtime as pallet_assets::Config<Instance1>>::AssetId,
	> for GamePalletBenchmarkHelper
{
	type V2PlayDepositFootprint = Balance;
	type V2PlayDeposit = V2PlayDeposit;

	fn create_account(seed: u64) -> AccountId {
		Self::create_account_id(seed)
	}

	fn sign_account(seed: u64, msg: &[u8]) -> Signature {
		Self::sign(seed, msg)
	}

	fn set_valid_time() {
		// `Timestamp::set_timestamp` runs the slot check of Babe, so this writes the value straight
		// to storage as `set_time` does.
		pallet_timestamp::Now::<Runtime>::put(1u64);
	}

	fn set_time(now: core::time::Duration) {
		// We don't call `set_timestamp` directly because it runs the slot check of Babe.
		pallet_timestamp::Now::<Runtime>::put(now.as_millis() as u64);
	}

	fn airdrop_asset_id() -> <Runtime as pallet_assets::Config<Instance1>>::AssetId {
		ExternalAssetId::get()
	}
}

parameter_types! {
	/// Upper bound on what one credit tree of a `receive_credit_trees` batch costs to execute on
	/// the NFT claims chain. Charged to the caller of `replay_credit_trees`, so a repair pays for
	/// the remote work it causes. What bounds replay traffic is `ReplayCooldownSeconds`; this
	/// prices the work the replays that pass it cause.
	pub NftClaimsRemoteWeight: Weight = Weight::from_parts(150_000_000, 2_600);
}

pub struct GamePhaseDurations;
impl Get<PhaseDurationValues> for GamePhaseDurations {
	fn get() -> PhaseDurationValues {
		PhaseDurationValues {
			registration: 5 * 60,
			shuffle: 60,
			post_shuffle_margin: 30,
			reporting: 10 * 60,
			player_process: 60,
		}
	}
}

// The contexts in which lite people may set up account aliases. The pallet's own authentication
// context, and the score context, in which a lite person can designate an account to play the game.
pub struct LitePeopleAccountContexts;
impl frame_support::traits::Contains<Context> for LitePeopleAccountContexts {
	fn contains(l: &Context) -> bool {
		l == &indiv_pallet_people_lite::Pallet::<Runtime>::auth_context() ||
			l == &indiv_pallet_score::Pallet::<Runtime>::score_context()
	}
}

#[cfg(feature = "runtime-benchmarks")]
pub struct PeopleLiteBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_people_lite::BenchmarkHelper<AccountId, Signature> for PeopleLiteBenchmarkHelper {
	fn sign_message(message: &[u8]) -> (AccountId, Signature) {
		<() as indiv_pallet_people_lite::BenchmarkHelper<AccountId, Signature>>::sign_message(
			message,
		)
	}

	fn worst_case_account_context(_default: Context) -> Context {
		indiv_pallet_score::Pallet::<Runtime>::score_context()
	}
}

impl indiv_pallet_people_lite::Config for Runtime {
	type WeightInfo = indiv_pallet_people_lite::weights::SubstrateWeight<Runtime>;
	type Currency = Balances;
	type PotId = LitePeoplePotId;
	type RegistrationFee = LitePersonRegistrationFee;
	type MaxLitePeople = MaxLitePeople;
	type Clock = RuntimeClock;
	type PaidRegistrationThreshold = LitePaidRegistrationThreshold;
	type PaidRegistrationPeriod = LitePaidRegistrationPeriod;
	type PaidRegistrationsPerPeriod = LitePaidRegistrationsPerPeriod;
	type Suffix = NetworkSuffix;
	type AttestationAllowanceManager = EnsureRoot<Self::AccountId>;
	type MemberService = Members;
	type CollectionOwner = LitePeopleCollectionOwner;
	type LiteRingExponent = LitePeopleRingExponent;
	type LiteOnboardingSize = LitePeopleOnboardingSize;
	type AttestationSignature = Signature;
	type LiteConsumerRegistrar = Resources;
	type AccountContexts = LitePeopleAccountContexts;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = PeopleLiteBenchmarkHelper;
}

parameter_types! {
	pub const PersonAuthDuration: u32 = 2 * 24 * 60 * 60; // 2 days
	pub const MinPersonAuthUpdateInterval: u32 = 24 * 60 * 60; // 1 day
}

impl indiv_pallet_resources::Config for Runtime {
	type WeightInfo = indiv_pallet_resources::weights::SubstrateWeight<Runtime>;
	type Suffix = NetworkSuffix;
	type MemberService = Members;
	type PersonAuthDuration = PersonAuthDuration;
	type AccountsApiAllowance = AccountsApiAllowance;
	type StmtStoreSlotsPerPeriod = StmtStoreSlotsPerPeriod;
	type LiteStmtStoreSlotsPerPeriod = LiteStmtStoreSlotsPerPeriod;
	type StmtStoreCleanupLimit = StmtStoreCleanupLimit;
	type StmtStoreGraceWindow = StmtStoreGraceWindow;
	type NotificationAllowance = NotificationAllowance;
	type NotificationSlotsPerPeriod = NotificationSlotsPerPeriod;
	type LiteNotificationSlotsPerPeriod = LiteNotificationSlotsPerPeriod;
	type NotificationPeriodDuration = NotificationPeriodDuration;
	type OffchainWorkerInterval = ConstU32<1>;
	type MinPersonAuthUpdateInterval = MinPersonAuthUpdateInterval;
	type EnsurePerson = indiv_pallet_people::EnsurePersonalAliasInContext<Runtime>;
	type EnsureLitePerson = indiv_pallet_people_lite::EnsureLitePerson<Runtime>;
	type Clock = RuntimeClock;
	type OffchainSignature = Signature;
	type OnStmtStoreSlotCleared = ClearStmtStoreHolderUsage;
	type LitePersonStatementLimit = LitePersonStatementLimit;
	type PersonStatementLimit = PersonStatementLimit;
	type LongTermStoragePeriodDuration = LongTermStoragePeriodDuration;
	type LongTermStorageGraceWindow = LongTermStorageGraceWindow;
	type LongTermStorageClaimsPerPeriod = LongTermStorageClaimsPerPeriod;
	type LongTermStorageAllowanceForPeople = LongTermStorageAllowanceForPeople;
	type LongTermStorageAllowanceForLitePeople = LongTermStorageAllowanceForLitePeople;
	// There is no Bulletin chain to store on, so this allocates no storage.
	type LongTermStorageDataStore = ();
	type LongTermStorageCleanupLimit = LongTermStorageCleanupLimit;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = benchmark_utils::ResourcesBenchHelper;
}

parameter_types! {
	pub const CoinagePalletId: PalletId = PalletId(*b"coinage ");
}

/// The asset amount of a coin of denomination zero. The asset has 6 decimals, so this is $0.01.
#[cfg(any(test, feature = "runtime-benchmarks"))]
pub const COINAGE_ASSET_UNIT: Balance = 10u128.pow(4);

#[cfg(feature = "runtime-benchmarks")]
pub struct CoinageBenchHelper;

// Coinage names an asset by `NativeOrWithId<u32>` and `Assets` by the `u32` inside it.
#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_coinage::BenchmarkHelper<Runtime> for CoinageBenchHelper {
	fn setup_assets() {
		use frame_support::traits::fungibles::{Inspect, Mutate};
		benchmark_utils::ensure_external_asset_exists();
		if indiv_pallet_coinage::AssetToInstance::<Runtime>::iter_key_prefix(
			NativeOrWithId::WithId(ExternalAssetId::get()),
		)
		.next()
		.is_none()
		{
			// What governance is expected to do before creating an instance: give the pallet
			// account a balance buffer so fee flows that empty its free balance cannot kill it.
			<AssetsWithHolder as Mutate<_>>::mint_into(
				ExternalAssetId::get(),
				&indiv_pallet_coinage::Pallet::<Runtime>::pallet_account(),
				<AssetsWithHolder as Inspect<_>>::minimum_balance(ExternalAssetId::get()),
			)
			.expect("minting the pallet account buffer should succeed");
			Coinage::create_sufficient_instance(
				RuntimeOrigin::root(),
				NativeOrWithId::WithId(ExternalAssetId::get()),
				COINAGE_ASSET_UNIT,
			)
			.expect("create_sufficient_instance should succeed");
		}
	}

	fn setup_asset_without_instance() -> NativeOrWithId<u32> {
		use frame_support::traits::fungibles::{Inspect, Mutate};
		benchmark_utils::ensure_external_asset_exists();
		// What governance does before `create_sufficient_instance`: the pallet account's balance
		// buffer.
		<AssetsWithHolder as Mutate<_>>::mint_into(
			ExternalAssetId::get(),
			&indiv_pallet_coinage::Pallet::<Runtime>::pallet_account(),
			<AssetsWithHolder as Inspect<_>>::minimum_balance(ExternalAssetId::get()),
		)
		.expect("minting the pallet account buffer should succeed");
		NativeOrWithId::WithId(ExternalAssetId::get())
	}

	fn fund_account(who: &AccountId, amount: u128) {
		use frame_support::traits::fungibles::Mutate;
		<AssetsWithHolder as Mutate<_>>::mint_into(ExternalAssetId::get(), who, amount)
			.expect("Failed to fund account");
	}

	fn create_extra_asset(seed: u32, who: &AccountId) -> NativeOrWithId<u32> {
		use frame_support::traits::{
			fungibles::{Create, Inspect, Mutate},
			PalletInfoAccess,
		};
		let id = 1_000_000 + seed;
		if !Assets::asset_exists(id) {
			<Assets as Create<_>>::create(
				id,
				ParaId::new(<Assets as PalletInfoAccess>::index() as u32).into_account_truncating(),
				true,
				1u32.into(),
			)
			.expect("Failed to create extra asset");
		}
		<AssetsWithHolder as Mutate<_>>::mint_into(id, who, 1_000_000 * DOLLARS)
			.expect("Failed to fund extra asset");
		Self::extra_asset_id(seed)
	}

	fn extra_asset_id(seed: u32) -> NativeOrWithId<u32> {
		NativeOrWithId::WithId(1_000_000 + seed)
	}
	fn set_time(now: core::time::Duration) {
		pallet_timestamp::Now::<Runtime>::put(now.as_millis() as u64);
	}
	fn setup_fee_conversion() {
		use frame_support::traits::fungible;

		let native = NativeOrWithId::Native;
		let asset = NativeOrWithId::WithId(ExternalAssetId::get());
		if pallet_asset_conversion::Pools::<Runtime>::contains_key((native.clone(), asset.clone()))
		{
			return;
		}

		// The native fees of this runtime are high, so the pool prices one raw unit of the asset at
		// 10^10 raw units of the native token. The unload fee has to stay below
		// `COINAGE_ASSET_UNIT`: the `FromOutput` benchmarks deduct it from the coins they unload.
		// The depth is far above any benchmarked fee so that the conversions do not move the price.
		let native_liquidity: Balance = 1_000_000 * DOLLARS;
		let asset_liquidity: Balance = native_liquidity / 10_000_000_000;

		let provider: AccountId = [42u8; 32].into();
		<Balances as fungible::Mutate<_>>::mint_into(&provider, native_liquidity.saturating_mul(2))
			.expect("failed to fund the liquidity provider with native");
		Self::fund_account(&provider, asset_liquidity.saturating_mul(2));

		let origin = RuntimeOrigin::signed(provider.clone());
		AssetConversion::create_pool(
			origin.clone(),
			Box::new(native.clone()),
			Box::new(asset.clone()),
		)
		.expect("failed to create the fee conversion pool");
		AssetConversion::add_liquidity(
			origin,
			Box::new(native),
			Box::new(asset),
			native_liquidity,
			asset_liquidity,
			1,
			1,
			provider,
		)
		.expect("failed to add liquidity to the fee conversion pool");

		// A fee can be below the existential deposit, so the treasury account, which receives the
		// fees here, has to exist already.
		let fee_destination = TreasuryAccount::get();
		let minimum = <Balances as fungible::Inspect<_>>::minimum_balance();
		if <Balances as fungible::Inspect<_>>::balance(&fee_destination) < minimum {
			<Balances as fungible::Mutate<_>>::mint_into(&fee_destination, minimum)
				.expect("failed to fund the fee destination");
		}
	}

	fn create_people_proof(
		context: &[u8],
		msg: &[u8],
		_alias: Alias,
	) -> indiv_pallet_people::MembershipProof<Runtime> {
		use frame_support::dispatch::RawOrigin;
		use indiv_support::traits::{AddOnlyPeopleTrait, AppendOnlyMembers};
		use verifiable::ring::RingDomainSize;

		// Initialize the people collection and chunks if not already created
		indiv_pallet_people::Pallet::<Runtime>::initialize_people_collection();
		let ring_exponent = <Runtime as indiv_pallet_people::Config>::RingExponent::get();
		indiv_pallet_members::Pallet::<Runtime>::initialize_chunks(ring_exponent);

		let entropy = sp_crypto_hashing::twox_256(b"people_for_coinage:42");
		let secret = BandersnatchVrfVerifiable::new_secret(entropy);
		let member = BandersnatchVrfVerifiable::member_from_secret(&secret);

		// Set onboarding size so members get onboarded immediately
		indiv_pallet_members::OnboardingSize::<Runtime>::insert(
			indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
			1,
		);

		// Use force_recognize_personhood to add member
		indiv_pallet_people::Pallet::<Runtime>::force_recognize_personhood(
			RawOrigin::Root.into(),
			vec![member],
		)
		.expect("should recognize personhood");

		// Onboard all members and build the ring
		indiv_pallet_members::Pallet::<Runtime>::process_maintenance();

		// Get ring keys from members pallet (page 0)
		let ring_index: RingIndex = 0;
		let ring_keys = indiv_pallet_members::RingKeys::<Runtime>::get((
			indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
			ring_index,
			0u32,
		));

		let commitment = BandersnatchVrfVerifiable::open(
			RingDomainSize::Domain11,
			&member,
			ring_keys.into_iter(),
		)
		.expect("should open commitment");
		let (proof, _alias) = BandersnatchVrfVerifiable::create(commitment, &secret, context, msg)
			.expect("should create proof");

		indiv_pallet_people::MembershipProof { proof, ring: ring_index, revision: 0 }
	}

	fn create_lite_people_proof(
		context: &[u8],
		msg: &[u8],
		_alias: Alias,
	) -> indiv_pallet_people::MembershipProof<Runtime> {
		use indiv_support::traits::AppendOnlyMembers as _;
		use sp_core::Pair;
		use sp_runtime::traits::IdentifyAccount;
		use verifiable::ring::RingDomainSize;

		let ring_exponent = LitePeopleRingExponent::get();
		indiv_pallet_members::Pallet::<Runtime>::initialize_chunks(ring_exponent);

		let entropy = [77u8; 32];
		let pair = sp_core::ed25519::Pair::from_seed(&entropy);
		let account: AccountId = pair.public().into_account().into();

		let ring_secret = BandersnatchVrfVerifiable::new_secret([88u8; 32]);
		let ring_member = BandersnatchVrfVerifiable::member_from_secret(&ring_secret);

		indiv_pallet_people_lite::LitePeople::<Runtime>::insert(
			&account,
			indiv_pallet_people_lite::types::LitePersonInfo {
				ring_vrf_key: ring_member,
				method: indiv_pallet_people_lite::types::RecognitionMethod::UniqueDevice(
					account.clone(),
				),
			},
		);
		frame_system::Pallet::<Runtime>::inc_sufficients(&account);
		Members::create_collection(
			LitePeopleCollectionOwner::get(),
			indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
			LitePeopleOnboardingSize::get(),
			indiv_support::traits::RingMode::AppendOnly,
			LitePeopleRingExponent::get(),
			None,
		)
		.expect("benchmark: lite people collection must be created");
		Members::add_members(
			indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
			vec![ring_member],
		)
		.expect("benchmark: lite people member must be added");
		indiv_pallet_members::OnboardingSize::<Runtime>::insert(
			indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
			1,
		);
		indiv_pallet_members::Pallet::<Runtime>::process_maintenance();

		let ring_index: RingIndex = 0;
		let ring_keys = indiv_pallet_members::RingKeys::<Runtime>::get((
			indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
			ring_index,
			0u32,
		));
		let commitment = BandersnatchVrfVerifiable::open(
			RingDomainSize::Domain11,
			&ring_member,
			ring_keys.into_iter(),
		)
		.expect("should open commitment");
		let (proof, _) = BandersnatchVrfVerifiable::create(commitment, &ring_secret, context, msg)
			.expect("should create lite proof");

		indiv_pallet_people::MembershipProof { proof, ring: ring_index, revision: 0 }
	}
}

/// Prices the permanent footprint of a sponsored coinage instance.
pub struct CoinageInstanceCreationPrice;
impl sp_runtime::traits::Convert<Footprint, Balance> for CoinageInstanceCreationPrice {
	fn convert(footprint: Footprint) -> Balance {
		deposit(footprint.count.saturated_into(), footprint.size.saturated_into())
	}
}

parameter_types! {
	pub const CoinageInstanceCreationHoldReason: RuntimeHoldReason =
		RuntimeHoldReason::Coinage(indiv_pallet_coinage::HoldReason::InstanceCreationDeposit);
	pub storage CoinageLoadDeposit: (NativeOrWithId<u32>, Balance) =
		(NativeOrWithId::Native, deposit(4, 300));
	pub storage CoinageEnablePermissionless: bool = true;
}

impl indiv_pallet_coinage::Config for Runtime {
	type MemberService = Members;
	type RecyclerRingExponent = RecyclerRingExponent;
	type PaidUnloadTokenRingExponent = PaidUnloadTokenRingExponent;
	type UnixTime = RuntimeClock;
	type PalletId = CoinagePalletId;
	type WeightInfo = indiv_pallet_coinage::weights::SubstrateWeight<Runtime>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = CoinageBenchHelper;
	type MaximumAge = ConstU16<16>;
	type NativeFungible = Balances;
	type Fungibles = NativeAndAssetsWithHolder;
	type AdminOrigin = EnsureRoot<AccountId>;
	type SponsorOrigin = frame_system::EnsureSigned<AccountId>;
	type EnablePermissionless = CoinageEnablePermissionless;
	type LoadDeposit = CoinageLoadDeposit;
	type InstanceCreationDeposit = HoldConsideration<
		AccountId,
		Balances,
		CoinageInstanceCreationHoldReason,
		CoinageInstanceCreationPrice,
	>;
	type MinimumExponent = ConstI8<0>;
	type MaximumExponent = ConstI8<14>;
	type MinimumExponentForOutputUnloadFee = ConstI8<0>;
	type MaxSplitOutputs = ConstU32<32>;
	type MaxConsolidation = ConstU32<64>;
	type MaxBatchUnpaidLoad = ConstU32<10>;
	type RecyclerExpirationTime = ConstU32<{ 90 * 24 * 60 * 60 }>;
	type UnloadTokenTimePeriodPeopleLitePeople = ConstU32<{ 24 * 60 * 60 }>;
	type UnloadTokenAllowancePerTimePeriodForPeople = ConstU128<{ 20 * DOLLARS }>;
	type UnloadTokenAllowancePerTimePeriodForLitePeople = ConstU128<{ 10 * DOLLARS }>;
	type MaxFreeUnloadTokensPerTimePeriod = ConstU32<1000>;
	type MembershipProof = People;
	type FeeConversion = AssetConversion;
	type NativeAssetKind = Native;
	type WeightToFee = TransactionPayment;
	type PaidUnloadTokenTimePeriod = ConstU32<{ 3 * 24 * 60 * 60 }>; // 3 days
	type PaidUnloadTokenRingExpirationTime = ConstU32<{ 4 * 24 * 60 * 60 }>; // 4 days

	// This runtime has no collators, so the fees go to the treasury.
	type FeeDestination = TreasuryAccount;
	type OffchainWorkerInterval = ConstU32<4>;
	type CoinFailureLockPeriod = ConstU64<60>;
}

pub struct EnsureSiblingParachain;
impl frame_support::traits::EnsureOrigin<RuntimeOrigin> for EnsureSiblingParachain {
	type Success = cumulus_primitives_core::ParaId;

	fn try_origin(o: RuntimeOrigin) -> Result<Self::Success, RuntimeOrigin> {
		if let Ok(parachains_origin::Origin::Parachain(id)) = o.clone().into() {
			return Ok(id);
		}
		match o.clone().into() {
			Ok(frame_system::RawOrigin::Signed(who)) => {
				Sibling::try_from_account(&who).map(Into::into).ok_or(o)
			},
			_ => Err(o),
		}
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn try_successful_origin() -> Result<RuntimeOrigin, ()> {
		Ok(parachains_origin::Origin::Parachain(ASSET_HUB_ID.into()).into())
	}
}

impl indiv_pallet_members_notifier::Config for Runtime {
	type WeightInfo = indiv_pallet_members_notifier::weights::SubstrateWeight<Runtime>;
	type XcmRouter = NoopXcmSender;
	type ChannelInfo = NoHrmpChannels;
	type ManageOrigin = EnsureRoot<AccountId>;
	type EnsureSubscriberOrigin = EnsureSiblingParachain;
	type Crypto = BandersnatchVrfVerifiable;
	type RingRootsProvider = Members;
	type Clock = RuntimeClock;
	type MaxSubscribers = ConstU32<10>;
	type MaxUpdatesPerBatch = ConstU32<10>;
	type MaxCollectionsPerSubscriber = ConstU32<3>;
	type MaxCollections = ConstU32<100>;
	type UpdateTriggerBlocks = ConstU32<1>;
	type UpdateTriggerThreshold = ConstU32<1>;
	type RequestReplayRemoteWeight = MembersReplayRemoteWeight;
	type OffchainWorkerInterval = ConstU32<1>;
	type StuckBatchTimeout = ConstU32<100>;
	type ReplayCooldownSeconds = ConstU64<60>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = benchmark_utils::MembersNotifierBenchHelper;
}

parameter_types! {
	/// Marginal cost of one ring root in a `process_ring_updates` batch on the subscriber chain.
	/// `request_replay` charges it per requested index. It excludes the fixed cost of a batch.
	pub MembersReplayRemoteWeight: Weight = Weight::from_parts(1_350_000_000, 3_500);
}

pub struct SubjectBlockRandommess<Runtime>(PhantomData<Runtime>);
impl<Runtime> Randomness<[u8; 32], u32> for SubjectBlockRandommess<Runtime>
where
	Runtime: frame_system::Config,
	[u8; 32]: From<<Runtime as frame_system::Config>::Hash>,
{
	fn random(subject: &[u8]) -> ([u8; 32], u32) {
		// hash subject into 32 bytes
		let subject_hash = subject.using_encoded(sp_io::hashing::blake2_256);

		// hash current block into 32 bytes
		let block_number = frame_system::Pallet::<Runtime>::block_number();
		let block_hash = frame_system::Pallet::<Runtime>::block_hash(block_number);
		let block_hash: [u8; 32] = block_hash.into();

		// bitwise XOR on subject hash and block hash
		let mut randomness = [0u8; 32];
		for byte in 0..subject_hash.len() {
			randomness[byte] = subject_hash[byte] ^ block_hash[byte];
		}
		(randomness, 0)
	}
}

const PEOPLE_IDENTITY_AND_ALIAS_ALLOWANCE_MAX: Balance = DOLLARS;
const PEOPLE_IDENTITY_AND_ALIAS_ALLOWANCE_RECOVERY: Balance = CENTS * 3;
const POI_CANDIDATE_RECOVERY: Balance = CENTS * 3;
const ACCOUNT_PARTICIPANT_RECOVERY: Balance = CENTS * 3;
const LITE_PERSON_AND_ALIAS_ALLOWANCE_MAX: Balance = DOLLARS;
const LITE_PERSON_AND_ALIAS_ALLOWANCE_RECOVERY: Balance = MILLICENTS * 3;

const DOTNS_PERSON_REGISTRATION_ALLOWANCE_MAX: Balance = MILLICENTS;
const DOTNS_PERSON_REGISTRATION_ALLOWANCE_RECOVERY: Balance =
	50 * CENTS / ((30 * MINUTES) as Balance);

#[derive(
	Clone,
	Encode,
	Decode,
	Debug,
	MaxEncodedLen,
	scale_info::TypeInfo,
	Eq,
	PartialEq,
	DecodeWithMemTracking,
)]
pub enum RestrictedEntity {
	PersonalAlias(Alias),
	PersonalIdentity(u64),
	ReferredCandidate(AccountId),
	AccountParticipant(AccountId),
	InvitedCandidate(AccountId),
	LitePerson(AccountId),
	LiteAlias(Alias),
	/// The holder of the statement store slot of an alias. Usage is tracked per alias, so it
	/// follows the slot across replacements.
	StmtStoreHolder(Alias),
	/// A full-person dotNS registration attempt, keyed by the anonymous alias
	/// derived from the ring proof in [`indiv_pallet_dotns_gateway::AsDotnsGateway`].
	DotnsPersonRegistration(Alias),
}

/// Drops the usage record of a statement store slot holder once the slot entry is removed.
pub struct ClearStmtStoreHolderUsage;
impl indiv_pallet_resources::OnStmtStoreSlotCleared for ClearStmtStoreHolderUsage {
	fn on_cleared(alias: &Alias) {
		indiv_pallet_origin_restriction::Usages::<Runtime>::remove(
			RestrictedEntity::StmtStoreHolder(*alias),
		);
	}
}

/// Blocks over which a statement store slot holder recovers the fee of one replacement
/// (15 minutes).
const STMT_STORE_HOLDER_RECOVERY_BLOCKS: u32 = 15 * MINUTES;

/// The fee the origin restriction charges for one statement store slot replacement.
///
/// The weight and length fee of the call alone: the `TxExtension` of this runtime does not have the
/// transaction extensions of the Individuality pallets.
fn stmt_store_replacement_fee() -> Balance {
	let call =
		RuntimeCall::Resources(indiv_pallet_resources::Call::replace_statement_store_account {
			period: 0,
			alias: [0u8; 32],
			new_account: AccountId::new([0u8; 32]),
			since: 0,
		});
	let weight_fee = <<Runtime as pallet_transaction_payment::Config>::WeightToFee>::weight_to_fee(
		&call.get_dispatch_info().total_weight(),
	);
	let length_fee = <<Runtime as pallet_transaction_payment::Config>::LengthToFee>::weight_to_fee(
		&Weight::from_parts(call.encoded_size() as u64, 0),
	);
	weight_fee.saturating_add(length_fee)
}

impl indiv_pallet_origin_restriction::RestrictedEntity<OriginCaller, Balance> for RestrictedEntity {
	fn allowance(&self) -> indiv_pallet_origin_restriction::Allowance<Balance> {
		match self {
			RestrictedEntity::PersonalAlias(_) | RestrictedEntity::PersonalIdentity(_) => {
				Allowance {
					max: PEOPLE_IDENTITY_AND_ALIAS_ALLOWANCE_MAX,
					recovery_per_block: PEOPLE_IDENTITY_AND_ALIAS_ALLOWANCE_RECOVERY,
				}
			},
			RestrictedEntity::ReferredCandidate(_) => {
				Allowance { max: 0, recovery_per_block: POI_CANDIDATE_RECOVERY }
			},
			RestrictedEntity::InvitedCandidate(_) => {
				Allowance { max: 0, recovery_per_block: POI_CANDIDATE_RECOVERY }
			},
			RestrictedEntity::AccountParticipant(_) => {
				Allowance { max: 0, recovery_per_block: ACCOUNT_PARTICIPANT_RECOVERY }
			},
			RestrictedEntity::LitePerson(_) | RestrictedEntity::LiteAlias(_) => Allowance {
				max: LITE_PERSON_AND_ALIAS_ALLOWANCE_MAX,
				recovery_per_block: LITE_PERSON_AND_ALIAS_ALLOWANCE_RECOVERY,
			},
			RestrictedEntity::StmtStoreHolder(_) => Allowance {
				max: 0,
				recovery_per_block: stmt_store_replacement_fee()
					.div_ceil(Balance::from(STMT_STORE_HOLDER_RECOVERY_BLOCKS))
					.max(1),
			},
			RestrictedEntity::DotnsPersonRegistration(_) => {
				indiv_pallet_origin_restriction::Allowance {
					max: DOTNS_PERSON_REGISTRATION_ALLOWANCE_MAX,
					recovery_per_block: DOTNS_PERSON_REGISTRATION_ALLOWANCE_RECOVERY,
				}
			},
		}
	}
	fn restricted_entity(origin_caller: &OriginCaller) -> Option<Self> {
		use indiv_pallet_people::Origin::*;
		use indiv_pallet_people_lite::Origin::*;
		use indiv_pallet_proof_of_ink::Origin::*;
		use indiv_pallet_score::Origin::*;
		use OriginCaller::*;
		match origin_caller {
			People(PersonalIdentity(id)) => Some(RestrictedEntity::PersonalIdentity(*id)),
			People(PersonalAlias(rev_ca)) => Some(RestrictedEntity::PersonalAlias(rev_ca.ca.alias)),
			ProofOfInk(ReferredCandidate(account_id)) => {
				Some(RestrictedEntity::ReferredCandidate(account_id.clone()))
			},
			Score(AccountParticipant(account_id)) => {
				Some(RestrictedEntity::AccountParticipant(account_id.clone()))
			},
			PeopleLite(LitePerson(account_id)) => {
				Some(RestrictedEntity::LitePerson(account_id.clone()))
			},
			PeopleLite(LiteAlias(rev_ca)) => Some(RestrictedEntity::LiteAlias(rev_ca.ca.alias)),
			Resources(indiv_pallet_resources::Origin::StmtStoreHolder(alias)) => {
				Some(RestrictedEntity::StmtStoreHolder(*alias))
			},
			OriginCaller::DotnsGateway(indiv_pallet_dotns_gateway::Origin::PersonRegistration(
				alias,
			)) => Some(RestrictedEntity::DotnsPersonRegistration(*alias)),
			_ => None,
		}
	}
}

pub struct OperationAllowedOneTimeExcess;
impl ContainsPair<RestrictedEntity, RuntimeCall> for OperationAllowedOneTimeExcess {
	fn contains(entity: &RestrictedEntity, call: &RuntimeCall) -> bool {
		use indiv_pallet_game::Call::*;
		use indiv_pallet_proof_of_ink::Call::*;
		use indiv_pallet_score::Call::*;
		match entity {
			RestrictedEntity::ReferredCandidate(_) => {
				matches!(
					call,
					RuntimeCall::ProofOfInk(submit_evidence { .. }) |
						RuntimeCall::ProofOfInk(commit { .. }) |
						RuntimeCall::ProofOfInk(allocate_full { .. }) |
						RuntimeCall::ProofOfInk(flakeout { .. }) |
						RuntimeCall::ProofOfInk(register_referred { .. })
				)
			},
			RestrictedEntity::InvitedCandidate(_) => {
				matches!(
					call,
					RuntimeCall::ProofOfInk(submit_evidence { .. }) |
						RuntimeCall::ProofOfInk(commit { .. }) |
						RuntimeCall::ProofOfInk(allocate_full { .. }) |
						RuntimeCall::ProofOfInk(flakeout { .. }) |
						RuntimeCall::ProofOfInk(register_non_referred { .. })
				)
			},
			RestrictedEntity::AccountParticipant(_) => {
				matches!(
					call,
					RuntimeCall::Score(cash_out { .. }) |
						RuntimeCall::Score(redeem_credit { .. }) |
						RuntimeCall::Score(register { .. }) |
						RuntimeCall::Game(sign_up_with_account { .. }) |
						RuntimeCall::Game(report { .. }) |
						RuntimeCall::Game(claim_tenure_credits { .. }) |
						RuntimeCall::Game(unregister { .. }) |
						RuntimeCall::Game(offboard { .. }) |
						RuntimeCall::Game(claim_airdrop { .. })
				)
			},
			RestrictedEntity::PersonalAlias(_) | RestrictedEntity::PersonalIdentity(_) => false,
			RestrictedEntity::LiteAlias(_) => {
				matches!(call, RuntimeCall::Game(sign_up_with_account_lite_invite { .. }))
			},
			RestrictedEntity::LitePerson(_) => false,
			RestrictedEntity::StmtStoreHolder(_) => matches!(
				call,
				RuntimeCall::Resources(
					indiv_pallet_resources::Call::replace_statement_store_account { .. }
				)
			),
			RestrictedEntity::DotnsPersonRegistration(_) => matches!(
				call,
				RuntimeCall::DotnsGateway(indiv_pallet_dotns_gateway::Call::register_name { .. })
			),
		}
	}
}

#[cfg(feature = "runtime-benchmarks")]
pub struct OriginRestrictionBenchmarkHelper;
#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_origin_restriction::BenchmarkHelper<OriginCaller, RuntimeCall>
	for OriginRestrictionBenchmarkHelper
{
	/// The statement store holder pair, whose allowance computes the replacement fee estimate
	/// on every validation, so the extension weight covers that cost.
	fn excess_pair() -> (OriginCaller, RuntimeCall) {
		(
			OriginCaller::Resources(indiv_pallet_resources::Origin::StmtStoreHolder([0u8; 32])),
			RuntimeCall::Resources(indiv_pallet_resources::Call::replace_statement_store_account {
				period: 0,
				alias: [0u8; 32],
				new_account: AccountId::new([0u8; 32]),
				since: 0,
			}),
		)
	}
}

impl indiv_pallet_origin_restriction::Config for Runtime {
	type WeightInfo = indiv_pallet_origin_restriction::weights::SubstrateWeight<Runtime>;
	type BlockNumberProvider = System;
	type RestrictedEntity = RestrictedEntity;
	type OperationAllowedOneTimeExcess = OperationAllowedOneTimeExcess;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = OriginRestrictionBenchmarkHelper;
}

// The pallets of Asset Hub.
//
// `pallet_revive` keeps the configuration of this runtime. It takes storage deposits in the native
// token, it does not map an account when the account is created (`AutoMap`), and its precompiles
// do not include those of the Individuality pallets.

parameter_types! {
	pub const ScarcityDepositBase: Balance = deposit(1, 0);
	pub const ScarcityDepositPerByte: Balance = deposit(0, 1);
	pub const ScarcityHoldReason: RuntimeHoldReason =
		RuntimeHoldReason::Scarcity(indiv_pallet_scarcity::HoldReason::StorageDeposit);
}

/// Storage price shared by every Scarcity deposit converter: a per-record base plus a
/// per-byte price over the footprint's logical encoded size.
pub type ScarcityStoragePrice =
	LinearStoragePrice<ScarcityDepositBase, ScarcityDepositPerByte, Balance>;

impl indiv_pallet_scarcity::Config for Runtime {
	type RuntimeEvent = RuntimeEvent;
	type WeightInfo = indiv_pallet_scarcity::weights::SubstrateWeight<Runtime>;
	type UnixTime = Timestamp;
	type Balance = Balance;
	// The pallet aggregates exact deposit sums per collection; the consideration ticket
	// receives that sum directly, hence the `Identity` conversion over `Balance`.
	type Consideration = HoldConsideration<
		AccountId,
		Balances,
		ScarcityHoldReason,
		sp_runtime::traits::Identity,
		Balance,
	>;
	type CollectionDeposit = ScarcityStoragePrice;
	type ItemDeposit = ScarcityStoragePrice;
	type InstanceDeposit = ScarcityStoragePrice;
	type MetadataDeposit = ScarcityStoragePrice;
	type MaxKeyLen = ConstU32<32>;
	type MaxValueLen = ConstU32<256>;
	type MaxCollectionMetadata = ConstU32<100>;
	type MaxItemMetadata = ConstU32<100>;
	type MaxInstanceMetadata = ConstU32<16>;
	// Matches Coinage's `CoinFailureLockPeriod` and paces retries of a failing purse key.
	type LockPeriod = ConstU64<60>;
	type MaxTransferPriority = ConstU64<1_000_000>;
	// Matches Coinage's `MaximumAge`: the feeless moves one mint buys, after which a move is paid
	// for and the budget refills.
	type MaximumMoves = ConstU16<16>;
	type MaxPledgeDuration = ConstU64<{ 30 * 24 * 60 * 60 }>;
	// Clears a collection's nft-claims minter registration when the collection is deleted, so no
	// registration outlives the collection it names.
	type OnCollectionDeleted = indiv_pallet_nft_claims::ClearCollectionMinter<Runtime>;
	// Clears the registration on an ownership handover too, so a round trip back to the
	// registering owner cannot reactivate it.
	type OnCollectionOwnerChanged = indiv_pallet_nft_claims::ClearCollectionMinter<Runtime>;
	// A purse key needs no account, so `AutoMapper` never sees one. Registering it at mint time
	// is what lets the ERC-721 view resolve its address back to the key.
	#[cfg(not(feature = "runtime-benchmarks"))]
	type OnPurseOccupied = indiv_precompile_scarcity::MapPurseKey<Runtime>;
	// Every entry that occupies a key adds `on_purse_occupied_weight()` on its own, so a
	// benchmark that ran the real handler would charge it twice.
	#[cfg(feature = "runtime-benchmarks")]
	type OnPurseOccupied = ();
	// The collections are exposed as ERC-721 contracts, whose `name`, `symbol` and `tokenURI`
	// are `string`. Held here so the rule covers the extrinsics too, not only the precompile.
	type MetadataPolicy = indiv_precompile_scarcity::Erc721MetadataPolicy<Runtime>;
	// A deployed contract holds any number of instances, so a game can keep several players'
	// stakes. Every other key receives one while it holds none, and an address whose code is
	// gone keeps what it held.
	type ContractAccounts = indiv_precompile_scarcity::ReviveContracts<Runtime>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = ScarcityBenchmarkHelper;
}

#[cfg(feature = "runtime-benchmarks")]
pub struct ScarcityBenchmarkHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_scarcity::BenchmarkHelper for ScarcityBenchmarkHelper {
	fn set_unix_time(secs: u64) {
		pallet_timestamp::Now::<Runtime>::put(secs.saturating_mul(1_000));
	}
}

pub struct ReviveAddressMapper;
impl indiv_pallet_dotns_gateway::AddressMapper<AccountId> for ReviveAddressMapper {
	fn to_address(account_id: &AccountId) -> sp_core::H160 {
		use pallet_revive::{AccountId32Mapper, AddressMapper};
		<AccountId32Mapper<Runtime> as AddressMapper<Runtime>>::to_address(account_id)
	}
}

pub struct ReviveContractCaller;
impl indiv_pallet_dotns_gateway::ContractCaller for ReviveContractCaller {
	fn call(
		dest: sp_core::H160,
		data: Vec<u8>,
		value: u128,
		weight_limit: Weight,
	) -> Result<(Vec<u8>, Weight), indiv_pallet_dotns_gateway::ContractCallError> {
		use pallet_revive::{ExecConfig, TransactionLimits};
		let cr = pallet_revive::Pallet::<Runtime>::bare_call(
			RuntimeOrigin::root(),
			dest,
			value.into(),
			TransactionLimits::WeightAndDeposit {
				weight_limit,
				// Root origin does not pay the deposit cost; per-call storage growth
				// is bounded by `weight_limit.proof_size`.
				deposit_limit: u128::MAX,
			},
			data,
			&ExecConfig::new_substrate_tx(),
		);
		match cr.result {
			Ok(ret) if !ret.did_revert() => Ok((ret.data, cr.weight_consumed)),
			Ok(ret) => Err(indiv_pallet_dotns_gateway::ContractCallError {
				dispatch: sp_runtime::DispatchError::Other("contract reverted"),
				revert_data: Some(ret.data),
				weight_consumed: cr.weight_consumed,
			}),
			Err(e) => Err(indiv_pallet_dotns_gateway::ContractCallError {
				dispatch: e,
				revert_data: None,
				weight_consumed: cr.weight_consumed,
			}),
		}
	}
}

impl indiv_pallet_dotns_gateway::SignedContractCaller<AccountId> for ReviveContractCaller {
	fn call_as(
		account: &AccountId,
		dest: sp_core::H160,
		data: Vec<u8>,
		weight_limit: Weight,
		deposit_limit: u128,
	) -> Result<(Vec<u8>, Weight), indiv_pallet_dotns_gateway::ContractCallError> {
		use pallet_revive::{ExecConfig, TransactionLimits};

		// This runtime does not map an account when the account is created (`AutoMap`), and
		// `pallet_revive` takes a signed origin only from a mapped account. The maintainer
		// account of the gateway cannot map itself, so its first call maps it. The gateway gives
		// the account a provider before it calls.
		{
			use pallet_revive::AddressMapper;
			type Mapper = <Runtime as pallet_revive::Config>::AddressMapper;
			if *account == DotnsGateway::maintainer_account() && !Mapper::is_mapped(account) {
				Mapper::map_no_deposit_unchecked(account)?;
			}
		}

		let cr = pallet_revive::Pallet::<Runtime>::bare_call(
			RuntimeOrigin::signed(account.clone()),
			dest,
			0u32.into(),
			TransactionLimits::WeightAndDeposit { weight_limit, deposit_limit },
			data,
			&ExecConfig::new_substrate_tx(),
		);
		match cr.result {
			Ok(ret) if !ret.did_revert() => Ok((ret.data, cr.weight_consumed)),
			Ok(ret) => Err(indiv_pallet_dotns_gateway::ContractCallError {
				dispatch: sp_runtime::DispatchError::Other("contract reverted"),
				revert_data: Some(ret.data),
				weight_consumed: cr.weight_consumed,
			}),
			Err(e) => Err(indiv_pallet_dotns_gateway::ContractCallError {
				dispatch: e,
				revert_data: None,
				weight_consumed: cr.weight_consumed,
			}),
		}
	}
}

parameter_types! {
	// Governance moves the dotNS gateway limits between the minimum and the maximum with
	// `DotnsGateway::set_limits`. The pallet's module doc says what each bound protects.
	pub const DotnsDefaultLimits: indiv_pallet_dotns_gateway::GatewayLimits =
		indiv_pallet_dotns_gateway::GatewayLimits {
			contract_call_weight: Weight::from_parts(100_000_000_000, 2 * 1024 * 1024),
			signature_validity_seconds: 24 * 60 * 60,
			future_skew_seconds: 30,
		};
	pub const DotnsMinLimits: indiv_pallet_dotns_gateway::GatewayLimits =
		indiv_pallet_dotns_gateway::GatewayLimits {
			contract_call_weight: Weight::from_parts(32_000_000_000, 2 * 1024 * 1024),
			signature_validity_seconds: 60,
			future_skew_seconds: 0,
		};
	pub const DotnsMaxLimits: indiv_pallet_dotns_gateway::GatewayLimits =
		indiv_pallet_dotns_gateway::GatewayLimits {
			contract_call_weight: Weight::from_parts(128_000_000_000, 4 * 1024 * 1024),
			signature_validity_seconds: 24 * 60 * 60,
			future_skew_seconds: 5 * 60,
		};
	pub const DotnsGatewayPalletId: PalletId = PalletId(*b"py/dotns");
}

impl indiv_pallet_dotns_gateway::Config for Runtime {
	type WeightInfo = indiv_pallet_dotns_gateway::weights::SubstrateWeight<Runtime>;
	type Suffix = NetworkSuffix;
	type MemberService = MembersSubscriber;
	type ContractCaller = ReviveContractCaller;
	type AddressMapper = ReviveAddressMapper;
	type DefaultLimits = DotnsDefaultLimits;
	type MinLimits = DotnsMinLimits;
	type MaxLimits = DotnsMaxLimits;
	type UnixTime = Timestamp;
	type AttestationAllowanceManager = EnsureRoot<AccountId>;
	type DispatcherAddressManager = EnsureRoot<AccountId>;
	type PalletId = DotnsGatewayPalletId;
	type MaintenanceOrigin = EnsureRoot<AccountId>;
	type MaintainerCallsManager = EnsureRoot<AccountId>;
	type AttestationSignature = Signature;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = DotnsGatewayBenchHelper;
}

#[cfg(feature = "runtime-benchmarks")]
pub struct DotnsGatewayBenchHelper;

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_dotns_gateway::benchmarking::BenchmarkHelper<Runtime>
	for DotnsGatewayBenchHelper
{
	fn setup_ring_root(
		identifier: &indiv_support::traits::Identifier,
		ring_index: indiv_support::traits::RingIndex,
	) -> indiv_support::traits::RevisionIndex {
		use frame_support::traits::UnixTime;

		let ring_exponent = if identifier == indiv_support::traits::PEOPLE_LITE_IDENTIFIER {
			<Runtime as indiv_pallet_alias_accounts::Config>::PeopleLiteRingExponent::get()
		} else {
			<Runtime as indiv_pallet_alias_accounts::Config>::PeopleRingExponent::get()
		};
		let real_root = bandersnatch_bench::seed_ring_root(ring_exponent);

		// Filling the sliding window to capacity for worst-case verify_membership iteration
		let now = <Timestamp as UnixTime>::now().as_secs();
		let max_recent =
			<<Runtime as indiv_pallet_members_subscriber::Config>::MaxRecentRootsPerRing as Get<
				u32,
			>>::get();
		let mut roots: frame_support::BoundedVec<_, _> = frame_support::BoundedVec::new();
		for i in 0..max_recent {
			let root =
				<Runtime as indiv_pallet_members_subscriber::benchmarking::BenchmarkHelper<
					Runtime,
				>>::mock_ring_root(i);
			roots
				.try_push(indiv_pallet_members_subscriber::types::RingCommitmentRecord::<Runtime> {
					root,
					revision: i + 1,
					source_time: now,
					source_sequence: 0,
				})
				.expect("within MaxRecentRootsPerRing bound");
		}
		let last_idx = roots.len() - 1;
		roots[last_idx].root = real_root;
		indiv_pallet_members_subscriber::Pallet::<Runtime>::set_current_ring_roots(
			identifier, ring_index, roots,
		);
		indiv_pallet_members_subscriber::RingCollectionExponents::<Runtime>::insert(
			*identifier,
			ring_exponent,
		);
		max_recent
	}

	fn valid_proof(
		collection: &indiv_pallet_dotns_gateway::Collection,
		message: &[u8],
	) -> indiv_pallet_dotns_gateway::ProofOf<Runtime> {
		let ring_exponent = if collection == &indiv_pallet_dotns_gateway::Collection::PeopleLite {
			<Runtime as indiv_pallet_alias_accounts::Config>::PeopleLiteRingExponent::get()
		} else {
			<Runtime as indiv_pallet_alias_accounts::Config>::PeopleRingExponent::get()
		};
		bandersnatch_bench::create_proof(ring_exponent, message)
	}

	fn candidate() -> AccountId {
		bandersnatch_bench::bench_candidate()
	}

	fn sign(message: &[u8]) -> Signature {
		bandersnatch_bench::bench_sign(message)
	}

	fn set_time(seconds: u64) {
		pallet_timestamp::Now::<Runtime>::put(seconds.saturating_mul(1_000));
	}
}

#[cfg(feature = "runtime-benchmarks")]
mod bandersnatch_bench {
	// `sp_core`, `sp_io` and `sp_runtime` come from the umbrella crate here, so this module takes
	// them from the runtime as well.
	use super::{sp_core, sp_io, sp_runtime, AccountId, Runtime, Signature};
	use indiv_support::{
		crypto::{BandersnatchSuite, BandersnatchVrfVerifiable},
		genesis::ring_verifier_builder_params,
		traits::RingExponent,
	};
	use sp_core::{crypto::KeyTypeId, sr25519};
	use sp_runtime::{traits::IdentifyAccount, MultiSignature, MultiSigner};
	use verifiable::{ring::RingDomainSize, GenerateVerifiable};

	type Crypto = BandersnatchVrfVerifiable;

	const BENCH_RING_SECRET: [u8; 32] = [42u8; 32];
	const DOTNS_BENCH_KEY_TYPE: KeyTypeId = KeyTypeId(*b"dnbe");
	const DOTNS_BENCH_SEED: &[u8] = b"//DotnsGatewayBench";

	fn ensure_bench_key() -> sr25519::Public {
		let existing = sp_io::crypto::sr25519_public_keys(DOTNS_BENCH_KEY_TYPE);
		if let Some(pk) = existing.first() {
			return *pk;
		}
		sp_io::crypto::sr25519_generate(DOTNS_BENCH_KEY_TYPE, Some(DOTNS_BENCH_SEED.to_vec()))
	}

	pub fn bench_candidate() -> AccountId {
		MultiSigner::Sr25519(ensure_bench_key()).into_account()
	}

	pub fn bench_sign(message: &[u8]) -> Signature {
		let pk = ensure_bench_key();
		let sig = sp_io::crypto::sr25519_sign(DOTNS_BENCH_KEY_TYPE, &pk, message)
			.expect("bench key was just inserted");
		MultiSignature::Sr25519(sig)
	}

	fn ring_setup(
		ring_exponent: RingExponent,
	) -> (
		<Crypto as GenerateVerifiable>::Members,
		<Crypto as GenerateVerifiable>::Member,
		<Crypto as GenerateVerifiable>::Secret,
		<Crypto as GenerateVerifiable>::Config,
	) {
		let domain: RingDomainSize =
			ring_exponent.try_into().expect("RingExponent maps to RingDomainSize");
		let chunks = ring_verifier_builder_params::<BandersnatchSuite>(domain);

		let secret = Crypto::new_secret(BENCH_RING_SECRET);
		let member = Crypto::member_from_secret(&secret);

		let mut intermediate = Crypto::start_members(domain);
		Crypto::push_members(&mut intermediate, core::iter::once(member), |range| {
			Ok(chunks[range].to_vec())
		})
		.expect("push_members for single bench member");
		let members = Crypto::finish_members(intermediate);
		(members, member, secret, domain)
	}

	pub fn seed_ring_root(ring_exponent: RingExponent) -> <Crypto as GenerateVerifiable>::Members {
		ring_setup(ring_exponent).0
	}

	pub fn create_proof(
		ring_exponent: RingExponent,
		message: &[u8],
	) -> <Crypto as GenerateVerifiable>::Proof {
		let (_members, member, secret, capacity) = ring_setup(ring_exponent);
		let commitment = Crypto::open(capacity, &member, core::iter::once(member)).expect("open");
		let (proof, _alias) = Crypto::create(
			commitment,
			&secret,
			&indiv_pallet_dotns_gateway::Pallet::<Runtime>::proof_context(),
			message,
		)
		.expect("create proof");
		proof
	}
}

parameter_types! {
	pub PeopleLocation: Location = Location::new(1, [Parachain(PEOPLE_ID)]);
	pub RingRootsNotifierEndpoint: indiv_pallet_members_subscriber::types::NotifierEndpoint =
		indiv_pallet_members_subscriber::types::NotifierEndpoint {
			location: Location::new(1, [Parachain(PEOPLE_ID)]),
			// Matches `MembersNotifier` index in this runtime.
			pallet_index: 117,
		};
	pub MembersSubscriberSelfParaId: u32 = ASSET_HUB_ID;
}

pub struct EnsureNotifierSibling;
impl frame_support::traits::EnsureOrigin<RuntimeOrigin> for EnsureNotifierSibling {
	type Success = ();

	fn try_origin(o: RuntimeOrigin) -> Result<Self::Success, RuntimeOrigin> {
		match o.clone().into() {
			Ok(parachains_origin::Origin::Parachain(id)) if u32::from(id) == PEOPLE_ID => Ok(()),
			_ => Err(o),
		}
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn try_successful_origin() -> Result<RuntimeOrigin, ()> {
		Ok(parachains_origin::Origin::Parachain(PEOPLE_ID.into()).into())
	}
}

pub struct EnsureCreditClaimant;
impl
	frame_support::traits::EnsureOriginWithArg<RuntimeOrigin, indiv_pallet_nft_claims::ClaimantKind>
	for EnsureCreditClaimant
{
	type Success = indiv_support::identity::AccountOrPerson<AccountId>;

	fn try_origin(
		o: RuntimeOrigin,
		kind: &indiv_pallet_nft_claims::ClaimantKind,
	) -> Result<Self::Success, RuntimeOrigin> {
		let Ok(frame_system::RawOrigin::Signed(who)) = o.clone().into() else {
			return Err(o);
		};

		// Neither kind replaces the signed origin, so the signer pays for the claim.
		match kind {
			indiv_pallet_nft_claims::ClaimantKind::Account => {
				Ok(indiv_support::identity::AccountOrPerson::Account(who))
			},

			// The direct read skips the grace policy, so a stale binding resolves.
			indiv_pallet_nft_claims::ClaimantKind::Person => {
				match indiv_pallet_alias_accounts::AccountToAlias::<Runtime>::get(&who) {
					Some(info) => {
						Ok(indiv_support::identity::AccountOrPerson::Person(info.ca.alias))
					},
					None => Err(o),
				}
			},
		}
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn try_successful_origin(
		kind: &indiv_pallet_nft_claims::ClaimantKind,
	) -> Result<RuntimeOrigin, ()> {
		let who = AccountId::new([1u8; 32]);
		if matches!(kind, indiv_pallet_nft_claims::ClaimantKind::Person) {
			indiv_pallet_alias_accounts::AccountToAlias::<Runtime>::insert(
				&who,
				indiv_pallet_alias_accounts::AliasAccountInfo {
					collection: *indiv_pallet_alias_accounts::PEOPLE_IDENTIFIER,
					revision: 0,
					ring: 0,
					ca: indiv_support::traits::ContextualAlias {
						context: [0u8; 32],
						alias: [1u8; 32],
					},
				},
			);
		}

		Ok(frame_system::RawOrigin::Signed(who).into())
	}
}

parameter_types! {
	pub const NftClaimsSelectorWeightLimit: Weight =
		Weight::from_parts(5_000_000_000, 512 * 1024);
	pub const NftClaimsSelectorDepositLimit: Balance = DOLLARS;
}

pub struct NftClaimsCollectionSelector;
impl NftClaimsCollectionSelector {
	pub fn call(
		owner: AccountId,
		contract: sp_core::H160,
		data: Vec<u8>,
	) -> pallet_revive::ContractResult<pallet_revive::ExecReturnValue, Balance> {
		use pallet_revive::{ExecConfig, TransactionLimits};

		pallet_revive::Pallet::<Runtime>::bare_call(
			RuntimeOrigin::signed(owner),
			contract,
			0u128.into(),
			TransactionLimits::WeightAndDeposit {
				weight_limit: NftClaimsSelectorWeightLimit::get(),
				deposit_limit: NftClaimsSelectorDepositLimit::get(),
			},
			data,
			&ExecConfig::new_substrate_tx(),
		)
	}
}

impl indiv_pallet_nft_claims::CollectionSelector<AccountId> for NftClaimsCollectionSelector {
	fn max_weight(collection: indiv_pallet_scarcity::CollectionId) -> Weight {
		match indiv_pallet_nft_claims::CollectionMinters::<Runtime>::get(collection) {
			Some(minter)
				if matches!(
					minter.selection,
					indiv_pallet_nft_claims::ItemSelection::Contract(_)
				) =>
			{
				Self::contract_max_weight()
			},
			_ => Weight::zero(),
		}
	}

	fn contract_max_weight() -> Weight {
		NftClaimsSelectorWeightLimit::get().saturating_add(revive_call_overhead())
	}

	fn validate(contract: sp_core::H160) -> sp_runtime::DispatchResult {
		frame_support::ensure!(
			pallet_revive::AccountInfo::<Runtime>::load_contract(&contract).is_some(),
			indiv_pallet_nft_claims::Error::<Runtime>::MinterNotAContract
		);
		Ok(())
	}

	fn select(
		owner: AccountId,
		contract: sp_core::H160,
		collection: indiv_pallet_scarcity::CollectionId,
		credit: indiv_support::credit_trees::NftClaimCredit,
	) -> Result<indiv_pallet_nft_claims::Selection, indiv_pallet_nft_claims::SelectionError> {
		let cr = Self::call(owner, contract, minter_call_data(collection, credit));
		// A trap, a revert and a malformed return all consumed metered weight, which the claim
		// charges: refunding it would let a gas-burning contract occupy block space for free.
		// Every path adds the dispatch base, which `bare_call` spends outside
		// `weight_consumed`.
		let weight_consumed = cr.weight_consumed.saturating_add(revive_call_overhead());
		let fail = |error: sp_runtime::DispatchError| indiv_pallet_nft_claims::SelectionError {
			error,
			weight_consumed,
		};
		let ret = cr.result.map_err(fail)?;
		if ret.did_revert() {
			log::debug!(
				target: "runtime::nft-claims",
				"minter contract {contract:?} reverted with 0x{}",
				sp_core::hexdisplay::HexDisplay::from(&ret.data)
			);
			return Err(fail(
				indiv_pallet_nft_claims::Error::<Runtime>::MinterContractReverted.into(),
			));
		}
		let item = decode_minter_item(&ret.data).ok_or_else(|| {
			log::debug!(
				target: "runtime::nft-claims",
				"minter contract {contract:?} returned no canonical uint32 item: 0x{}",
				sp_core::hexdisplay::HexDisplay::from(&ret.data)
			);
			fail(indiv_pallet_nft_claims::Error::<Runtime>::MinterContractInvalidReturn.into())
		})?;
		Ok(indiv_pallet_nft_claims::Selection { item, weight_consumed })
	}
}

/// Weight of revive's dispatch base for one contract call, spent on top of the metered weight
/// `bare_call` reports.
fn revive_call_overhead() -> Weight {
	<<Runtime as pallet_revive::Config>::WeightInfo as pallet_revive::WeightInfo>::call()
}

/// ABI-encode `mint(uint32 collection, bytes32 credit)`.
fn minter_call_data(
	collection: indiv_pallet_scarcity::CollectionId,
	credit: indiv_support::credit_trees::NftClaimCredit,
) -> Vec<u8> {
	let mut data = Vec::with_capacity(68);
	data.extend_from_slice(&sp_io::hashing::keccak_256(b"mint(uint32,bytes32)")[..4]);
	data.extend_from_slice(&[0u8; 28]);
	data.extend_from_slice(&collection.to_be_bytes());
	data.extend_from_slice(&credit);
	data
}

/// ABI-decode one canonical `uint32` word, which is the only return a minter may give.
fn decode_minter_item(data: &[u8]) -> Option<indiv_pallet_scarcity::ItemIndex> {
	if data.len() != 32 || data[..28] != [0u8; 28] {
		return None;
	}
	Some(u32::from_be_bytes(data[28..].try_into().ok()?))
}

impl indiv_pallet_nft_claims::Config for Runtime {
	type WeightInfo = indiv_pallet_nft_claims::weights::SubstrateWeight<Runtime>;
	type EnsureGameChainOrigin = EnsureNotifierSibling;
	type MaxTreesPerMessage = ConstU32<32>;
	type EnsureClaimant = EnsureCreditClaimant;
	type Nfts = Scarcity;
	type CollectionSelector = NftClaimsCollectionSelector;
	// A credit tree holds at most the game chain's `AWARDS_PER_TREE` leaves, 2048, so a proof
	// carries at most 11 sibling hashes. 16 covers 65536 leaves, leaving room for that constant to
	// grow without stranding the tail of a tree.
	type MaxProofNodes = ConstU32<16>;
	// The game pallet's `AWARDS_PER_TREE`, which is the most leaves one tree carries.
	// `ClaimedLeaves` holds one bit per leaf, so a tree costs 256 bytes there, and a tree over this
	// bound is refused rather than stored with leaves this chain cannot spend.
	type MaxCreditsPerTree = ConstU32<2048>;
	type UnixTime = Timestamp;
	type TreeTtl = CreditTreeTtl;
	// Above `MaxTreeDeletionsPerMessage`, so one sweep drops no deletion of its own, and with room
	// for the trees fully claimed in the meantime.
	type MaxQueuedTreeDeletions = ConstU32<128>;
	type MaxTreeDeletionsPerMessage = ConstU32<64>;
	type XcmRouter = NoopXcmSender;
	type GameChainLocation = PeopleLocation;
	// Matches the `NftCredits` index in this runtime.
	type GameChainPalletIndex = ConstU8<118>;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = NftClaimsBenchmarkHelper;
}

parameter_types! {
	pub const CreditTreeTtl: u64 = 90 * 24 * 60 * 60;
}

/// What the claims benchmarks cannot set up themselves: the collection and item a claim mints
/// into, the minter contract, the clock, and the HRMP channel a deletion message goes out over.
#[cfg(feature = "runtime-benchmarks")]
pub struct NftClaimsBenchmarkHelper;
#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_nft_claims::BenchmarkHelper<AccountId> for NftClaimsBenchmarkHelper {
	fn prepare_collection(
		owner: &AccountId,
		collection: indiv_pallet_scarcity::CollectionId,
		item: indiv_pallet_scarcity::ItemIndex,
	) {
		use frame_support::traits::fungible::Mutate;

		let owner = owner.clone();
		let _ = Balances::set_balance(&owner, ExistentialDeposit::get().saturating_mul(1_000_000));

		while indiv_pallet_scarcity::NextCollectionId::<Runtime>::get() <= collection {
			Scarcity::do_create_collection(owner.clone()).expect("collection is created; qed");
		}
		while indiv_pallet_scarcity::Collections::<Runtime>::get(collection)
			.expect("the collection was just created; qed")
			.next_item_index <=
			item
		{
			Scarcity::do_define_item(
				owner.clone(),
				collection,
				indiv_pallet_scarcity::Transferability::Transferable,
				alloc::vec::Vec::new(),
			)
			.expect("item is defined; qed");
		}
	}

	fn prepare_contract(owner: &AccountId) -> sp_core::H160 {
		use pallet_revive::call_builder::{Contract, VmBinaryModule};

		Contract::<Runtime>::with_caller(
			owner.clone(),
			VmBinaryModule::dummy(),
			alloc::vec::Vec::new(),
		)
		.expect("benchmark minter contract is deployed; qed")
		.address
	}

	fn set_unix_time(secs: u64) {
		// `pallet_timestamp` holds the clock in milliseconds, and its `set` is an inherent, so this
		// writes the value straight to storage.
		pallet_timestamp::Now::<Runtime>::put(secs.saturating_mul(1_000));
	}

	fn open_game_chain_channel(_max_message_size: u32) {
		// `NoopXcmSender` takes a deletion message without a channel.
	}
}

impl indiv_pallet_members_subscriber::Config for Runtime {
	type WeightInfo = indiv_pallet_members_subscriber::weights::SubstrateWeight<Runtime>;
	type Crypto = indiv_support::crypto::BandersnatchVrfVerifiable;
	type XcmSender = NoopXcmSender;
	type RingRootsNotifier = RingRootsNotifierEndpoint;
	type SelfParaId = MembersSubscriberSelfParaId;
	type MaxMissingRootsPerCollection = ConstU32<255>;
	type MaxDeletedRingsPerCollection = ConstU32<100>;
	type MaxGapScanPerCall = ConstU32<32>;
	type GapScanCooldownSeconds = ConstU64<60>;
	type PurgePageSize = ConstU32<100>;
	type EnsureNotifierOrigin = EnsureNotifierSibling;
	type EnsureTerminationOrigin = EitherOfDiverse<EnsureRoot<AccountId>, EnsureNotifierSibling>;
	type MaxCollections = ConstU32<10>;
	type UnixTime = Timestamp;
	type ReplayCooldownSeconds = ConstU64<60>;
	type MaxUpdatesPerBatch = ConstU32<10>;
	type ReplayWarningThreshold = ConstU32<5>;
	type ReplayAbandonThreshold = ConstU32<10>;
	type MaxRecentRootsPerRing = ConstU32<3>;
	type OldRootRetentionDuration = ConstU64<3600>;
	type OffchainWorkerInterval = ConstU32<1>;
}

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_members_subscriber::benchmarking::BenchmarkHelper<Runtime> for Runtime {
	fn init() {
		// Timestamp advanced beyond `ReplayCooldownSeconds` (60s) so
		// `authorize_replay_missing_roots` passes the cooldown check.
		pallet_timestamp::Now::<Runtime>::put(120_000u64);

		// `NoopXcmSender` takes a replay request without a channel.
	}

	fn mock_ring_root(seed: u32) -> indiv_pallet_members_subscriber::types::MembersOf<Runtime> {
		use indiv_support::{
			crypto::{BandersnatchSuite, BandersnatchVrfVerifiable},
			genesis::ring_verifier_builder_params,
		};
		use verifiable::{ring::RingDomainSize, GenerateVerifiable};

		type Crypto = BandersnatchVrfVerifiable;
		let domain = RingDomainSize::Domain11;
		let chunks = ring_verifier_builder_params::<BandersnatchSuite>(domain);

		let secret = Crypto::new_secret(alias_bench_entropy(seed));
		let member = Crypto::member_from_secret(&secret);

		let mut intermediate = Crypto::start_members(domain);
		Crypto::push_members(&mut intermediate, core::iter::once(member), |range| {
			Ok(chunks[range].to_vec())
		})
		.expect("push_members succeeds for a single member");
		Crypto::finish_members(intermediate)
	}
}

#[cfg(feature = "runtime-benchmarks")]
fn alias_bench_entropy(seed: u32) -> [u8; 32] {
	let mut entropy = [0u8; 32];
	entropy[..4].copy_from_slice(&seed.to_le_bytes());
	entropy
}

parameter_types! {
	pub const PeopleRingExponent: indiv_support::traits::RingExponent =
		indiv_support::traits::RingExponent::R2e9;
	pub const PeopleLiteRingExponent: indiv_support::traits::RingExponent =
		indiv_support::traits::RingExponent::R2e9;
}

// Values of `alias_accounts` that a parachain runtime keeps in `pallet_parameters`. `AliasFee` is
// in storage, because the benchmarks set it.
parameter_types! {
	/// PGAS burned on each paid alias registration or account swap.
	/// `None` closes alias registration.
	pub storage AliasFee: Option<Balance> = None;
	pub const StaleAliasSweepInterval: BlockNumber = HOURS;
}

#[cfg(feature = "runtime-benchmarks")]
const BENCH_ALIAS_CONTEXT: indiv_support::traits::Context = *b"pop:ah-bench-context            ";

impl indiv_pallet_alias_accounts::Config for Runtime {
	type WeightInfo = indiv_pallet_alias_accounts::weights::SubstrateWeight<Runtime>;
	type MemberService = MembersSubscriber;
	type UnixTime = Timestamp;
	type ProofValidityWindow = ConstU64<300>;
	// Above `MembersSubscriber`'s `OldRootRetentionDuration`, which is how long a superseded
	// revision keeps resolving: a consumer reading the mapping without checking the revision has
	// this long to stop relying on it.
	type MappingRetention = ConstU64<{ 90 * 24 * 60 * 60 }>;
	type PeopleLiteRingExponent = PeopleLiteRingExponent;
	type PeopleRingExponent = PeopleRingExponent;
	type Fungibles = Assets;
	type PgasAssetId = PgasAssetId;
	type AliasFee = AliasFee;
	// Kept non-zero: a zero interval would divide by zero in the sweep.
	type OffchainWorkerInterval = StaleAliasSweepInterval;
	// A sweep verifies every mapping in the batch twice, once in `authorize` and once in the call,
	// and the pallet's `integrity_test` holds that pair to half of `Normal.max_extrinsic`.
	type MaxStaleAliasBatch = ConstU32<32>;
}

#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_alias_accounts::benchmarking::BenchmarkHelper<Runtime> for Runtime {
	fn set_time(seconds: u64) {
		pallet_timestamp::Now::<Runtime>::put(seconds.saturating_mul(1_000));
	}

	fn allowed_context() -> indiv_support::traits::Context {
		BENCH_ALIAS_CONTEXT
	}

	fn mock_proof(
		seed: u32,
		context: indiv_support::traits::Context,
		msg: &[u8],
	) -> (indiv_pallet_alias_accounts::ProofOf<Runtime>, indiv_support::traits::Alias) {
		use indiv_support::crypto::BandersnatchVrfVerifiable;
		use verifiable::{ring::RingDomainSize, GenerateVerifiable};
		type Crypto = BandersnatchVrfVerifiable;

		let secret = Crypto::new_secret(alias_bench_entropy(seed));
		let member = Crypto::member_from_secret(&secret);

		let commitment = Crypto::open(RingDomainSize::Domain11, &member, core::iter::once(member))
			.expect("open succeeds for single-member ring");
		Crypto::create(commitment, &secret, &context[..], msg)
			.expect("create succeeds for valid commitment")
	}

	/// Seed a single-member Bandersnatch ring at `(identifier, ring_index)` in members-subscriber
	/// storage and return a real ring-VRF proof for that ring against `context` + `message`.
	fn create_proof_for_revision(
		identifier: &indiv_support::traits::Identifier,
		ring_index: indiv_support::traits::RingIndex,
		revision: indiv_support::traits::RevisionIndex,
		context: &indiv_support::traits::Context,
		message: &[u8],
	) -> indiv_pallet_alias_accounts::ProofOf<Runtime> {
		use indiv_support::{
			crypto::{BandersnatchSuite, BandersnatchVrfVerifiable},
			genesis::ring_verifier_builder_params,
		};
		use verifiable::{ring::RingDomainSize, GenerateVerifiable};

		type Crypto = BandersnatchVrfVerifiable;

		// Derive the domain from the runtime's configured exponent for this collection so
		// the proof's verifier params match what alias-accounts uses to validate.
		let ring_exponent = if identifier == indiv_support::traits::PEOPLE_LITE_IDENTIFIER {
			<Runtime as indiv_pallet_alias_accounts::Config>::PeopleLiteRingExponent::get()
		} else {
			<Runtime as indiv_pallet_alias_accounts::Config>::PeopleRingExponent::get()
		};
		let domain: RingDomainSize =
			ring_exponent.try_into().expect("RingExponent maps to RingDomainSize");
		let chunks = ring_verifier_builder_params::<BandersnatchSuite>(domain);

		let secret = Crypto::new_secret([42u8; 32]);
		let member = Crypto::member_from_secret(&secret);

		let mut intermediate = Crypto::start_members(domain);
		Crypto::push_members(&mut intermediate, core::iter::once(member), |range| {
			Ok(chunks[range].to_vec())
		})
		.expect("push_members succeeds for a single member");
		let root = Crypto::finish_members(intermediate);

		// The bench fills the sliding window with mock records before calling us; replace
		// the record matching `revision` with our real Bandersnatch commitment so
		// `verify_proof` against the bench-chosen target revision succeeds.
		let mut roots = indiv_pallet_members_subscriber::Pallet::<Runtime>::current_ring_roots(
			identifier, ring_index,
		)
		.expect("seed_ring populates RingRoots before create_proof_for_revision");
		let idx = roots
			.iter()
			.position(|r| r.revision == revision)
			.expect("requested revision must be present in seeded roots");
		roots[idx].root = root;
		indiv_pallet_members_subscriber::Pallet::<Runtime>::set_current_ring_roots(
			identifier, ring_index, roots,
		);
		indiv_pallet_members_subscriber::RingCollectionExponents::<Runtime>::insert(
			*identifier,
			ring_exponent,
		);

		let commitment = Crypto::open(domain, &member, core::iter::once(member)).expect("open");
		let (proof, _alias) =
			Crypto::create(commitment, &secret, &context[..], message).expect("create proof");
		proof
	}

	/// Idempotently creates the PGAS asset under `PgasAdmin` so paid-alias benchmarks have
	/// a destination for fee transfers.
	fn setup_pgas_asset() {
		use frame_support::traits::fungibles::{Create, Inspect};
		if !<Assets as Inspect<AccountId>>::asset_exists(PgasAssetId::get()) {
			<Assets as Create<AccountId>>::create(
				PgasAssetId::get(),
				PgasAdmin::get(),
				true,
				PgasMinBalance::get(),
			)
			.expect("create pgas asset");
		}
	}

	fn set_alias_fee(fee: Balance) {
		AliasFee::set(&Some(fee));
	}

	fn max_ring_revisions() -> u32 {
		<Runtime as indiv_pallet_members_subscriber::Config>::MaxRecentRootsPerRing::get()
	}

	fn seed_ring(
		collection: indiv_support::traits::Identifier,
		ring: indiv_support::traits::RingIndex,
		revisions: u32,
		source_time: u64,
	) {
		use indiv_pallet_members_subscriber::types::RingCommitmentRecord;
		use sp_runtime::BoundedVec;

		let ring_exponent = if collection == *indiv_support::traits::PEOPLE_LITE_IDENTIFIER {
			<Runtime as indiv_pallet_alias_accounts::Config>::PeopleLiteRingExponent::get()
		} else {
			<Runtime as indiv_pallet_alias_accounts::Config>::PeopleRingExponent::get()
		};
		indiv_pallet_members_subscriber::RingCollectionExponents::<Runtime>::insert(
			collection,
			ring_exponent,
		);

		let mut roots: BoundedVec<
			RingCommitmentRecord<Runtime>,
			<Runtime as indiv_pallet_members_subscriber::Config>::MaxRecentRootsPerRing,
		> = BoundedVec::new();
		for i in 0..revisions {
			let root =
				<Runtime as indiv_pallet_members_subscriber::benchmarking::BenchmarkHelper<
					Runtime,
				>>::mock_ring_root(i);
			roots
				.try_push(RingCommitmentRecord {
					root,
					revision: i,
					source_time,
					source_sequence: 1,
				})
				.expect("revisions bounded by max_ring_revisions");
		}
		indiv_pallet_members_subscriber::Pallet::<Runtime>::set_current_ring_roots(
			&collection,
			ring,
			roots,
		);
	}
}

parameter_types! {
	pub const PgasPalletId: PalletId = PalletId(*b"py/pgas ");
	pub PgasAdmin: AccountId =
		AccountIdConversion::<AccountId>::into_account_truncating(&PgasPalletId::get());
	pub PgasAssetId: u32 = 2_000_000_000;
	pub PgasMinBalance: Balance = ExistentialDeposit::get() / 10;
	pub PgasClaimAmount: Balance = 5000 * PgasMinBalance::get();
}

impl indiv_pallet_pgas::Config for Runtime {
	type WeightInfo = indiv_pallet_pgas::weights::SubstrateWeight<Runtime>;
	type Suffix = NetworkSuffix;
	type MembershipProver = MembersSubscriber;
	type Clock = Timestamp;
	type Fungibles = Assets;
	type PgasAssetId = PgasAssetId;
	type PgasClaimAmount = PgasClaimAmount;
	type MaxClaimsPerPeriodPerPerson = ConstU32<100>;
	type MaxClaimsPerPeriodPerLitePerson = ConstU32<40>;
	type MaxPgasClaimRecordCleanupPerCall = ConstU32<20>;
	// Enough for setting an alias account
	type MaxPgasClaimsPerBatch = ConstU32<5>;
	type PgasAdmin = PgasAdmin;
	type PgasMinBalance = PgasMinBalance;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = PgasBenchHelper;
}

#[cfg(feature = "runtime-benchmarks")]
pub struct PgasBenchHelper;
#[cfg(feature = "runtime-benchmarks")]
impl indiv_pallet_pgas::benchmarking::BenchmarkHelper<Runtime> for PgasBenchHelper {
	fn set_time(now: core::time::Duration) {
		pallet_timestamp::Now::<Runtime>::put(now.as_millis() as u64);
	}

	/// Seed a single-member Bandersnatch ring at `(identifier, ring_index)` in members-subscriber
	/// storage and return a real ring-VRF proof for that ring against `contexts` + `message`.
	fn seed_and_create_proof(
		identifier: &indiv_support::traits::Identifier,
		ring_index: indiv_support::traits::RingIndex,
		contexts: &[indiv_support::traits::Context],
		message: &[u8],
	) -> indiv_pallet_pgas::ProofOf<Runtime> {
		use indiv_support::{
			crypto::{BandersnatchSuite, BandersnatchVrfVerifiable},
			genesis::ring_verifier_builder_params,
		};
		use verifiable::{ring::RingDomainSize, GenerateVerifiable};

		type Crypto = BandersnatchVrfVerifiable;
		let domain = RingDomainSize::Domain11;
		let chunks = ring_verifier_builder_params::<BandersnatchSuite>(domain);

		let secret = Crypto::new_secret([42u8; 32]);
		let member = Crypto::member_from_secret(&secret);

		let mut intermediate = Crypto::start_members(domain);
		Crypto::push_members(&mut intermediate, core::iter::once(member), |range| {
			Ok(chunks[range].to_vec())
		})
		.expect("push_members succeeds for a single member");
		let root = Crypto::finish_members(intermediate);

		let revision = 1u32;
		let record = indiv_pallet_members_subscriber::types::RingCommitmentRecord::<Runtime> {
			root,
			revision,
			source_time: pallet_timestamp::Now::<Runtime>::get() / 1_000,
			source_sequence: 1,
		};
		let mut roots: frame_support::BoundedVec<_, _> = Default::default();
		roots.try_push(record).expect("MaxRecentRootsPerRing > 0");
		indiv_pallet_members_subscriber::Pallet::<Runtime>::set_current_ring_roots(
			identifier, ring_index, roots,
		);
		indiv_pallet_members_subscriber::RingCollectionExponents::<Runtime>::insert(
			*identifier,
			indiv_support::traits::RingExponent::R2e9,
		);

		let commitment = Crypto::open(domain, &member, core::iter::once(member)).expect("open");
		let context_slices = contexts.iter().map(|c| &c[..]).collect::<alloc::vec::Vec<_>>();
		let (proof, _aliases) =
			Crypto::create_multi_context(commitment, &secret, &context_slices, message)
				.expect("create proof");
		proof
	}
}
