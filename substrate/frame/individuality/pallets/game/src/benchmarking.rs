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

//! Proof-of-Personhood Game pallet benchmarking.

use super::*;

use codec::Encode;
use frame_benchmarking::v2::{benchmarks, *};

pub trait BenchmarkHelper<AccountSignature, AccountId, AirdropAssetId> {
	/// The footprint of [`Self::V2PlayDeposit`].
	type V2PlayDepositFootprint: From<u32>;
	/// The play deposit of storage version 2, which the benchmark of
	/// [`migration::v3::MigrateV2ToV3`] releases.
	type V2PlayDeposit: frame_support::traits::Consideration<
		AccountId,
		Self::V2PlayDepositFootprint,
	>;

	/// Creates an account deterministically from seed.
	fn create_account(seed: u64) -> AccountId;
	/// Creates a signature for a given message using an account.
	fn sign_account(seed: u64, msg: &[u8]) -> AccountSignature;
	/// Moves in time away from the genesis block.
	/// Depends on `UnixTime` implementation.
	/// Needed due to the fact that pallet_timestamp::now() fails at genesis block.
	fn set_valid_time();
	fn set_time(now: core::time::Duration);
	/// An asset id for the airdrop.
	fn airdrop_asset_id() -> AirdropAssetId;
}

#[benchmarks(
	where T: indiv_pallet_airdrop::Config
		+ Config<
			AirdropAssetId = indiv_pallet_airdrop::AssetIdOf<T>,
			AirdropAssetBalance = indiv_pallet_airdrop::AssetBalanceOf<T>,
			Airdrop = indiv_pallet_airdrop::Pallet<T>
		>,
	<T as indiv_pallet_airdrop::Config>::Fungibles:
		frame_support::traits::fungibles::Create<T::AccountId>,
)]
// Public so that `indiv-pallet-nft-credits` can run the benchmarks that award credits against its
// buffers. The game's mock awards nothing.
pub mod benches {
	use super::*;

	use alloc::vec::Vec;
	use frame_support::{
		assert_ok,
		dispatch::RawOrigin,
		migrations::SteppedMigration,
		pallet_prelude::{One, StorageVersion},
		storage::unhashed,
		traits::{
			fungibles::{Create, Inspect, Mutate},
			Authorize, Consideration, ConstU32, EnsureOrigin, EnsureOriginWithArg, UnixTime,
		},
		weights::WeightMeter,
		BoundedVec,
	};
	use indiv_pallet_score::{
		AbsenceGraceSchedule, AbsenceGraceTier, AbsenceGraceTiers, PersonhoodThresholdSchedule,
		PersonhoodThresholdTier, MAX_PERSONHOOD_THRESHOLD_TIERS,
	};
	use indiv_support::traits::{AddOnlyPeopleTrait, CountedMembers, PersonalId};
	use migration::v3::{v2, Cursor, MigrateV2ToV3};
	use sp_core::Get;
	use sp_runtime::{transaction_validity::TransactionSource, DispatchResult, Saturating};

	type Fungibles<T> = <T as indiv_pallet_airdrop::Config>::Fungibles;

	type PeopleOf<T> = <T as indiv_pallet_score::Config>::People;

	const DEFAULT_IDENTIFIER_KEY: CommunicationIdentifier = [42u8; 65];

	/// The play deposit of storage version 2 that the runtime benchmarks with.
	type V2PlayDepositOf<T> = <<T as Config>::BenchmarkHelper as BenchmarkHelper<
		<T as Config>::AccountSignature,
		<T as frame_system::Config>::AccountId,
		<T as Config>::AirdropAssetId,
	>>::V2PlayDeposit;

	/// The footprint of [`V2PlayDepositOf`].
	type V2PlayDepositFootprintOf<T> = <<T as Config>::BenchmarkHelper as BenchmarkHelper<
		<T as Config>::AccountSignature,
		<T as frame_system::Config>::AccountId,
		<T as Config>::AirdropAssetId,
	>>::V2PlayDepositFootprint;

	/// The migration to storage version 3 with the play deposit that the runtime benchmarks with.
	type MigrateV2ToV3Of<T> = MigrateV2ToV3<T, V2PlayDepositOf<T>, V2PlayDepositFootprintOf<T>>;

	/// Signs the new account `who` up for the current game, as a lite invite does.
	fn bench_sign_up_new_account<T: Config>(who: T::AccountId) -> DispatchResult {
		Pallet::<T>::sign_up_inner(SignUpArgs::Account {
			who,
			identifier_key: DEFAULT_IDENTIFIER_KEY,
			sign_up: AccountSignUp::LiteInvite,
			airdrops: None,
		})
	}

	/// Make `who` a `Recognized` participant backed by a real person in
	/// [`indiv_pallet_score::Config::People`], so offboarding them exercises the personhood
	/// suspension. The participant entry must already exist. Returns the personal id.
	fn make_recognized_participant<T: Config>(
		who: &AccountOrPerson<T::AccountId>,
	) -> Result<PersonalId, BenchmarkError> {
		PeopleOf::<T>::initialize_people_collection();
		let id = PeopleOf::<T>::reserve_new_id();
		let (key, _) = PeopleOf::<T>::mock_key(id);
		PeopleOf::<T>::recognize_personhood(id, Some(key))?;
		indiv_pallet_score::Participants::<T>::mutate(who, |p| {
			p.as_mut().expect("participant entry exists").recognition =
				indiv_pallet_score::Recognition::Recognized { id, newly_recognized: false };
		});
		Ok(id)
	}

	/// Valid prize for benchmark schedules.
	fn bench_airdrop_prize<T: Config>(
	) -> indiv_pallet_airdrop::types::AirdropPrize<T::AirdropAssetId, T::AirdropAssetBalance> {
		indiv_pallet_airdrop::types::AirdropPrize {
			asset_id: <T as Config>::BenchmarkHelper::airdrop_asset_id(),
			asset_amount: 1u32.into(),
			max_winners: 1,
			winner_cap: sp_runtime::Permill::one(),
		}
	}

	/// `n` valid airdrops for benchmark schedules, drawn one day apart.
	fn bench_airdrops<T: Config>(
		n: u32,
	) -> BoundedVec<
		GameAirdrop<T::AirdropAssetId, T::AirdropAssetBalance>,
		ConstU32<{ MAX_GAME_AIRDROPS as u32 }>,
	> {
		/// Seconds in a day (24 * 60 * 60), used to space benchmark airdrops one day apart.
		const SECONDS_PER_DAY: u32 = 24 * 60 * 60;

		(0..n)
			.map(|i| GameAirdrop {
				draw_offset: i.saturating_mul(SECONDS_PER_DAY),
				claim_window: SECONDS_PER_DAY,
				prize: bench_airdrop_prize::<T>(),
			})
			.collect::<Vec<_>>()
			.try_into()
			.expect("n is bounded by MAX_GAME_AIRDROPS")
	}

	/// Returns the play time of a game whose registration starts at `registration_start`.
	///
	/// The result follows the configured phase durations, so that a benchmark sets up a valid game
	/// whatever durations the runtime configures.
	fn bench_play_time<T: Config>(registration_start: u32) -> u32 {
		let phases = crate::types::configured_phases::<T>();
		registration_start + phases.registration + phases.shuffle + phases.post_shuffle_margin
	}

	/// Returns the earliest play time that the pallet accepts for a new game.
	///
	/// The registration of that game starts after the current time. It also starts no earlier than
	/// the end of the ongoing game.
	fn bench_next_play_time<T: Config>() -> u32 {
		let now = <T as Config>::UnixTime::now().as_secs() as u32;
		let ongoing_game_end =
			Game::<T>::get().map_or(0, |game| GameTimes::<T>::player_process_end(&game));
		bench_play_time::<T>(ongoing_game_end.max(now + 1))
	}

	/// `n` schedules that follow each other, each with the maximum airdrops.
	fn bench_schedules<T: Config>(n: u32) -> Vec<GameScheduleOf<T>> {
		let mut game_play_time = bench_next_play_time::<T>();
		(0..n)
			.map(|_| {
				let schedule = GameScheduleOf::<T> {
					game_play_time,
					rounds: T::MaxRounds::get() as u8,
					max_group_size: T::MaxGroupSize::get(),
					airdrops: bench_airdrops::<T>(MAX_GAME_AIRDROPS.into()),
					tenure_claim_window: 0,
				};
				// The registration of the next game starts when this game ends.
				game_play_time =
					bench_play_time::<T>(GameTimes::<T>::player_process_end(&schedule));
				schedule
			})
			.collect::<Vec<_>>()
	}

	/// Ensure the prize asset exists, is enabled in `indiv_pallet_airdrop::SupportedAssets`,
	/// and that `T::AirdropSource` holds enough of it to fund any schedule a benchmark may
	/// build. Idempotent.
	fn bench_setup_airdrop_funds<T>()
	where
		T: indiv_pallet_airdrop::Config
			+ Config<
				AirdropAssetId = indiv_pallet_airdrop::AssetIdOf<T>,
				AirdropAssetBalance = indiv_pallet_airdrop::AssetBalanceOf<T>,
				Airdrop = indiv_pallet_airdrop::Pallet<T>,
			>,
		<T as indiv_pallet_airdrop::Config>::Fungibles:
			frame_support::traits::fungibles::Create<T::AccountId>,
	{
		let asset_id = <T as Config>::BenchmarkHelper::airdrop_asset_id();
		let pot = indiv_pallet_airdrop::Pallet::<T>::airdrop_pot_id();

		if !<Fungibles<T> as Inspect<T::AccountId>>::asset_exists(asset_id.clone()) {
			<Fungibles<T> as Create<T::AccountId>>::create(
				asset_id.clone(),
				pot.clone(),
				true,
				1u32.into(),
			)
			.expect("create airdrop asset for bench");
		}

		let min = <Fungibles<T> as Inspect<T::AccountId>>::minimum_balance(asset_id.clone());
		if !indiv_pallet_airdrop::SupportedAssets::<T>::contains_key(&asset_id) {
			<Fungibles<T> as Mutate<T::AccountId>>::mint_into(asset_id.clone(), &pot, min)
				.expect("seed airdrop pot ED");
			indiv_pallet_airdrop::SupportedAssets::<T>::insert(&asset_id, min);
		}

		// Mint a generous multiple of the ED so any schedule a benchmark builds is fundable.
		let source = T::AirdropSource::get();
		<Fungibles<T> as Mutate<T::AccountId>>::mint_into(
			asset_id,
			&source,
			min.saturating_mul(1_000_000u32.into()),
		)
		.expect("fund AirdropSource");
	}

	/// Move the airdrop events for `game_index` from `Status::Scheduled` (where `new_game`
	/// leaves them) into `Status::Registering` so the participate paths accept the call.
	fn bench_open_airdrop_registration<T>(game_index: GameIdx, airdrop_count: u32)
	where
		T: indiv_pallet_airdrop::Config + Config,
	{
		for airdrop_index in 0..airdrop_count {
			let event_id = pallet::Pallet::<T>::airdrop_event_id(game_index, airdrop_index as u8);
			let mut event = indiv_pallet_airdrop::Events::<T>::get(event_id)
				.expect("airdrop event scheduled by new_game");
			event.status =
				indiv_pallet_airdrop::types::Status::Registering { total_participants: 0 };
			indiv_pallet_airdrop::Events::<T>::insert(event_id, event);
		}
	}

	/// Prepare the `airdrop_count` airdrop events for `game_index` to accept registrations and
	/// build the `AirdropVrfs::Alias` value (one valid proof per event) for the participant
	/// identified by `participant_origin`.
	///
	/// Alias proofs are the airdrop worst case for a sign-up: per-event ring-membership
	/// verification dominates the cheaper sr25519 VRF check used by `AirdropVrfs::Account`.
	fn bench_alias_vrfs<T>(
		game_index: GameIdx,
		airdrop_count: u32,
		participant_origin: &indiv_pallet_airdrop::types::RegistrationEntry<T::AccountId>,
	) -> AirdropVrfs<AirdropProofOf<T>>
	where
		T: indiv_pallet_airdrop::Config
			+ Config<
				AirdropAssetId = indiv_pallet_airdrop::AssetIdOf<T>,
				AirdropAssetBalance = indiv_pallet_airdrop::AssetBalanceOf<T>,
				Airdrop = indiv_pallet_airdrop::Pallet<T>,
			>,
	{
		bench_open_airdrop_registration::<T>(game_index, airdrop_count);
		let message = codec::Encode::encode(participant_origin);
		let proofs = (0..airdrop_count)
			.map(|airdrop_index| {
				let event_id =
					pallet::Pallet::<T>::airdrop_event_id(game_index, airdrop_index as u8);
				let context = indiv_pallet_airdrop::Pallet::<T>::context_for_event(
					pallet::PRODUCT_NAME,
					&event_id,
				);
				let (proof, _alias) = <<T as indiv_pallet_airdrop::Config>::BenchmarkHelper
					as indiv_pallet_airdrop::benchmarking::BenchmarkHelper<T>>::build_membership_proof(
						&context, &message, 0,
					);
				proof
			})
			.collect::<Vec<_>>()
			.try_into()
			.expect("airdrop_count is bounded by MAX_GAME_AIRDROPS");
		AirdropVrfs::Alias { proofs, ring_index: 0, revision: 0 }
	}

	/// Open registration on the `airdrop_count` airdrop events for `game_index` and build the
	/// `AirdropVrfs::Account` value (one valid signature per event) using an sr25519 keypair
	/// sourced from airdrop's benchmark helper. Returns the matching `AccountId` (which the
	/// bench must use as the call's caller — the VRFs only verify against this specific
	/// account's pubkey).
	fn bench_account_vrfs<T>(
		game_index: GameIdx,
		airdrop_count: u32,
	) -> (T::AccountId, AirdropVrfs<AirdropProofOf<T>>)
	where
		T: indiv_pallet_airdrop::Config
			+ Config<
				AirdropAssetId = indiv_pallet_airdrop::AssetIdOf<T>,
				AirdropAssetBalance = indiv_pallet_airdrop::AssetBalanceOf<T>,
				Airdrop = indiv_pallet_airdrop::Pallet<T>,
			>,
	{
		use sp_runtime::traits::TryConvert;
		bench_open_airdrop_registration::<T>(game_index, airdrop_count);
		let (account_id, pair) =
			<<T as indiv_pallet_airdrop::Config>::BenchmarkHelper
				as indiv_pallet_airdrop::benchmarking::BenchmarkHelper<T>>::account_keypair_for(0);
		let public =
			<T as indiv_pallet_airdrop::Config>::AccountIdToPublic::try_convert(account_id.clone())
				.expect("benchmark account must map to an sr25519 public key");
		let vrfs = (0..airdrop_count)
			.map(|airdrop_index| {
				let event_id =
					pallet::Pallet::<T>::airdrop_event_id(game_index, airdrop_index as u8);
				let transcript =
					indiv_pallet_airdrop::vrf::transcript_for_event(&event_id, &public);
				indiv_pallet_airdrop::benchmarking::vrf_sign_via_schnorrkel(&pair, transcript)
			})
			.collect::<Vec<_>>()
			.try_into()
			.expect("airdrop_count is bounded by MAX_GAME_AIRDROPS");
		(account_id, AirdropVrfs::Account(vrfs))
	}

	#[benchmark]
	fn start_game() -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// Worst case: a full schedule list whose first game carries the maximum airdrops.
		assert_ok!(pallet::Pallet::<T>::schedule_games(
			RawOrigin::Root.into(),
			bench_schedules::<T>(T::MaxGameSchedules::get())
		));
		assert_eq!(pallet::Pallet::<T>::next_step(), Some(NextStep::StartGame));

		#[extrinsic_call]
		_(RawOrigin::Authorized, 0u32.into());

		let game = Game::<T>::get().expect("Game should exist");
		assert_eq!(game.state, GameState::Registration { next_player_index: 0 });
		assert_eq!(u32::from(game.airdrops_scheduled), u32::from(MAX_GAME_AIRDROPS));
		assert_eq!(GameSchedules::<T>::get().len() as u32, T::MaxGameSchedules::get() - 1);

		Ok(())
	}

	/// A game in registration with `n` airdrop events and `max_group_size` one above
	/// `MinGroupSize`. `MinGroupSize` sign-ups then take the shuffle branch of `end_registration`.
	/// None takes the cancel branch. The airdrop funds are set up by the caller.
	fn bench_game_with_airdrops<T: Config>(n: u32) -> GameScheduleOf<T> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		let schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MinGroupSize::get() + 1,
			airdrops: bench_airdrops::<T>(n),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));
		schedule
	}

	/// Moves time to the registration end of `schedule`. That makes `end_registration` due.
	fn bench_pass_registration_end<T: Config>(schedule: &GameScheduleOf<T>) {
		let registration_end = GameTimes::<T>::registration_end(schedule);
		<T as Config>::BenchmarkHelper::set_time(Duration::from_secs(registration_end.into()));
		assert_eq!(pallet::Pallet::<T>::next_step(), Some(NextStep::EndRegistration));
	}

	#[benchmark]
	fn end_registration_shuffle() -> Result<(), BenchmarkError> {
		let schedule = bench_game_with_airdrops::<T>(0);
		// One group of `max_group_size - 1` players is the smallest acceptable player count.
		for i in 0..T::MinGroupSize::get() {
			let player: T::AccountId = account("player", i, i);
			assert_ok!(bench_sign_up_new_account::<T>(player));
		}
		bench_pass_registration_end::<T>(&schedule);
		let game_index = GameIndex::<T>::get();

		#[extrinsic_call]
		end_registration(RawOrigin::Authorized, game_index, 0u32.into());

		let game = Game::<T>::get().expect("Game should exist");
		assert_eq!(
			game.state,
			GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } }
		);

		Ok(())
	}

	// `n` is the number of airdrop events the cancellation cancels.
	#[benchmark]
	fn end_registration_cancel(
		n: Linear<0, { MAX_GAME_AIRDROPS as u32 }>,
	) -> Result<(), BenchmarkError> {
		bench_setup_airdrop_funds::<T>();
		let schedule = bench_game_with_airdrops::<T>(n);
		bench_pass_registration_end::<T>(&schedule);
		let game_index = GameIndex::<T>::get();

		#[extrinsic_call]
		end_registration(RawOrigin::Authorized, game_index, 0u32.into());

		let game = Game::<T>::get().expect("Game should exist");
		assert!(matches!(game.state, GameState::Cancelling { .. }));

		Ok(())
	}

	#[benchmark]
	fn authorize_game_step() -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// Heaviest branch of `next_step`: no game. That branch decodes the length of
		// `GameSchedules` and pulls the whole value into the proof. Full list, maximum airdrops per
		// schedule.
		assert_ok!(pallet::Pallet::<T>::schedule_games(
			RawOrigin::Root.into(),
			bench_schedules::<T>(T::MaxGameSchedules::get())
		));
		let call = Call::<T>::start_game { discriminator: 0u32.into() };

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.ok_or("call must require authorization")??;
		}

		Ok(())
	}

	#[benchmark]
	fn game_step_base() -> Result<(), BenchmarkError> {
		bench_game_with_airdrops::<T>(0);
		let game_index = GameIndex::<T>::get();

		// The overhead of a metered step call before its inner function runs.
		#[block]
		{
			frame_system::ensure_authorized(<<T as frame_system::Config>::RuntimeOrigin as From<
				RawOrigin<T::AccountId>,
			>>::from(RawOrigin::Authorized))
			.map_err(sp_runtime::DispatchError::from)?;
			pallet::Pallet::<T>::current_game(game_index)?;
		}

		Ok(())
	}

	#[benchmark]
	fn shuffles_base() -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		let game = GameInfo {
			index: 0,
			registration_ends: 0,
			shuffle_deadline: 1, // to not fail at deadline check
			game_date: 0,
			report_ends: 0,
			state: GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } },
			max_group_size: T::MaxGroupSize::get(),
			rounds: T::MaxRounds::get() as u8,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		};

		let mut meter = WeightMeter::new();

		#[block]
		{
			pallet::Pallet::<T>::shuffles(&mut meter, game);
		}

		assert_eq!(Game::<T>::get().unwrap().state, GameState::Reporting { player_count: 0 });

		Ok(())
	}

	#[benchmark]
	fn shuffle_step_insert(n: Linear<1, { T::MaxRounds::get() }>) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		let rounds = n.try_into().unwrap();

		// One game exists
		let schedule = crate::types::GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds,
			max_group_size: T::MinGroupSize::get() + 1,
			airdrops: bench_airdrops::<T>(1),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));

		// Two users join the game
		let alice: T::AccountId = account("Alice", 0, 0);
		let bob: T::AccountId = account("Bob", 1, 0);

		assert_ok!(bench_sign_up_new_account::<T>(alice.clone()));
		assert_ok!(bench_sign_up_new_account::<T>(bob.clone()));

		let parent_hash = frame_system::Pallet::<T>::parent_hash();
		let rounds = n.try_into().unwrap();
		let mut last_key = None;
		let mut pending_attendance = 0u32;

		// Do one shuffle step insert.
		assert_eq!(
			pallet::Pallet::<T>::shuffle_step_insert(
				&mut last_key,
				&mut pending_attendance,
				rounds,
				&parent_hash
			),
			StepResult::Continue
		);

		// Benchmark the second one.
		#[block]
		{
			let _ = pallet::Pallet::<T>::shuffle_step_insert(
				&mut last_key,
				&mut pending_attendance,
				rounds,
				&parent_hash,
			);
		}

		for round in 0..rounds {
			assert_eq!(ShuffleNotRecognized::<T>::iter_prefix(round).count(), 2);
		}

		Ok(())
	}

	#[benchmark]
	fn shuffle_step_retrieve(n: Linear<1, { T::MaxRounds::get() }>) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		let rounds = n.try_into().unwrap();

		// One game exists
		let schedule = crate::types::GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds,
			max_group_size: T::MinGroupSize::get() + 1,
			airdrops: bench_airdrops::<T>(1),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));

		// Two users join the game
		let alice: T::AccountId = account("Alice", 0, 0);
		let bob: T::AccountId = account("Bob", 1, 0);

		assert_ok!(bench_sign_up_new_account::<T>(alice.clone()));
		assert_ok!(bench_sign_up_new_account::<T>(bob.clone()));

		let parent_hash = frame_system::Pallet::<T>::parent_hash();
		let rounds = n.try_into().unwrap();
		let mut last_key = None;
		let mut pending_attendance = 0u32;

		let _ = pallet::Pallet::<T>::shuffle_step_insert(
			&mut last_key,
			&mut pending_attendance,
			rounds,
			&parent_hash,
		);
		let _ = pallet::Pallet::<T>::shuffle_step_insert(
			&mut last_key,
			&mut pending_attendance,
			rounds,
			&parent_hash,
		);

		for round in 0..rounds {
			assert_eq!(ShuffleNotRecognized::<T>::iter_prefix(round).count(), 2);
		}

		let mut phase = ShuffleRetrievePhase::NotRecognized { recognized_count: 0 };
		let mut next_index = 0;
		let mut cached_last_keys = vec![None; usize::from(rounds)];

		// Do one shuffle step retrieve.
		let _ = pallet::Pallet::<T>::shuffle_step_retrieve(
			&mut next_index,
			&mut phase,
			&mut cached_last_keys,
			rounds,
		);

		// Benchmark the second one.
		#[block]
		{
			let _ = pallet::Pallet::<T>::shuffle_step_retrieve(
				&mut next_index,
				&mut phase,
				&mut cached_last_keys,
				rounds,
			);
		}

		// Both users get assigned different indexes and are stored in both mapping storage items
		let alice_aop = AccountOrPerson::Account(alice);
		let bob_aop = AccountOrPerson::Account(bob);

		for round in 0..rounds {
			assert_eq!(ShuffleNotRecognized::<T>::iter_prefix(round).count(), 0);

			let alice_index = PlayerToIndex::<T>::get(&alice_aop).unwrap()[round as usize];
			let bob_index = PlayerToIndex::<T>::get(&bob_aop).unwrap()[round as usize];

			assert_eq!(IndexToPlayer::<T>::get((round, alice_index)), Some(alice_aop.clone()));
			assert_eq!(IndexToPlayer::<T>::get((round, bob_index)), Some(bob_aop.clone()));
		}

		Ok(())
	}

	#[benchmark]
	fn shuffle_step_compute_weights(
		// `p` is the swept product `rounds * group_size`. The per-call cost scales with
		// `rounds * (group_size - 1)` inner iterations, a product that a separable
		// `f(group_size, rounds)` weight cannot model, so we sweep a single component over the
		// whole product range and derive the two dimensions from it below. (The benchmark macro
		// requires single-letter parameter names, hence `p` rather than a spelled-out name.)
		p: Linear<{ T::MinGroupSize::get() + 1 }, { T::MaxRounds::get() * T::MaxGroupSize::get() }>,
	) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// Split the swept product `p` back into a group size and a round count. Group size grows
		// first, up to `max_group_size`, then rounds take over for the rest of the range. This way
		// small games (a low product) are measured too, instead of only sweeping rounds at the
		// maximum group size. The runtime charges the worst case, `rounds * max_group_size`.
		let group_size = p.min(T::MaxGroupSize::get());
		let rounds = (p / group_size) as u8;
		let player_count = 2u32 * group_size;

		// One game exists with `max_group_size = group_size`.
		let schedule = crate::types::GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds,
			max_group_size: group_size,
			airdrops: bench_airdrops::<T>(1),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));

		// Sign up `2 * group_size` players so the resulting two groups are both full.
		for i in 0..player_count {
			let player: T::AccountId = account("player", i, i);
			assert_ok!(bench_sign_up_new_account::<T>(player.clone()));
		}

		// Run Step1 to insert every player into the per-round shuffle storages.
		let parent_hash = frame_system::Pallet::<T>::parent_hash();
		let mut step1_last_key = None;
		let mut pending_attendance = 0u32;
		loop {
			let r = pallet::Pallet::<T>::shuffle_step_insert(
				&mut step1_last_key,
				&mut pending_attendance,
				rounds,
				&parent_hash,
			);
			if matches!(r, StepResult::Finished) {
				break;
			}
		}

		// Run Step2 to assign player indices in every round.
		let mut next_index = 0;
		let mut phase = ShuffleRetrievePhase::Recognized;
		let mut cached_last_keys = vec![None; usize::from(rounds)];
		loop {
			let r = pallet::Pallet::<T>::shuffle_step_retrieve(
				&mut next_index,
				&mut phase,
				&mut cached_last_keys,
				rounds,
			);
			if matches!(r, StepResult::Finished) {
				break;
			}
		}

		assert_eq!(next_index, player_count);

		let ShuffleRetrievePhase::NotRecognized { recognized_count } = phase else {
			panic!("unexpected: shuffle step retrieve did not reach the not-recognized phase");
		};

		// Warm up Step3 once so the benchmarked call uses `iter_from_key`.
		let mut last_iteration = None;
		let _ = pallet::Pallet::<T>::shuffle_step_compute_weights(
			&mut last_iteration,
			rounds,
			next_index,
			recognized_count,
			group_size,
		);
		let warmup_player = last_iteration.clone().expect("warmup processed one player");

		#[block]
		{
			let _ = pallet::Pallet::<T>::shuffle_step_compute_weights(
				&mut last_iteration,
				rounds,
				next_index,
				recognized_count,
				group_size,
			);
		}

		let processed_player = last_iteration.expect("benchmark processed one player");
		assert!(processed_player != warmup_player, "benchmark must advance past the warmup player");
		let player_info = Players::<T>::get(&processed_player).expect("player should still exist");
		// All co-players are candidates (not externally recognised), so weight per voter
		// is `CandidateVoteWeight`. The player's group has `group_size` members, hence
		// `group_size - 1` voters per round.
		let expected = (T::CandidateVoteWeight::get() as u32)
			.saturating_mul((group_size - 1).saturating_mul(rounds as u32));
		let expected_u16: u16 = expected.try_into().unwrap_or(u16::MAX);
		assert_eq!(player_info.expected_max_vote_weight, expected_u16);

		Ok(())
	}

	#[benchmark]
	fn shuffle_step_start_session() -> Result<(), BenchmarkError> {
		// The session must be startable at this point.
		assert!(indiv_pallet_score::Pallet::<T>::can_start_attendance_report_session());

		// Worst-case `update_thresholds`: fill both schedules to max and set `active_count` past
		// every threshold so both `find()`s walk fully and return `None`.
		PersonhoodThresholdSchedule::<T>::put(BoundedVec::truncate_from(
			(1..=MAX_PERSONHOOD_THRESHOLD_TIERS)
				.map(|t| PersonhoodThresholdTier {
					population_size_threshold: t,
					score_threshold: 100,
				})
				.collect(),
		));
		let absence_max = AbsenceGraceTiers::bound() as u32;
		AbsenceGraceSchedule::<T>::put(BoundedVec::truncate_from(
			(1..=absence_max)
				.map(|t| AbsenceGraceTier {
					population_size_threshold: t,
					window: 8,
					allowed_misses: 7,
				})
				.collect(),
		));
		// The largest non-`u32::MAX` threshold across both schedules is
		// `max(MAX_PERSONHOOD_THRESHOLD_TIERS, AbsenceGraceTiers::bound())` (the loops
		// above use `1..=N`). Picking any `active_count` strictly above that misses every
		// tier in both schedules, so each `find()` traverses its full length.
		let largest_non_last_threshold = MAX_PERSONHOOD_THRESHOLD_TIERS.max(absence_max);
		<T as indiv_pallet_score::Config>::EnsurePerson::set_active_count(
			largest_non_last_threshold + 1,
		);

		#[block]
		{
			// Mirror the logic inside `shuffles` for the `Step4AwaitSession` step:
			// both the `can_start` check and the `start` call are on the hot path,
			// so they must be included in the benchmarked block.
			assert!(indiv_pallet_score::Pallet::<T>::can_start_attendance_report_session());
			assert!(indiv_pallet_score::Pallet::<T>::start_attendance_report_session().is_ok());
		}

		// Clean up so the benchmark leaves the pallet state consistent for the test
		// harness.
		let _ = indiv_pallet_score::Pallet::<T>::end_attendance_report_session();

		Ok(())
	}

	// Base cost: load the game, observe that there are no players left to process,
	// end the attendance report session, and transition to Step2.
	#[benchmark]
	fn player_process_step1() -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		let max_group_size = T::MaxGroupSize::get();
		let rounds = T::MaxRounds::get() as u8;
		let game_index = 0u32;

		let game = GameInfo {
			index: game_index,
			registration_ends: 0,
			shuffle_deadline: 0,
			game_date: 0,
			report_ends: 0,
			state: GameState::PlayerProcess {
				step: PlayerProcessStep::Step1ProcessPlayers {
					last_iteration: None,
					player_count: 0,
				},
			},
			max_group_size,
			rounds,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		};

		let mut meter = WeightMeter::new();

		indiv_pallet_score::Pallet::<T>::start_attendance_report_session().unwrap();
		Game::<T>::put(game);

		// All the players are processed for the given game
		#[block]
		{
			pallet::Pallet::<T>::player_process_step1(&mut meter);
		}

		// Step 1 finished and handed off to step 2.
		assert!(matches!(
			Game::<T>::get().unwrap().state,
			GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices },
		));

		Ok(())
	}

	// Per-player worst case: the target is freshly decided as Attended. The
	// iteration runs `apply_attendance` (including score payout writes), rotates a
	// full attendance history, awards all attendance NFT claim credits, pays a tenure claim of
	// `MaxTenureThresholds` credits and promotes all staged candidates.
	//
	// The block's credit buffer is one award short of full, so the awards fill it and spill into
	// the next block's buffer. That reads the most keys the awards can.
	#[benchmark]
	pub fn player_process_step1_inner_loop(
		r: Linear<1, { T::MaxRounds::get() }>,
	) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();

		let max_group_size = T::MaxGroupSize::get();
		let rounds = r as u8;
		let game_index = 0u32;
		let player_count = max_group_size;
		let target_account: T::AccountId = account("target", 0, 0);
		let target_player = AccountOrPerson::Account(target_account.clone());

		let mut game: GameInfo<T::AccountId> = GameInfo {
			index: game_index,
			registration_ends: 0,
			shuffle_deadline: 0,
			game_date: 0,
			report_ends: 0,
			state: GameState::PlayerProcess {
				step: PlayerProcessStep::Step1ProcessPlayers { last_iteration: None, player_count },
			},
			max_group_size,
			rounds,
			pending_attendance: player_count,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		};

		for i in 0..player_count {
			let mut player = Player {
				first_game: 0,
				registration: PlayerRegistration::Registered,
				sent_report: true,
				early_attendance_enactment: None,
				yes_person: max_group_size as u8 - 1,
				no_not_person: 0,
				expected_max_vote_weight: max_group_size as u16 - 1,
				vote_weight: T::CandidateVoteWeight::get(),
				credibility: PlayerCredibility::Recognized,
			};
			let account_or_person = if i == 0 {
				indiv_pallet_score::Pallet::<T>::onboard_for_recognition(&target_account)?;
				player.credibility = PlayerCredibility::Invited;
				target_player.clone()
			} else {
				let mut alias = [0u8; 32];
				let i_bytes = i.to_le_bytes();
				alias[..i_bytes.len()].copy_from_slice(&i_bytes);
				let account_or_person = AccountOrPerson::Person(alias);
				let stmt_acc: T::AccountId = account("stmt", i, i);
				AliasToStmtAccount::<T>::insert(alias, &stmt_acc);
				StmtAccountToAlias::<T>::insert(&stmt_acc, alias);
				sp_statement_store::increase_allowance_by(
					stmt_acc.clone().into(),
					T::PlayerStatementLimit::get(),
				);
				assert!(
					indiv_pallet_score::Pallet::<T>::onboard_externally_recognized(&alias).is_ok()
				);
				account_or_person
			};

			Players::<T>::insert(&account_or_person, player);

			let indices =
				BoundedVec::try_from(vec![i; rounds as usize]).expect("rounds within bound");
			PlayerToIndex::<T>::insert(&account_or_person, indices);
			for round in 0..rounds {
				IndexToPlayer::<T>::insert((round, i), &account_or_person);
			}
		}

		let mut attendance = PlayerAttendanceHistory::<T>::get(&target_player);
		for i in 0..T::MaxAttendanceHistoryDepth::get() {
			let _ = attendance.try_push(i);
		}
		PlayerAttendanceHistory::<T>::insert(&target_player, attendance);
		TenureClaims::<T>::insert(&target_player, T::MaxTenureThresholds::get());
		// Not the genesis block, whose buffer would count as built already.
		frame_system::Pallet::<T>::set_block_number(10u32.into());
		T::NftClaimCredits::benchmark_fill_buffer_but_one(game_index);

		indiv_pallet_score::Pallet::<T>::start_attendance_report_session().unwrap();
		let personhood_threshold = indiv_pallet_score::PersonhoodThreshold::<T>::get();
		indiv_pallet_score::Participants::<T>::mutate(&target_player, |maybe_participant| {
			let participant =
				maybe_participant.as_mut().expect("benchmark seeded score participant");
			participant.score = personhood_threshold.saturating_sub(1);
			participant.streak = indiv_pallet_score::Streak::Attended(1u8);
			participant.reached_personhood = false;
			participant.has_ever_reached_personhood = false;
		});
		let award_time = <T as Config>::UnixTime::now().as_secs() as u32;
		let mut last_iteration = None;
		let next_player = (
			target_player.clone(),
			Players::<T>::get(&target_player).expect("benchmark seeded target player"),
		);
		let mut iterator = Players::<T>::iter_from_key(target_player.clone());
		let mut credits_awarded = 0;
		// Worst case: the player moves to a next limit.
		let granted = T::PlayerStatementLimit::get();
		let next = granted.clone().saturating_add(StatementAllowance::new(1, 1));
		PlayerStatementLimits::<T>::put(PlayerStatementLimitsRecord {
			granted: granted.into(),
			next: Some(next.into()),
		});

		#[block]
		{
			pallet::Pallet::<T>::process_player_attendance_outcome(
				game.index,
				game.rounds,
				game.max_group_size,
				&mut game.pending_attendance,
				player_count,
				&mut last_iteration,
				next_player,
				&mut iterator,
				award_time,
				&mut credits_awarded,
			);
		}

		assert_eq!(last_iteration, Some(target_player.clone()));
		let stored = <Players<T>>::get(&target_player)
			.expect("attended player should remain in Players, not registered");
		assert_eq!(stored.registration, PlayerRegistration::NotRegistered);
		assert!(<ArchivedPlayers<T>>::get(&target_player).is_none());
		assert!(matches!(stored.credibility, PlayerCredibility::Invited));
		let attendance = PlayerAttendanceHistory::<T>::get(&target_player);
		assert_eq!(attendance.len() as u32, T::MaxAttendanceHistoryDepth::get());
		assert_eq!(attendance.last(), Some(&game_index));
		assert!(indiv_pallet_score::Pallet::<T>::reached_personhood(&target_player));
		assert_eq!(game.pending_attendance, player_count - 1);
		assert!(!TenureClaims::<T>::contains_key(&target_player));

		Ok(())
	}

	#[benchmark]
	fn player_process_step2() -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		let rounds = T::MaxRounds::get() as u8;
		Game::<T>::put(GameInfo {
			index: 0,
			registration_ends: 0,
			shuffle_deadline: 0,
			game_date: 0,
			report_ends: 0,
			state: GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices },
			max_group_size: T::MaxGroupSize::get(),
			rounds,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		});

		let mut meter = WeightMeter::new();

		#[block]
		{
			pallet::Pallet::<T>::player_process_step2(&mut meter);
		}

		assert!(Game::<T>::get().is_none(), "game should be killed after player_process_step2");

		Ok(())
	}

	#[benchmark]
	fn player_process_step2_inner_loop() -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();

		let total_entries = PLAYER_PROCESS_STEP2_CHUNK.saturating_add(1);
		let rounds = T::MaxRounds::get() as u8;
		let game_index = 1u32;
		for i in 0..total_entries {
			let mut alias = [0u8; 32];
			let i_bytes = i.to_le_bytes();
			alias[..i_bytes.len()].copy_from_slice(&i_bytes);
			let account_or_person = AccountOrPerson::Person(alias);

			let indices =
				BoundedVec::try_from(vec![i; rounds as usize]).expect("rounds within bound");
			PlayerToIndex::<T>::insert(&account_or_person, indices);
			IndexToPlayer::<T>::insert((0u8, i), &account_or_person);
			T::NftClaimCredits::benchmark_award_every_slot(game_index, &account_or_person);
		}

		#[block]
		{
			let _ = pallet::Pallet::<T>::clear_index_chunks(game_index, 1);
		}

		assert!(IndexToPlayer::<T>::iter().count() <= 1);
		assert!(PlayerToIndex::<T>::iter().count() <= 1);
		// The third map is the credits pallet's, reached through `T::NftClaimCredits`, so what it
		// costs is measured with whatever the runtime wires in and asserted in its own tests.

		Ok(())
	}

	#[benchmark]
	fn process_cancelling() -> Result<(), BenchmarkError> {
		// A game in the cancelling state exists, with the player-drain
		// sub-step already reached (so the benchmark exercises the path
		// that actually completes the cancellation).
		let game = GameInfo {
			index: 0,
			registration_ends: 0,
			shuffle_deadline: 0,
			game_date: 0,
			report_ends: 0,
			state: GameState::Cancelling {
				step: CancellingStep::Step2DrainPlayers { last_iteration: None },
			},
			max_group_size: T::MaxGroupSize::get(),
			rounds: T::MaxRounds::get() as u8,
			pending_attendance: 0,
			// `process_cancelling` never touches the airdrop — the refund happens once at the
			// transition in `on_game_cancelled` (benchmarked separately). `airdrops_scheduled` is
			// inert here; if refund logic ever moves into this path, set up a funded event.
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		};

		// No players exists for the game so `process_cancelling_step_player` should do minimal
		// computation

		let mut meter = WeightMeter::new();
		Game::<T>::put(game);

		#[block]
		{
			pallet::Pallet::<T>::process_cancelling(&mut meter);
		}

		assert!(Game::<T>::get().is_none(), "The game should be removed");

		Ok(())
	}

	#[benchmark]
	fn process_cancelling_step_shuffle() -> Result<(), BenchmarkError> {
		// Pre-populate more than one chunk worth of entries in each shuffle map so that a
		// single step does the worst-case work (a full `CANCELLING_SHUFFLE_CHUNK`-sized clear).
		let total_entries = CANCELLING_SHUFFLE_CHUNK.saturating_add(1);
		let aop: AccountOrPerson<T::AccountId> =
			AccountOrPerson::Account(<T as Config>::BenchmarkHelper::create_account(0));
		for i in 0..total_entries {
			let hash = sp_io::hashing::blake2_256(&i.to_le_bytes());
			ShuffleRecognized::<T>::insert(0u8, hash, &aop);
			ShuffleNotRecognized::<T>::insert(0u8, hash, &aop);
		}

		#[block]
		{
			let _ = pallet::Pallet::<T>::clear_shuffle_chunks(1);
		}

		// One chunk leaves the one entry beyond it in each map. The benchmark tests run on
		// uncommitted storage, where a clear removes every entry.
		assert!(ShuffleRecognized::<T>::iter().count() <= 1);
		assert!(ShuffleNotRecognized::<T>::iter().count() <= 1);

		Ok(())
	}

	#[benchmark]
	fn process_cancelling_step_player(
		n: Linear<1, { T::MaxRounds::get() }>,
	) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		let rounds = n.try_into().unwrap();

		// One game exists
		let schedule = crate::types::GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(1),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));

		// One user joins the game
		let seed = 1u64; // to match the alias in try_successful_origin
		let person: Alias = [seed as u8; 32];

		let statement_account = <T as Config>::BenchmarkHelper::create_account(seed);

		let account_or_person = AccountOrPerson::Person(person);

		let msg = (Pallet::<T>::proof_of_ownership_msg_base(), &person)
			.using_encoded(sp_io::hashing::blake2_256);
		let signature = <T as Config>::BenchmarkHelper::sign_account(
			seed,
			&Pallet::<T>::account_signing_payload(&msg),
		);

		let score_context = indiv_pallet_score::Pallet::<T>::score_context();
		let origin = T::EnsurePerson::try_successful_origin(&score_context)
			.map_err(|_| BenchmarkError::Weightless)?;

		let result = pallet::Pallet::<T>::sign_up_with_alias(
			origin,
			DEFAULT_IDENTIFIER_KEY,
			statement_account.clone(),
			signature,
			None,
		);
		assert!(result.is_ok(), "sign_up_with_alias failed: {:?}", result.err().unwrap().error);

		let indices: BoundedVec<PlayerIndex, T::MaxRounds> =
			BoundedVec::try_from(vec![0u32; rounds as usize])
				.expect("rounds <= MaxRounds by Linear bound");
		PlayerToIndex::<T>::insert(&account_or_person, indices);
		for round in 0..rounds {
			IndexToPlayer::<T>::insert((round, 0u32), &account_or_person);
		}
		assert!(PlayerToIndex::<T>::contains_key(&account_or_person));

		// The cancelled game's credit mask is dropped with the player's indices.
		let game_index = Game::<T>::get().expect("game was scheduled").index;
		T::NftClaimCredits::benchmark_award_every_slot(game_index, &account_or_person);
		// The cancelled game's tenure claim is dropped with the player.
		TenureClaims::<T>::insert(&account_or_person, T::MaxTenureThresholds::get());

		#[block]
		{
			assert!(!pallet::Pallet::<T>::process_cancelling_step_player(
				game_index, &mut None, rounds
			));
		}

		// All the player's info is reset
		let player = Players::<T>::get(&account_or_person).unwrap();
		assert_eq!(player.registration, PlayerRegistration::NotRegistered);
		assert!(!player.sent_report, "Player should have sent_report set to false");

		// All player's indices were removed
		assert!(
			!PlayerToIndex::<T>::contains_key(&account_or_person),
			"PlayerToIndex should not contain player "
		);

		// IndexToPlayer mappings were removed for all rounds
		for round in 0..rounds {
			assert!(
				IndexToPlayer::<T>::get((round, 0)).is_none(),
				"IndexToPlayer should not contain mapping for round {round}",
			);
		}

		assert!(!TenureClaims::<T>::contains_key(&account_or_person));

		Ok(())
	}

	// At zero airdrops VRF verification and airdrop registration are skipped entirely.
	#[benchmark]
	fn sign_up_with_account_not_recognized(
		n: Linear<0, { MAX_GAME_AIRDROPS as u32 }>,
	) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// A game exists and it's in registration state
		let schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(n),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));
		let game_index = Game::<T>::get().expect("game exists").index;

		let (caller, vrfs) = bench_account_vrfs::<T>(game_index, n);
		let account_or_person = AccountOrPerson::Account(caller.clone());

		// Seed the caller as an active player that is `NotRecognized` in pallet-score, so the
		// account airdrop variant is the valid one.
		indiv_pallet_score::Pallet::<T>::onboard_for_recognition(&caller)?;
		Players::<T>::insert(
			&account_or_person,
			Player {
				first_game: 0,
				registration: PlayerRegistration::NotRegistered,
				sent_report: false,
				early_attendance_enactment: None,
				yes_person: 0,
				no_not_person: 0,
				expected_max_vote_weight: 0,
				vote_weight: 0,
				credibility: PlayerCredibility::Invited,
			},
		);

		#[extrinsic_call]
		sign_up_with_account(RawOrigin::Signed(caller.clone()), DEFAULT_IDENTIFIER_KEY, Some(vrfs));

		let player = <Players<T>>::get(&account_or_person).expect("existing player record");
		assert!(player.is_registered(), "existing player marked registered for this game");
		Ok(())
	}

	// Recognized, currently-playing account signing up: onboarding is skipped, the airdrop path
	// now takes the worst case: `AirdropVrf::Alias` variant.
	#[benchmark]
	fn sign_up_with_account_recognized(
		n: Linear<0, { MAX_GAME_AIRDROPS as u32 }>,
	) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// A game exists and it's in registration state
		let schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(n),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));
		let game_index = Game::<T>::get().expect("game exists").index;

		let caller: T::AccountId = whitelisted_caller();
		let account_or_person = AccountOrPerson::Account(caller.clone());

		// Seed the caller as a player who's already been onboarded (so the sign-up reuses the
		// existing record) and is recognized in pallet-score (so the alias airdrop variant is
		// the valid one).
		indiv_pallet_score::Participants::<T>::insert(
			&account_or_person,
			indiv_pallet_score::Participant {
				score: 0,
				streak: Default::default(),
				attendance_history: Default::default(),
				credit: 0u32.into(),
				cashed_out: false,
				reached_personhood: true,
				has_ever_reached_personhood: true,
				recognition: indiv_pallet_score::Recognition::ExternallyRecognized,
				last_attended_game: None,
				attended_games_while_recognized: 0,
			},
		);
		Players::<T>::insert(
			&account_or_person,
			Player {
				first_game: 0,
				registration: PlayerRegistration::NotRegistered,
				sent_report: false,
				early_attendance_enactment: None,
				yes_person: 0,
				no_not_person: 0,
				expected_max_vote_weight: 0,
				vote_weight: 0,
				credibility: PlayerCredibility::Recognized,
			},
		);

		let participant_origin =
			indiv_pallet_airdrop::types::RegistrationEntry::Account { account_id: caller.clone() };
		let vrfs = bench_alias_vrfs::<T>(game_index, n, &participant_origin);

		#[extrinsic_call]
		sign_up_with_account(RawOrigin::Signed(caller.clone()), DEFAULT_IDENTIFIER_KEY, Some(vrfs));

		let player = <Players<T>>::get(&account_or_person).expect("existing player record");
		assert!(player.is_registered(), "existing player marked registered for this game");
		Ok(())
	}

	#[benchmark]
	fn sign_up_with_alias(
		n: Linear<0, { MAX_GAME_AIRDROPS as u32 }>,
	) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// A game exists and it's in registration state
		let game_schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(n),
			tenure_claim_window: 0,
		};
		Pallet::<T>::new_game(&game_schedule)?;
		let game_index = Game::<T>::get().expect("game exists").index;

		let seed = 1u64; // to match the alias in try_successful_origin
		let person: Alias = [seed as u8; 32];

		let statement_account = <T as Config>::BenchmarkHelper::create_account(seed);

		// Pre-seed with a different statement account so the measured call exercises
		// the heaviest Alias sub-branch: remove prev + insert new + allowance shuffle.
		let prev_stmt_account = <T as Config>::BenchmarkHelper::create_account(2u64);
		StmtAccountToAlias::<T>::insert(&prev_stmt_account, person);
		AliasToStmtAccount::<T>::insert(person, &prev_stmt_account);

		// Valid signature
		let msg = (Pallet::<T>::proof_of_ownership_msg_base(), &person)
			.using_encoded(sp_io::hashing::blake2_256);
		let signature = <T as Config>::BenchmarkHelper::sign_account(
			seed,
			&Pallet::<T>::account_signing_payload(&msg),
		);

		// Origin for the personal alias
		let score_context = indiv_pallet_score::Pallet::<T>::score_context();
		let origin = T::EnsurePerson::try_successful_origin(&score_context)
			.map_err(|_| BenchmarkError::Weightless)?;

		let participant_origin =
			indiv_pallet_airdrop::types::RegistrationEntry::Alias { alias: person };
		let vrfs = bench_alias_vrfs::<T>(game_index, n, &participant_origin);

		#[extrinsic_call]
		_(
			origin as T::RuntimeOrigin,
			DEFAULT_IDENTIFIER_KEY,
			statement_account.clone(),
			signature,
			Some(vrfs),
		);

		// The caller becomes a registered player
		let players_len: u32 = Players::<T>::iter().collect::<Vec<_>>().len().try_into().unwrap();
		assert_eq!(players_len, 1);

		let account_or_person: AccountOrPerson<T::AccountId> = AccountOrPerson::Person(person);
		let player = <Players<T>>::get(account_or_person);
		assert!(player.is_some());
		assert!(player.unwrap().is_registered());

		// Post-assertions confirm the replacement landed.
		assert!(!StmtAccountToAlias::<T>::contains_key(&prev_stmt_account));
		// With statement account mapping created
		assert_eq!(StmtAccountToAlias::<T>::get(&statement_account), Some(person));

		Ok(())
	}

	// `n` is the number of scheduled airdrop events the sign-up registers into
	#[benchmark]
	fn sign_up_with_account_lite_invite(
		n: Linear<0, { MAX_GAME_AIRDROPS as u32 }>,
	) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// A game exists and it's in registration state
		let schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(n),
			tenure_claim_window: 0,
		};
		Pallet::<T>::new_game(&schedule)?;
		let game_index = Game::<T>::get().expect("game exists").index;

		let score_context = indiv_pallet_score::Pallet::<T>::score_context();
		let origin = T::EnsureLiteAlias::try_successful_origin(&score_context)
			.map_err(|_| BenchmarkError::Weightless)?;
		let alias = T::EnsureLiteAlias::try_origin(origin.clone(), &score_context)
			.map_err(|_| BenchmarkError::Weightless)?;

		let (account, vrfs) = bench_account_vrfs::<T>(game_index, n);
		LiteInvites::<T>::insert(alias, &account);

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, account.clone(), DEFAULT_IDENTIFIER_KEY, Some(vrfs));

		let who = AccountOrPerson::Account(account.clone());
		let player = Players::<T>::get(&who).expect("the invited account is a player");
		assert!(player.is_registered());
		assert!(matches!(player.credibility, PlayerCredibility::Invited));
		assert_eq!(LiteInvites::<T>::get(alias), Some(account));
		assert!(indiv_pallet_score::Participants::<T>::contains_key(&who));

		Ok(())
	}

	/// `report` has two independent cost drivers, swept as separate `Linear` components:
	///
	/// - `e`: the co-player entries the reporter submits across all rounds. Each drives one pass of
	///   the per-entry loop (one `IndexToPlayer` read, one `Players` tally mutation, one
	///   `AwardedNftClaimCredits` write). Bounded by `MaxRounds * (MaxGroupSize - 1)`.
	/// - `n`: the early-attendance enactments the call triggers. The enactment loop fires
	///   `try_early_attendance_enactment` per reported player plus the reporter, but only when a
	///   player crosses the attendance threshold, which depends on chain state, not on `e`. A fixed
	///   `e` can enact anywhere from 0 to `e + 1` players, so this work needs its own component
	///   rather than folding into the `e` slope.
	#[benchmark]
	pub fn report(
		e: Linear<
			{ T::MaxGroupSize::get() - 1 },
			{ T::MaxRounds::get() * (T::MaxGroupSize::get() - 1) },
		>,
		n: Linear<0, { T::MaxGroupSize::get() - 1 }>,
	) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// --- Scenario derived from the swept components (e, n) -------------------
		// `e`'s per-entry cost is constant, so its slope over `[max_group_size - 1,
		// MaxRounds * (max_group_size - 1)]` extrapolates exactly to production. We realise
		// `e` with full groups (`rounds = e / (max_group_size - 1)`); `div_ceil` keeps the
		// entry count `>= e` (conservative) on non-multiples.
		//
		// The weight has no rounds component. Full-group packing uses the fewest rounds for
		// a given `e`; production may use more (up to `MaxRounds`) as eliminations shrink
		// late groups. Safe, because the only round-dependent work is the outer loop
		// (`full_report`/`reporter_indices` indexing, `group_members` arithmetic, the
		// empty-report check): it reads no storage per round (`PlayerToIndex` is hoisted
		// before the loop) so adds nothing to the PoV, and its ref_time is `MaxRounds`
		// iterations of cheap arithmetic, negligible against the per-entry slope.
		//
		// `n` is swept up to `MaxGroupSize - 1` (the most feasible at the low end of `e`, a
		// single full round). Its per-enactment cost is constant (proof size exactly linear
		// in `n`), so the slope extrapolates to the production bound `e + 1`. The cap
		// keeps `n` orthogonal to `e` and every sample on the co-players-only path, so
		// frame-omni-bencher's rectangular sweep needs no custom `--low`/`--high` values.
		let max_group_size = T::MaxGroupSize::get();
		let rounds = e.div_ceil(max_group_size.saturating_sub(1)).clamp(1, T::MaxRounds::get());
		let coplayers_enacted = n;

		// A game exists
		let game_schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: rounds as u8,
			max_group_size,
			airdrops: bench_airdrops::<T>(1),
			tenure_claim_window: 0,
		};
		assert_ok!(Pallet::<T>::new_game(&game_schedule));

		// The origin is a game participant that did not send a report yet
		let caller: T::AccountId = whitelisted_caller();

		// Two other players participate in the game
		let mut players = (0..T::MaxGroupSize::get().pow(2))
			.map(|i| account::<T::AccountId>("player", i, i))
			.collect::<Vec<_>>();
		players[0] = caller.clone();

		for player in &players {
			assert_ok!(bench_sign_up_new_account::<T>(player.clone()));
		}

		let shuffle_time = GameTimes::<T>::registration_end(&game_schedule);
		<T as Config>::BenchmarkHelper::set_time(Duration::from_secs(shuffle_time.into()));
		let game = Game::<T>::get().expect("Game should exist");
		Pallet::<T>::end_registration_inner(game);
		let game = Game::<T>::get().expect("Game should exist");
		Pallet::<T>::shuffles(&mut WeightMeter::new(), game);

		let game_time = GameTimes::<T>::game_play_time(&game_schedule);
		<T as Config>::BenchmarkHelper::set_time(Duration::from_secs(game_time.into()));

		// The actual shuffle gives pseudo-random groupings; the caller's co-player
		// count across rounds isn't guaranteed to reach the worst-case bound of
		// `rounds * (MaxGroupSize - 1)` unique players. Rewrite the caller's indices
		// and the other slots of the caller's group so each round exposes a disjoint
		// set of co-players, pushing `reported_players.len()` to the max.
		let num_groups = max_group_size; // player_count / full_group_size == MaxGroupSize

		let caller_aop = AccountOrPerson::Account(caller.clone());
		let caller_indices: BoundedVec<PlayerIndex, T::MaxRounds> =
			vec![0u32; rounds as usize].try_into().expect("fits MaxRounds");
		PlayerToIndex::<T>::insert(&caller_aop, caller_indices);

		// Group 0 slots other than the caller's slot 0.
		let group0_other_slots: Vec<u32> = (1..max_group_size).map(|k| k * num_groups).collect();
		for round in 0..rounds as u8 {
			for (k, &slot) in group0_other_slots.iter().enumerate() {
				let player_idx = 1 + (round as usize) * (max_group_size as usize - 1) + k;
				let coplayer = AccountOrPerson::Account(players[player_idx].clone());
				IndexToPlayer::<T>::insert((round, slot), &coplayer);
			}
		}

		// Realise the scenario: saturating `yes_person` blocks `NotAttended`;
		// `sent_report = true` flips the chosen co-players to the Attended (full)
		// path, the others bail cheaply as Pending.
		for round in 0..rounds as u8 {
			for (k, _) in group0_other_slots.iter().enumerate() {
				let player_idx = 1 + (round as usize) * (max_group_size as usize - 1) + k;
				let account_or_person = AccountOrPerson::Account(players[player_idx].clone());
				let goes_full = (player_idx as u32) <= coplayers_enacted;
				Players::<T>::mutate(&account_or_person, |player_info| {
					if let Some(player_info) = player_info {
						player_info.yes_person = u8::MAX;
						if goes_full {
							player_info.sent_report = true;
						}
					}
				});
			}
		}

		// `Person` awards one credit per attestee on the spot, marking its slot;
		// `NotPerson` awards nothing in `report` (it is backfilled later only if the
		// attestee attends), so an all-`Person` report is the heavier path to benchmark.
		let round_report: BoundedVec<Report, T::MaxGroupSize> = (0..(T::MaxGroupSize::get() - 1))
			.map(|_| Report::Person)
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();

		let mut full_report: FullReport<T> = BoundedVec::new();
		for _ in 0..rounds {
			assert!(full_report.try_push(round_report.clone()).is_ok());
		}

		// The block's credit buffer is one award short of full, so the first award fills it and
		// the next spills into the next block's buffer. That reads the most keys the awards can.
		// Not the genesis block, whose buffer would count as built already.
		frame_system::Pallet::<T>::set_block_number(10u32.into());
		let game_index = Game::<T>::get().expect("Game should exist").index;
		T::NftClaimCredits::benchmark_fill_buffer_but_one(game_index);

		#[extrinsic_call]
		_(RawOrigin::Signed(caller.clone()), full_report);

		let actual_enacted = Players::<T>::iter()
			.filter(|(_, p)| p.early_attendance_enactment.is_some())
			.count() as u32;
		assert_eq!(
			actual_enacted, n,
			"benchmark must produce exactly `n` full early-attendance enactments",
		);

		Ok(())
	}

	#[benchmark]
	fn offboard_account() -> Result<(), BenchmarkError> {
		// A game does not exist
		assert!(Game::<T>::get().is_none());

		// The caller is stored as a player
		let caller: T::AccountId = whitelisted_caller();
		let caller_aop = AccountOrPerson::Account(caller.clone());

		// Mirror what a lite invite produces, otherwise the sufficients of frame_system
		// underflow.
		indiv_pallet_score::Pallet::<T>::onboard_for_recognition(&caller)?;
		sp_statement_store::increase_allowance_by(
			caller.clone().into(),
			T::PlayerStatementLimit::get(),
		);

		// Worst case: the caller is a recognized participant, so the offboard also suspends
		// their personhood.
		let id = make_recognized_participant::<T>(&caller_aop)?;

		let player = Player {
			first_game: 0,
			registration: PlayerRegistration::NotRegistered,
			sent_report: false,
			early_attendance_enactment: None,
			yes_person: 0,
			no_not_person: 0,
			expected_max_vote_weight: 0,
			vote_weight: 0,
			credibility: PlayerCredibility::Recognized,
		};

		Players::<T>::insert(&caller_aop, player);

		let mut attendance = PlayerAttendanceHistory::<T>::get(&caller_aop);
		for i in 0..T::MaxAttendanceHistoryDepth::get() {
			let _ = attendance.try_push(i);
		}
		PlayerAttendanceHistory::<T>::insert(&caller_aop, attendance);

		#[extrinsic_call]
		offboard(RawOrigin::Signed(caller.clone()));

		// The caller is removed from the list of players
		assert!(!Players::<T>::contains_key(&caller_aop), "Player should be removed");

		// And the caller is not stored in the list of archived players
		assert!(!ArchivedPlayers::<T>::contains_key(&caller_aop), "Player should not be archived");

		// Resuming succeeds only for a suspended person, which proves the offboard suspended
		// them.
		assert_ok!(PeopleOf::<T>::recognize_personhood(id, None));

		Ok(())
	}

	#[benchmark]
	fn offboard_person() -> Result<(), BenchmarkError> {
		// A game does not exist.
		assert!(Game::<T>::get().is_none());

		let seed = 1u64; // to match the alias in try_successful_origin
		let person: Alias = [seed as u8; 32];
		let person_aop = AccountOrPerson::Person(person);
		let stmt_account = <T as Config>::BenchmarkHelper::create_account(seed);

		// Mirror the state that sign_up_with_alias would have produced,
		// otherwise sufficients underflows.
		indiv_pallet_score::Pallet::<T>::onboard_externally_recognized(&person)?;
		AliasToStmtAccount::<T>::insert(person, &stmt_account);
		StmtAccountToAlias::<T>::insert(&stmt_account, person);
		sp_statement_store::increase_allowance_by(
			stmt_account.clone().into(),
			T::PlayerStatementLimit::get(),
		);

		let player = Player {
			first_game: 0,
			registration: PlayerRegistration::NotRegistered,
			sent_report: false,
			early_attendance_enactment: Some(EarlyAttendanceEnactment {
				attendance: true,
				disposition: PlayerDisposition::ArchiveUnkickable,
			}),
			expected_max_vote_weight: 2u16,
			vote_weight: 5u8,
			yes_person: 0,
			no_not_person: 0,
			credibility: PlayerCredibility::Recognized,
		};
		Players::<T>::insert(&person_aop, player);

		ArchivedPlayers::<T>::insert(
			&person_aop,
			ArchivedPlayer::Kickable { first_game: 0, archived_since: 0u32.into() },
		);

		Game::<T>::put(GameInfo {
			index: 0,
			registration_ends: 0,
			shuffle_deadline: 1,
			game_date: 0,
			report_ends: 0,
			state: GameState::Registration { next_player_index: 0 },
			max_group_size: T::MaxGroupSize::get(),
			rounds: T::MaxRounds::get() as u8,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		});

		// Seed attendance history at max depth so the removal proof is worst case.
		let mut attendance = PlayerAttendanceHistory::<T>::get(&person_aop);
		for i in 0..T::MaxAttendanceHistoryDepth::get() {
			let _ = attendance.try_push(i);
		}
		PlayerAttendanceHistory::<T>::insert(&person_aop, attendance);

		let score_context = indiv_pallet_score::Pallet::<T>::score_context();
		let origin = T::EnsurePerson::try_successful_origin(&score_context)
			.map_err(|_| BenchmarkError::Weightless)?;

		#[extrinsic_call]
		offboard(origin as T::RuntimeOrigin);

		assert!(!Players::<T>::contains_key(&person_aop), "Person should be removed");
		assert!(
			!AliasToStmtAccount::<T>::contains_key(person),
			"AliasToStmtAccount should be removed"
		);
		assert!(
			!StmtAccountToAlias::<T>::contains_key(&stmt_account),
			"StmtAccountToAlias should be removed"
		);

		Ok(())
	}

	#[benchmark]
	fn kickout() -> Result<(), BenchmarkError> {
		// The caller is simply a signed origin
		let caller: T::AccountId = whitelisted_caller();

		// The player to kickout is an existing, archived, kickable player
		let player_to_kickout: T::AccountId = account("kickout", 0, 0);
		let player_aop = AccountOrPerson::Account(player_to_kickout.clone());

		indiv_pallet_score::Pallet::<T>::onboard_for_recognition(&player_to_kickout)?;

		// Worst case: the player is a recognized participant, so the kickout also suspends
		// their personhood.
		let id = make_recognized_participant::<T>(&player_aop)?;

		ArchivedPlayers::<T>::insert(
			&player_aop,
			ArchivedPlayer::Kickable { archived_since: 0u32.into(), first_game: 0 },
		);

		let mut attendance = PlayerAttendanceHistory::<T>::get(&player_aop);
		for i in 0..T::MaxAttendanceHistoryDepth::get() {
			let _ = attendance.try_push(i);
		}
		PlayerAttendanceHistory::<T>::insert(&player_aop, attendance);

		// The time to kickout a player is respected
		frame_system::Pallet::<T>::set_block_number(
			frame_system::Pallet::<T>::block_number() +
				T::NonPlayingKickoutTime::get() +
				One::one(),
		);

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), player_to_kickout.clone());

		// The player is offboarded in pallet score
		assert!(
			!indiv_pallet_score::Participants::<T>::contains_key(&player_aop),
			"Player should be offboarded from indiv_pallet_score"
		);

		// Resuming succeeds only for a suspended person, which proves the kickout suspended
		// them.
		assert_ok!(PeopleOf::<T>::recognize_personhood(id, None));

		Ok(())
	}

	#[benchmark]
	fn schedule_games(n: Linear<1, { T::MaxGameSchedules::get() }>) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// No scheduled games
		assert_eq!(GameSchedules::<T>::get().len(), 0);

		// One ongoing game
		let game_schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(1),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&game_schedule));

		// n games to schedule
		let games_schedules = bench_schedules::<T>(n);

		#[extrinsic_call]
		_(RawOrigin::Root, games_schedules);

		// All the n games were successfully scheduled
		assert_eq!(GameSchedules::<T>::get().len(), n as usize);

		Ok(())
	}

	#[benchmark]
	fn remove_scheduled_game() -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// The maximum number of games is scheduled
		let max_schedules = T::MaxGameSchedules::get();
		let games_schedules = bench_schedules::<T>(max_schedules);

		let first_game_time = games_schedules[0].game_play_time;
		GameSchedules::<T>::put(BoundedVec::try_from(games_schedules).unwrap());

		#[extrinsic_call]
		_(RawOrigin::Root, first_game_time);

		// The first schedule is gone.
		let remaining = GameSchedules::<T>::get();
		assert_eq!(remaining.len(), (max_schedules - 1) as usize);
		assert!(
			remaining.iter().all(|s| s.game_play_time != first_game_time),
			"the first schedule should have been removed"
		);

		Ok(())
	}

	#[benchmark]
	fn end_reporting() -> Result<(), BenchmarkError> {
		// Ensure we have a valid (non-genesis) time API and move time past report_ends.
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();
		<T as Config>::BenchmarkHelper::set_time(core::time::Duration::from_secs(1));

		// Put a game in the Reporting phase whose reporting window has already ended.
		// `end_reporting` then transitions the state to `PlayerProcess`.
		Game::<T>::put(GameInfo {
			index: 0,
			registration_ends: 0,
			shuffle_deadline: 0,
			game_date: 0,
			report_ends: 0, // now (1s) >= report_ends (0s) so reporting can close
			state: GameState::Reporting { player_count: 0 },
			max_group_size: T::MaxGroupSize::get(),
			rounds: T::MaxRounds::get() as u8,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		});

		#[extrinsic_call]
		_(RawOrigin::Authorized, 0, 0u32.into());

		// The game should have transitioned to PlayerProcess.
		let game = Game::<T>::get().expect("game should exist after end_reporting");
		assert!(matches!(game.state, GameState::PlayerProcess { .. }));

		Ok(())
	}

	#[benchmark]
	fn insert_attendance_history() -> Result<(), BenchmarkError> {
		let game_index = 99;
		let account: T::AccountId = account("player", 0, 0);
		let player = AccountOrPerson::Account(account);

		// Pre-fill the history to MaxAttendanceHistoryDepth so `try_push`
		// inside `fn note_attendance` fails
		let mut attendance = PlayerAttendanceHistory::<T>::get(&player);
		for i in 0..T::MaxAttendanceHistoryDepth::get() {
			let _ = attendance.try_push(i);
		}
		PlayerAttendanceHistory::<T>::insert(&player, attendance);
		assert_eq!(
			PlayerAttendanceHistory::<T>::get(&player).len() as u32,
			T::MaxAttendanceHistoryDepth::get()
		);

		#[block]
		{
			pallet::Pallet::<T>::note_attendance(game_index, &player);
		}

		// History stays at max depth; oldest entry rotated out, new one appended.
		let history = PlayerAttendanceHistory::<T>::get(&player);
		assert_eq!(history.len() as u32, T::MaxAttendanceHistoryDepth::get());
		assert_eq!(history.last(), Some(&game_index));

		Ok(())
	}

	#[benchmark]
	fn cancel_game() -> Result<(), BenchmarkError> {
		// A game exists in Registration phase — the only state this call accepts.
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();
		let schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(MAX_GAME_AIRDROPS.into()),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));
		assert!(matches!(
			Game::<T>::get().expect("game exists").state,
			GameState::Registration { .. }
		));
		assert_eq!(Game::<T>::get().expect("game exists").airdrops_scheduled, MAX_GAME_AIRDROPS);

		// Worst case: the airdrop events have already opened for registration
		let game_index = Game::<T>::get().expect("game exists").index;
		bench_open_airdrop_registration::<T>(game_index, MAX_GAME_AIRDROPS.into());

		// The caller is of ManagerOrigin, so Root should work in all cases.
		#[extrinsic_call]
		_(RawOrigin::Root);

		// The game has been transitioned to `Cancelling`; the per-player
		// cleanup is driven by `process_cancelling` on later blocks and is
		// not part of this bench.
		assert!(matches!(
			Game::<T>::get().expect("game still in storage").state,
			GameState::Cancelling { step: CancellingStep::Step1DrainShuffle }
		));

		Ok(())
	}

	#[benchmark]
	fn set_game_phases() -> Result<(), BenchmarkError> {
		// Worst case: a game exists and the extrinsic must read it to verify it is
		// still in its Registration phase. `new_game` leaves the game in
		// `GameState::Registration` by construction, which is the allowed branch.
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();
		let schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(1),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));
		assert!(matches!(
			Game::<T>::get().expect("game exists").state,
			GameState::Registration { .. },
		));

		let minimum = T::MinStepPhaseDuration::get().max(1);
		let phases = PhaseDurationValues {
			registration: 1,
			shuffle: minimum,
			post_shuffle_margin: 1,
			reporting: 1,
			player_process: minimum,
		};

		#[extrinsic_call]
		_(RawOrigin::Root, phases.clone());

		assert_eq!(StoredPhaseDurations::<T>::get(), Some(phases));
		Ok(())
	}

	// `n` is the number of scheduled airdrop events to cancel.
	#[benchmark]
	fn on_game_cancelled(n: Linear<0, { MAX_GAME_AIRDROPS as u32 }>) -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		let schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(n),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));
		let game = Game::<T>::get().expect("game exists after new_game");

		#[block]
		{
			pallet::Pallet::<T>::on_game_cancelled(&game, CancelReason::Manager);
		}

		// Cancellation routes each airdrop into the airdrop pallet's clean-up pipeline (or drops
		// it outright if still `Scheduled`); the game pallet no longer keeps its own record.
		use indiv_pallet_airdrop::types::Status;
		for airdrop_index in 0..n {
			let event_id = pallet::Pallet::<T>::airdrop_event_id(game.index, airdrop_index as u8);
			let still_present = indiv_pallet_airdrop::Events::<T>::get(event_id);
			assert!(
				still_present.is_none() ||
					matches!(
						still_present.expect("checked").status,
						Status::ClearingRegistrations { .. } |
							Status::ClearingWinners { .. } |
							Status::Finalizing { .. },
					),
			);
		}

		Ok(())
	}

	#[benchmark]
	fn claim_airdrop() -> Result<(), BenchmarkError> {
		<T as Config>::BenchmarkHelper::set_valid_time();
		bench_setup_airdrop_funds::<T>();

		// Stand up a game so the airdrop event for `game.index` is scheduled in airdrop.
		let schedule = GameScheduleOf::<T> {
			game_play_time: bench_next_play_time::<T>(),
			rounds: T::MaxRounds::get() as u8,
			max_group_size: T::MaxGroupSize::get(),
			airdrops: bench_airdrops::<T>(1),
			tenure_claim_window: 0,
		};
		assert_ok!(pallet::Pallet::<T>::new_game(&schedule));
		let game = Game::<T>::get().expect("game exists after new_game");

		// Transition the airdrop event to `Claiming` so `do_claim` accepts the call, and
		// place time inside the claim window.
		let event_id = pallet::Pallet::<T>::airdrop_event_id(game.index, 0);
		let mut event = indiv_pallet_airdrop::Events::<T>::get(event_id)
			.expect("airdrop event scheduled by new_game");
		event.status = indiv_pallet_airdrop::types::Status::Claiming {
			total_participants: 1,
			effective_winners: 1,
			claimed: 0,
		};
		let end_time = event.info.end_time;
		indiv_pallet_airdrop::Events::<T>::insert(event_id, event);
		<T as Config>::BenchmarkHelper::set_time(core::time::Duration::from_secs(
			end_time.saturating_sub(1),
		));

		// Claimant: a signed account, made recognized in pallet-score so the eligibility
		// check in `claim_airdrop` passes.
		let claimant: T::AccountId = whitelisted_caller();
		let key = AccountOrPerson::Account(claimant.clone());
		indiv_pallet_score::Participants::<T>::insert(
			&key,
			indiv_pallet_score::Participant {
				score: 0,
				streak: Default::default(),
				attendance_history: Default::default(),
				credit: 0u32.into(),
				cashed_out: false,
				reached_personhood: true,
				has_ever_reached_personhood: true,
				recognition: indiv_pallet_score::Recognition::ExternallyRecognized,
				last_attended_game: Some(game.index),
				attended_games_while_recognized: 0,
			},
		);

		// Register the claimant as the sole winner.
		indiv_pallet_airdrop::Winners::<T>::insert(
			event_id,
			indiv_pallet_airdrop::types::RegistrationEntry::Account {
				account_id: claimant.clone(),
			},
			indiv_pallet_airdrop::BigEndianU256::from([0u8; 32]),
		);

		let beneficiary: T::AccountId = account("beneficiary", 0, 0);

		#[extrinsic_call]
		_(RawOrigin::Signed(claimant.clone()), game.index, 0, beneficiary);

		assert!(!indiv_pallet_airdrop::Winners::<T>::contains_key(
			event_id,
			indiv_pallet_airdrop::types::RegistrationEntry::Account { account_id: claimant },
		));

		Ok(())
	}

	// Setting a full list of thresholds, which is the largest value the call writes.
	#[benchmark]
	fn set_tenure_thresholds() -> Result<(), BenchmarkError> {
		let origin = <T as Config>::ManagerOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let thresholds = full_tenure_thresholds::<T>();

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, thresholds.clone());

		assert_eq!(TenureThresholds::<T>::get(), thresholds);

		Ok(())
	}

	// A tenure claim that awards `n` credits at once. The thresholds are a full list, so the read
	// of `TenureThresholds` is the largest it can be, and the caller is a person whose tenure
	// reaches the first `n`.
	//
	// The block's credit buffer is one award short of full, so the tenure claim fills it and spills
	// into the next block's buffer. That reads the most keys a tenure claim can.
	//
	// `n` starts at 2. A single award does not spill, so it touches fewer keys, and a linear fit
	// across that step undercharges the reads and writes of every larger `n`. A tenure claim of one
	// credit can spill too, when the buffer is full already, so `claim_tenure_credits(1)` keeps the
	// spill.
	#[benchmark]
	pub fn claim_tenure_credits(
		n: Linear<2, { T::MaxTenureThresholds::get() }>,
	) -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		let player = AccountOrPerson::Account(caller.clone());
		let game_index = set_up_tenure_claim::<T>(&caller, n)?;
		// Not the genesis block, whose buffer would count as built already.
		frame_system::Pallet::<T>::set_block_number(10u32.into());
		T::NftClaimCredits::benchmark_fill_buffer_but_one(game_index);

		#[extrinsic_call]
		_(RawOrigin::Signed(caller));

		assert_eq!(TenureClaims::<T>::get(&player), Some(n));

		Ok(())
	}

	#[benchmark]
	fn unregister() -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		let player = AccountOrPerson::Account(caller.clone());
		// The caller is signed up for a game in registration.
		set_up_tenure_claim::<T>(&caller, 1)?;

		#[extrinsic_call]
		_(RawOrigin::Signed(caller));

		assert_eq!(
			Players::<T>::get(&player).expect("the caller stays a player").registration,
			PlayerRegistration::Unregistered
		);
		assert!(matches!(
			Game::<T>::get().expect("the game exists").state,
			GameState::Registration { next_player_index: 0 }
		));

		Ok(())
	}

	/// Makes `caller` a person that attended `n` games while recognised, signed up for a game and
	/// inside its tenure claim window, with a full list of thresholds that their tenure reaches the
	/// first `n` of.
	///
	/// Returns the game's index.
	fn set_up_tenure_claim<T: Config>(
		caller: &T::AccountId,
		n: u32,
	) -> Result<GameIdx, BenchmarkError> {
		TenureThresholds::<T>::put(full_tenure_thresholds::<T>());

		let player = AccountOrPerson::Account(caller.clone());
		indiv_pallet_score::Pallet::<T>::onboard_for_recognition(caller)?;
		indiv_pallet_score::Participants::<T>::mutate(&player, |participant| {
			let participant = participant.as_mut().expect("the caller is onboarded");
			participant.recognition = indiv_pallet_score::Recognition::ExternallyRecognized;
			participant.attended_games_while_recognized = n;
		});
		Players::<T>::insert(
			&player,
			Player {
				first_game: 1,
				registration: PlayerRegistration::Registered,
				sent_report: false,
				early_attendance_enactment: None,
				yes_person: 0,
				no_not_person: 0,
				expected_max_vote_weight: 0,
				vote_weight: 0,
				credibility: PlayerCredibility::Recognized,
			},
		);

		let now = 1_000_000u32;
		let game_index = 1;
		Game::<T>::put(GameInfo {
			index: game_index,
			registration_ends: now + 900,
			shuffle_deadline: now + 990,
			game_date: now + 1_000,
			report_ends: now + 2_000,
			state: GameState::Registration { next_player_index: 1 },
			max_group_size: T::MaxGroupSize::get(),
			rounds: 1,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: now,
		});
		<T as Config>::BenchmarkHelper::set_time(core::time::Duration::from_secs(now.into()));

		Ok(game_index)
	}

	/// [`Config::MaxTenureThresholds`] thresholds one game apart, starting at one game.
	fn full_tenure_thresholds<T: Config>() -> TenureThresholdsOf<T> {
		BoundedVec::truncate_from((1..=T::MaxTenureThresholds::get()).collect::<Vec<_>>())
	}

	// The worst case of a player step: the player has a play deposit, which the step releases.
	// The account is not whitelisted, so the benchmark counts the access to its balance.
	#[benchmark]
	fn migrate_v3_player_step() -> Result<(), BenchmarkError> {
		let account: T::AccountId = account("player", 0, 0);
		let who = AccountOrPerson::Account(account.clone());
		let footprint = V2PlayDepositFootprintOf::<T>::from(1_000_000);
		V2PlayDepositOf::<T>::ensure_successful(&account, 1_000_000.into());
		let deposit = V2PlayDepositOf::<T>::new(&account, footprint)?;
		v2::Players::<T, V2PlayDepositOf<T>>::insert(
			&who,
			v2::Player {
				first_game: 0,
				registration: PlayerRegistration::NotRegistered,
				sent_report: false,
				early_attendance_enactment: None,
				yes_person: 0,
				no_not_person: 0,
				expected_max_vote_weight: 0,
				vote_weight: 0,
				credibility: v2::PlayerCredibility::Deposit(deposit),
			},
		);
		StorageVersion::new(2).put::<Pallet<T>>();
		let mut meter =
			WeightMeter::with_limit(<T as Config>::WeightInfo::migrate_v3_player_step());
		let cursor;

		#[block]
		{
			cursor = MigrateV2ToV3Of::<T>::step(None, &mut meter).unwrap();
		}

		assert_eq!(cursor, Some(Cursor::Players(Some(who.clone()))));
		let player = Players::<T>::get(&who).expect("the player decodes");
		assert!(matches!(player.credibility, PlayerCredibility::Invited));
		Ok(())
	}

	// The worst case of an invite step: the step removes a pending invite, which has the longest
	// key.
	#[benchmark]
	fn migrate_v3_invite_step() {
		let key = [&v2::storage_prefix_of::<T>(v2::PENDING_INVITES)[..], &[1u8; 96][..]].concat();
		unhashed::put(&key, &());
		StorageVersion::new(2).put::<Pallet<T>>();
		let mut meter =
			WeightMeter::with_limit(<T as Config>::WeightInfo::migrate_v3_invite_step());
		let cursor;

		#[block]
		{
			cursor = MigrateV2ToV3Of::<T>::step(Some(Cursor::PendingInvites), &mut meter).unwrap();
		}

		assert_eq!(cursor, Some(Cursor::PendingInvites));
		assert!(!unhashed::exists(&key));
	}

	// Implements a test for each benchmark. Execute with:
	// `cargo test -p indiv-pallet-game --features runtime-benchmarks`.
	impl_benchmark_test_suite!(Pallet, crate::mock::new_test_ext(), crate::mock::Test);
}
