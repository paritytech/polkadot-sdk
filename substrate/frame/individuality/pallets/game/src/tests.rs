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

use crate::{
	migration::MigrateV1ToV2,
	mock::{Game, *},
	*,
};
use codec::Encode;
use frame_support::{
	assert_noop, assert_ok,
	dispatch::Pays,
	parameter_types,
	traits::{Get, GetStorageVersion, Hooks, OffchainWorker, OnRuntimeUpgrade, StorageVersion},
	weights::Weight,
	BoundedVec,
};
use indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER;
use indiv_support::traits::{
	AddOnlyPeopleTrait, AppendOnlyMembers, RingExponent, RingMode, RingPosition,
};
use sp_core::{crypto::VrfSecret, ed25519, sr25519, Pair};
use sp_runtime::{transaction_validity::InvalidTransaction, AccountId32};
use sp_statement_store::{get_allowance, increase_allowance_by, Statement, StatementAllowance};
use std::{slice, time::Duration};
use verifiable::{mock::Mock, GenerateVerifiable};

const ALICE: AccountId32 = AccountId32::new(*b"10______________________________");
const BOB: AccountId32 = AccountId32::new(*b"20______________________________");
const CHARLIE: AccountId32 = AccountId32::new(*b"30______________________________");
const DAVE: AccountId32 = AccountId32::new(*b"40______________________________");
const EVE: AccountId32 = AccountId32::new(*b"50______________________________");

/// The earliest `game_play_time` `schedule_games` accepts for the game following `previous`.
fn minimal_next_game_play_time(previous: &GameSchedule<u32, u128>) -> u32 {
	let durations = <Test as Config>::DefaultPhaseDurations::get();
	GameTimes::<Test>::player_process_end(previous) +
		durations.registration +
		durations.shuffle +
		durations.post_shuffle_margin
}

// Test one game with votes, groups and reports including
// - a player that doesn't send a report
// - a player that is not a person
#[test]
fn basic_game() {
	new_test_ext().execute_with(|| {
		let players = [
			AccountOrPerson::Account(ALICE),
			AccountOrPerson::Account(BOB),
			AccountOrPerson::Account(CHARLIE),
			AccountOrPerson::Account(DAVE),
			AccountOrPerson::Account(EVE),
		];

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 2,
			max_group_size: 3,
			..Default::default()
		};

		run_game_scenario(schedule, &players, |player| {
			let number_of_group: u32 = 2;
			let full_group_size: u32 = 3;
			let rounds: usize = 2;

			let mut full_report = Vec::new();
			for round in 0..rounds {
				let player_shuffled_position = PlayerToIndex::<Test>::get(player).unwrap()[round];
				let player_group_index = player_shuffled_position % number_of_group;
				let other_players = (0..full_group_size)
					.map(|x| player_group_index + x * number_of_group)
					.filter(|&x| x < players.len() as u32)
					.filter(|&x| x != player_shuffled_position);

				let partial_report = other_players
					.map(|x| {
						if x == PlayerToIndex::<Test>::get(AccountOrPerson::Account(BOB)).unwrap()
							[round]
						{
							Report::NotPerson
						} else {
							Report::Person
						}
					})
					.collect::<Vec<_>>();
				full_report.push(partial_report.try_into().unwrap());
			}

			// Charlie doesn't send a report
			if player.account().unwrap() == &CHARLIE {
				None
			} else {
				Some(full_report.try_into().unwrap())
			}
		});

		// Game history was recorded for the first game (index starts at 1).
		assert_eq!(GameHistory::<Test>::get(1), Some(10));

		// Bob is not a person
		let score =
			indiv_pallet_score::Participants::<Test>::get(AccountOrPerson::Account(BOB)).unwrap();
		assert_eq!(score.score, 0);
		assert_eq!(score.streak.absence(), 1);

		// Charlie didn't send a report
		let score =
			indiv_pallet_score::Participants::<Test>::get(AccountOrPerson::Account(CHARLIE))
				.unwrap();
		assert_eq!(score.score, 0);
		assert_eq!(score.streak.absence(), 1);

		// Attendance history: BOB and CHARLIE did not attend -> empty history.
		assert!(PlayerAttendanceHistory::<Test>::get(AccountOrPerson::Account(BOB)).is_empty());
		assert!(PlayerAttendanceHistory::<Test>::get(AccountOrPerson::Account(CHARLIE)).is_empty());

		// What Alice's attendance earns her in NFT claim credits is asserted in
		// `indiv-pallet-nft-credits`, which owns them.
	});
}

#[test]
fn game_with_zero_player() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 2,
			max_group_size: 3,
			..Default::default()
		};
		run_game_scenario(schedule, &[], |_| unreachable!());
		assert!(crate::Game::<Test>::get().is_none());
	});
}

#[test]
fn starting_game_after_registration_starts() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		let registration_start = GameTimes::<Test>::registration_start(&schedule);
		MOCK_UNIX_TIME
			.with(|v| *v.borrow_mut() = Duration::from_secs(registration_start as u64 + 1));

		// fails - can't start a game after registration has started
		assert_noop!(Game::new_game(&schedule), Error::<Test>::OutdatedGameSetup);
	});
}

// Multi-game integration test: runs game1 through all phases with hooks, then simulates
// a delay causing time to pass game2's registration_start. Starting game2 should fail.
#[test]
fn outdated_game_schedule_multi_game() {
	new_test_ext().execute_with(|| {
		let players = [AccountOrPerson::Account(ALICE), AccountOrPerson::Account(BOB)];

		// 1. Two games are scheduled with minimum valid spacing (no overlap at scheduling time).
		let game_1 = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		let game_2 = GameSchedule::<u32, u128> {
			game_play_time: minimal_next_game_play_time(&game_1),
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		assert_ok!(Game::schedule_games(
			RuntimeOrigin::root(),
			vec![game_1.clone(), game_2.clone()]
		));
		assert_eq!(GameSchedules::<Test>::get().len(), 2);

		// Start the first game.
		advance_process();
		assert!(crate::Game::<Test>::get().is_some());
		assert_eq!(GameSchedules::<Test>::get().len(), 1);

		// 2. The first game runs through all phases with hooks.
		let game_1_registration_ends = GameTimes::<Test>::registration_end(&game_1);
		let game_1_game_play_time = GameTimes::<Test>::game_play_time(&game_1);
		let game_1_report_ends = GameTimes::<Test>::reporting_end(&game_1);

		// Sign up players.
		for p in &players {
			match p {
				AccountOrPerson::Account(acc) => {
					assert_ok!(sign_up_with_lite_invite(acc.clone()));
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

		// End registration, shuffle.
		MOCK_UNIX_TIME
			.with(|v| *v.borrow_mut() = Duration::from_secs(game_1_registration_ends as u64 + 1));
		advance_process(); // registration -> shuffle
		advance_process(); // shuffle -> report

		// Report phase: each player submits a report using the hook pattern.
		MOCK_UNIX_TIME
			.with(|v| *v.borrow_mut() = Duration::from_secs(game_1_game_play_time as u64));

		let report_generator =
			|_player: &AccountOrPerson<AccountId32>| -> Option<FullReport<Test>> {
				Some(vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap())
			};

		for p in &players {
			if let AccountOrPerson::Account(acc) = p {
				if let Some(full_report) = report_generator(p) {
					assert_ok!(Game::report(RuntimeOrigin::signed(acc.clone()), full_report));
				}
			}
		}

		// Player process phase.
		MOCK_UNIX_TIME
			.with(|v| *v.borrow_mut() = Duration::from_secs(game_1_report_ends as u64 + 1));
		advance_process(); // report -> player_process
		advance_process(); // step1 -> step2
		advance_process(); // step2 -> done

		// First game is done, second game still in schedule.
		assert!(crate::Game::<Test>::get().is_none());
		assert_eq!(GameSchedules::<Test>::get().len(), 1);

		// 3. Time is advanced past the second game's registration_start (simulating delay).
		let game_2_registration_start = GameTimes::<Test>::registration_start(&game_2);
		MOCK_UNIX_TIME
			.with(|v| *v.borrow_mut() = Duration::from_secs(game_2_registration_start as u64 + 1));

		// 4. Starting the second game fails with OutdatedGameSetup. The schedule is dropped and the
		//    drop is reported.
		advance_process();
		assert_eq!(GameSchedules::<Test>::get().len(), 0);
		assert!(crate::Game::<Test>::get().is_none());
		System::assert_has_event(
			Event::<Test>::GameScheduleDropped {
				game_play_time: game_2.game_play_time,
				error: Error::<Test>::OutdatedGameSetup.into(),
			}
			.into(),
		);
	});
}

// Test 2 successive games:
// - a player that signs up for the first game but not for the second game
#[test]
fn not_registered_in_game_is_equal_absent() {
	new_test_ext().execute_with(|| {
		let players = [AccountOrPerson::Account(ALICE), AccountOrPerson::Account(BOB)];

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario(schedule, &players, |_player| {
			Some(
				vec![
					vec![Report::Person].try_into().unwrap(),
					vec![Report::Person].try_into().unwrap(),
				]
				.try_into()
				.unwrap(),
			)
		});

		// Game history for first game and attendance history for both players.
		assert_eq!(GameHistory::<Test>::get(1), Some(10));
		assert_eq!(PlayerAttendanceHistory::<Test>::get(AccountOrPerson::Account(ALICE)), vec![1]);
		assert_eq!(PlayerAttendanceHistory::<Test>::get(AccountOrPerson::Account(BOB)), vec![1]);

		for player in players {
			let score = indiv_pallet_score::Participants::<Test>::get(player).unwrap();
			assert_eq!(score.score, 1);
			assert_eq!(score.streak.attendance(), 1);
		}

		let players = [AccountOrPerson::Account(ALICE)];

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario(schedule, &players, |_player| {
			Some(vec![BoundedVec::default(), BoundedVec::default()].try_into().unwrap())
		});

		// Second game's history recorded and ALICE attendance history includes both games.
		assert_eq!(GameHistory::<Test>::get(2), Some(25));
		assert_eq!(
			PlayerAttendanceHistory::<Test>::get(AccountOrPerson::Account(ALICE)),
			vec![1, 2]
		);

		for player in players {
			let score = indiv_pallet_score::Participants::<Test>::get(player).unwrap();
			assert_eq!(score.score, 3);
			assert_eq!(score.streak.attendance(), 2);
		}

		// Bob didn't register
		let score =
			indiv_pallet_score::Participants::<Test>::get(AccountOrPerson::Account(BOB)).unwrap();
		assert_eq!(score.score, 0);
		assert_eq!(score.streak.absence(), 1);
	});
}

#[test]
fn offboard_archived_player() {
	new_test_ext().execute_with(|| {
		// ------------------------------------------------------
		// 1) Create a new game with exactly ONE player, who ends up being archived at the end
		//    (score == 0).
		// ------------------------------------------------------

		// We'll use a single player named ALICE
		let alice = AccountOrPerson::Account(ALICE);

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario(
			schedule,
			slice::from_ref(&alice),
			|_player| None, // ALICE doesn't report at all
		);

		// At this point, ALICE is archived, because she ends up with zero score:
		assert!(ArchivedPlayers::<Test>::contains_key(&alice), "Player should have been archived");

		// ------------------------------------------------------
		// 2) Offboard the archived player
		// ------------------------------------------------------

		// We call offboard using ALICE's signature origin
		assert_ok!(Game::offboard(RuntimeOrigin::signed(ALICE)));

		// The Offboarded event is emitted.
		System::assert_has_event(Event::<Test>::Offboarded { who: alice.clone() }.into());

		// offboard() removes them from ArchivedPlayers and from indiv_pallet_score as well
		assert!(
			!ArchivedPlayers::<Test>::contains_key(&alice),
			"Player should no longer be archived after offboard"
		);

		// Also confirm that the player is no longer in the Score participants map
		assert_eq!(
			indiv_pallet_score::Participants::<Test>::get(&alice),
			None,
			"Player must be removed from the Score participants too"
		);
	});
}

#[test]
fn offboard_live_player() {
	use sp_statement_store::{get_allowance, StatementAllowance};

	new_test_ext().execute_with(|| {
		// ------------------------------------------------------
		// 1) Create a new game with ALICE, who remains "live" (i.e. not archived).
		// ------------------------------------------------------

		let alice = AccountOrPerson::Account(ALICE);
		let expected_allowance: StatementAllowance = PlayerStatementLimit::get();
		let zero_allowance = StatementAllowance::default();

		// Initial allowance should be zero.
		assert_eq!(get_allowance(ALICE), zero_allowance);

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario(schedule, slice::from_ref(&alice), |_player| {
			Some(vec![BoundedVec::default(), BoundedVec::default()].try_into().unwrap())
		});

		// ALICE is a "live" participant => was never archived
		assert!(!ArchivedPlayers::<Test>::contains_key(&alice), "ALICE should not be archived");
		// She should have a nonzero score
		let score =
			indiv_pallet_score::Participants::<Test>::get(&alice).expect("Score must exist");
		assert!(score.score > 0, "ALICE must have a positive score, thus not archived");
		// Allowance should be set for the live player.
		assert_eq!(
			get_allowance(ALICE),
			expected_allowance,
			"ALICE should have allowance while being a live player"
		);

		// ------------------------------------------------------
		// 2) Offboard the "live" (non-archived) player
		// ------------------------------------------------------

		// We call offboard
		assert_ok!(Game::offboard(RuntimeOrigin::signed(ALICE)));

		// The Offboarded event is emitted.
		System::assert_has_event(Event::<Test>::Offboarded { who: alice.clone() }.into());

		// Confirm that it removed ALICE from Players or ArchivedPlayers
		assert!(!Players::<Test>::contains_key(&alice), "Player storage must be gone");
		assert!(
			!ArchivedPlayers::<Test>::contains_key(&alice),
			"ArchivedPlayers entry must also be gone"
		);
		// Confirm removed from Score
		assert_eq!(
			indiv_pallet_score::Participants::<Test>::get(&alice),
			None,
			"Must be removed from Score participants"
		);
		// Allowance must be cleared after offboarding.
		assert_eq!(
			get_allowance(ALICE),
			zero_allowance,
			"ALICE allowance should be 0 after offboarding as a live player"
		);
	});
}

const OTHER_GRANT: StatementAllowance = StatementAllowance { max_count: 7, max_size: 70 };

fn limits_granting(granted: StatementAllowance) -> Option<PlayerStatementLimitsRecord> {
	Some(PlayerStatementLimitsRecord { granted: granted.into(), next: None })
}

/// A report that confirms every co-player, so `reporter` attends and stays live.
fn attending_report(reporter: &AccountOrPerson<AccountId32>) -> FullReport<Test> {
	build_report_with_opinion(reporter, |_| Report::Person)
}

fn live_player_schedule(game_play_time: u32) -> GameSchedule<u32, u128> {
	GameSchedule::<u32, u128> { game_play_time, rounds: 2, max_group_size: 2, ..Default::default() }
}

fn solo_player_schedule(game_play_time: u32) -> GameSchedule<u32, u128> {
	GameSchedule::<u32, u128> { game_play_time, rounds: 1, max_group_size: 2, ..Default::default() }
}

/// Plays one game that `accounts` attend. Each account holds `OTHER_GRANT` from another pallet.
fn sign_up_live_players_with_other_grant(accounts: &[AccountId32]) {
	for account in accounts {
		increase_allowance_by(account, OTHER_GRANT);
	}
	let players = accounts.iter().cloned().map(AccountOrPerson::Account).collect::<Vec<_>>();
	run_game_scenario(live_player_schedule(25), &players, |p| Some(attending_report(p)));
}

/// Plays one game with ALICE, applies `change` to `PlayerStatementLimit` and offboards ALICE.
///
/// Asserts that ALICE keeps only `OTHER_GRANT`.
fn assert_offboard_revokes_the_granted_allowance(change: fn(u32) -> u32) {
	new_test_ext().execute_with(|| {
		let granted = PlayerStatementLimit::get();
		sign_up_live_players_with_other_grant(&[ALICE]);
		assert_eq!(get_allowance(ALICE), OTHER_GRANT.saturating_add(granted.clone()));

		PlayerStatementLimit::set(&StatementAllowance {
			max_count: change(granted.max_count),
			max_size: change(granted.max_size),
		});
		assert_ok!(Game::offboard(RuntimeOrigin::signed(ALICE)));

		assert_eq!(get_allowance(ALICE), OTHER_GRANT);
	});
}

#[test]
fn offboard_revokes_the_granted_player_allowance_after_a_limit_increase() {
	assert_offboard_revokes_the_granted_allowance(|limit| limit * 2);
}

#[test]
fn offboard_revokes_the_granted_player_allowance_after_a_limit_decrease() {
	assert_offboard_revokes_the_granted_allowance(|limit| limit / 2);
}

#[test]
fn player_processing_moves_live_players_to_a_changed_limit() {
	new_test_ext().execute_with(|| {
		let granted = PlayerStatementLimit::get();
		sign_up_live_players_with_other_grant(&[ALICE]);
		let raised = StatementAllowance { max_count: 2000, max_size: 2000 };
		PlayerStatementLimit::set(&raised);

		run_game_scenario_with_phase(
			live_player_schedule(60),
			|| {
				for account in [ALICE, BOB] {
					assert_ok!(sign_up_account(account));
				}
				// A new player gets the granted limit until player processing.
				assert_eq!(get_allowance(BOB), granted);
			},
			|| {
				for account in [ALICE, BOB] {
					let report = attending_report(&AccountOrPerson::Account(account.clone()));
					assert_ok!(Game::report(RuntimeOrigin::signed(account), report));
				}
			},
		);

		assert_eq!(get_allowance(ALICE), OTHER_GRANT.saturating_add(raised.clone()));
		assert_eq!(get_allowance(BOB), raised.clone());
		assert_eq!(PlayerStatementLimits::<Test>::get(), limits_granting(raised));

		assert_ok!(Game::offboard(RuntimeOrigin::signed(ALICE)));
		assert_eq!(get_allowance(ALICE), OTHER_GRANT);
	});
}

#[test]
fn player_processing_moves_live_alias_players_to_a_changed_limit() {
	new_test_ext().execute_with(|| {
		let alias = id_to_alias(101);
		let players = [AccountOrPerson::Person(alias), AccountOrPerson::Person(id_to_alias(102))];
		run_game_scenario(live_player_schedule(25), &players, |p| Some(attending_report(p)));
		let raised = StatementAllowance { max_count: 2000, max_size: 2000 };
		PlayerStatementLimit::set(&raised);
		run_game_scenario(live_player_schedule(60), &players, |p| Some(attending_report(p)));
		assert_eq!(get_allowance(AccountId32::new(alias)), raised);
	});
}

#[test]
fn player_processing_restores_the_limit_after_a_depleted_limit() {
	new_test_ext().execute_with(|| {
		let granted = PlayerStatementLimit::get();
		let players = [AccountOrPerson::Account(ALICE), AccountOrPerson::Account(BOB)];
		run_game_scenario(live_player_schedule(25), &players, |p| Some(attending_report(p)));

		// A revocation of this size would remove more than `granted` holds.
		PlayerStatementLimit::set(&StatementAllowance {
			max_count: 0,
			max_size: granted.max_size * 2,
		});
		run_game_scenario(live_player_schedule(60), &players, |p| Some(attending_report(p)));
		assert_eq!(get_allowance(ALICE), StatementAllowance::default());
		assert_eq!(PlayerStatementLimits::<Test>::get(), limits_granting(Default::default()));

		PlayerStatementLimit::set(&granted);
		run_game_scenario(live_player_schedule(95), &players, |p| Some(attending_report(p)));
		assert_eq!(get_allowance(ALICE), granted);
	});
}

#[test]
fn player_processing_applies_the_limit_at_its_start() {
	new_test_ext().execute_with(|| {
		sign_up_live_players_with_other_grant(&[ALICE, BOB]);
		let first = StatementAllowance { max_count: 2000, max_size: 2000 };
		PlayerStatementLimit::set(&first);

		let schedule = live_player_schedule(60);
		assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![schedule.clone()]));
		advance_process();
		for account in [ALICE, BOB] {
			assert_ok!(Game::sign_up_with_account(
				RuntimeOrigin::signed(account),
				DEFAULT_IDENTIFIER_KEY,
				None
			));
		}
		advance_to_reporting_phase(&schedule);
		for account in [ALICE, BOB] {
			let report = attending_report(&AccountOrPerson::Account(account.clone()));
			assert_ok!(Game::report(RuntimeOrigin::signed(account), report));
		}
		let report_ends = GameTimes::<Test>::reporting_end(&schedule);
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((report_ends + 1) as u64));
		advance_process(); // reporting -> player process step1

		// Process one player, then change the limit.
		let one_player = <Test as Config>::WeightInfo::player_process_step1()
			.saturating_add(<Test as Config>::WeightInfo::player_process_step1_inner_loop(2));
		Game::player_process_step1(&mut WeightMeter::with_limit(one_player));
		assert!(matches!(
			crate::Game::<Test>::get().unwrap().state,
			GameState::PlayerProcess {
				step: PlayerProcessStep::Step1ProcessPlayers { last_iteration: Some(_), .. }
			}
		));
		PlayerStatementLimit::set(&StatementAllowance { max_count: 3000, max_size: 3000 });
		advance_process(); // step1 -> step2
		advance_process(); // step2 -> step3
		advance_process(); // step3 -> done

		for account in [ALICE, BOB] {
			assert_eq!(get_allowance(account), OTHER_GRANT.saturating_add(first.clone()));
		}
		assert_eq!(PlayerStatementLimits::<Test>::get(), limits_granting(first));
	});
}

#[test]
fn archive_revokes_the_granted_player_allowance_after_a_limit_change() {
	new_test_ext().execute_with(|| {
		increase_allowance_by(ALICE, OTHER_GRANT);
		let lowered = StatementAllowance { max_count: 1, max_size: 1 };
		run_game_scenario_with_phase(
			solo_player_schedule(10),
			|| {
				assert_ok!(sign_up_with_lite_invite(ALICE));
			},
			// ALICE does not report, so the game archives ALICE.
			|| PlayerStatementLimit::set(&lowered),
		);

		assert!(ArchivedPlayers::<Test>::contains_key(AccountOrPerson::Account(ALICE)));
		assert_eq!(get_allowance(ALICE), OTHER_GRANT);
		assert_eq!(PlayerStatementLimits::<Test>::get(), limits_granting(lowered));
	});
}

#[test]
fn statement_account_switch_moves_the_granted_player_allowance() {
	new_test_ext().execute_with(|| {
		let granted = PlayerStatementLimit::get();
		let alias = id_to_alias(101);
		let previous_account = AccountId32::new(alias);
		let next_account = id_to_account(202);
		increase_allowance_by(&previous_account, OTHER_GRANT);
		run_game_scenario(
			solo_player_schedule(10),
			slice::from_ref(&AccountOrPerson::Person(alias)),
			|_| Some(vec![BoundedVec::default()].try_into().unwrap()),
		);

		PlayerStatementLimit::set(&StatementAllowance { max_count: 2000, max_size: 2000 });
		run_game_scenario_with_phase(
			solo_player_schedule(25),
			|| {
				assert_ok!(Game::sign_up_with_alias(
					runtime_origin_for_alias(&alias),
					DEFAULT_IDENTIFIER_KEY,
					next_account.clone(),
					StatementSignature(next_account.clone()),
					None
				));
				assert_eq!(get_allowance(&previous_account), OTHER_GRANT);
				assert_eq!(get_allowance(&next_account), granted);
			},
			|| {},
		);
	});
}

#[test]
fn player_statement_limits_are_stored_on_first_grant() {
	new_test_ext().execute_with(|| {
		let granted = PlayerStatementLimit::get();
		assert!(!PlayerStatementLimits::<Test>::exists());

		assert_ok!(Game::new_game(&live_player_schedule(10)));
		assert_ok!(sign_up_with_lite_invite(ALICE));
		PlayerStatementLimit::set(&StatementAllowance { max_count: 1, max_size: 1 });

		assert_eq!(PlayerStatementLimits::<Test>::get(), limits_granting(granted.clone()));
		assert_ok!(sign_up_with_lite_invite(BOB));
		assert_eq!(get_allowance(BOB), granted);
	});
}

parameter_types! {
	pub PlayerStatementLimitBeforeV2: StatementAllowance =
		StatementAllowance { max_count: 5, max_size: 50 };
}

#[test]
fn migration_v2_stores_the_allowance_that_players_hold() {
	new_test_ext().execute_with(|| {
		StorageVersion::new(1).put::<Game>();

		MigrateV1ToV2::<Test, PlayerStatementLimitBeforeV2>::on_runtime_upgrade();

		assert_eq!(
			PlayerStatementLimits::<Test>::get(),
			limits_granting(PlayerStatementLimitBeforeV2::get())
		);
		assert_eq!(Game::on_chain_storage_version(), StorageVersion::new(2));
	});
}

#[test]
fn migration_v2_runs_only_from_version_one() {
	new_test_ext().execute_with(|| {
		StorageVersion::new(0).put::<Game>();

		MigrateV1ToV2::<Test, PlayerStatementLimitBeforeV2>::on_runtime_upgrade();

		assert!(!PlayerStatementLimits::<Test>::exists());
	});
}

// `sign_up_with_account` gives no credibility, so it refuses an account that has none.
#[test]
fn sign_up_with_account_refuses_a_new_account() {
	new_test_ext().execute_with(|| {
		assert_ok!(Game::new_game(&solo_player_schedule(10)));

		assert_noop!(
			Game::sign_up_with_account(RuntimeOrigin::signed(ALICE), DEFAULT_IDENTIFIER_KEY, None),
			Error::<Test>::NotActivePlayer
		);
		assert!(!Players::<Test>::contains_key(AccountOrPerson::Account(ALICE)));
	});
}

// An archived account lost its credibility, so `sign_up_with_account` refuses it. A lite invite
// signs it up again.
#[test]
fn sign_up_with_account_refuses_an_archived_account() {
	new_test_ext().execute_with(|| {
		let alice = AccountOrPerson::Account(ALICE);
		// ALICE does not report, so the game archives her.
		run_game_scenario(solo_player_schedule(10), slice::from_ref(&alice), |_| None);
		assert!(ArchivedPlayers::<Test>::contains_key(&alice));

		assert_ok!(Game::new_game(&solo_player_schedule(40)));
		assert_noop!(
			Game::sign_up_with_account(RuntimeOrigin::signed(ALICE), DEFAULT_IDENTIFIER_KEY, None),
			Error::<Test>::NotActivePlayer
		);
		assert!(ArchivedPlayers::<Test>::contains_key(&alice));
		assert!(!Players::<Test>::contains_key(&alice));

		assert_ok!(sign_up_with_lite_invite(ALICE));
		assert!(Players::<Test>::get(&alice).is_some_and(|player| player.is_registered()));
	});
}

// An active player signs up without a fee and keeps its first game and its credibility.
#[test]
fn sign_up_with_account_accepts_an_active_player() {
	new_test_ext().execute_with(|| {
		let alice = AccountOrPerson::Account(ALICE);
		// ALICE attends a game, so she stays an active player.
		run_game_scenario(solo_player_schedule(10), slice::from_ref(&alice), |_| {
			Some(vec![BoundedVec::default()].try_into().unwrap())
		});
		let first_game =
			Players::<Test>::get(&alice).expect("ALICE is an active player").first_game;

		assert_ok!(Game::new_game(&solo_player_schedule(40)));
		let post_info =
			Game::sign_up_with_account(RuntimeOrigin::signed(ALICE), DEFAULT_IDENTIFIER_KEY, None)
				.expect("an active player signs up");

		assert_eq!(post_info.pays_fee, Pays::No);
		let player = Players::<Test>::get(&alice).expect("ALICE is an active player");
		assert!(player.is_registered());
		assert_eq!(player.first_game, first_game);
		assert!(matches!(player.credibility, PlayerCredibility::Invited));
	});
}

#[test]
fn archived_player_can_sign_up_again() {
	new_test_ext().execute_with(|| {
		// ------------------------------------------------------
		// 1) Create a game with ALICE, who is archived by having zero score after that game
		//    finishes.
		// ------------------------------------------------------

		let alice = AccountOrPerson::Account(ALICE);

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario(
			schedule,
			slice::from_ref(&alice),
			|_player| None, // ALICE doesn't report at all
		);

		// She should now be archived
		assert!(ArchivedPlayers::<Test>::contains_key(&alice));

		// ------------------------------------------------------
		// 2) Start a brand new game, ALICE tries to sign up again. This triggers the
		//    "ArchivedPlayers::<T>::take(...)" logic that reintroduces her in `Players`.
		// ------------------------------------------------------

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario(schedule, slice::from_ref(&alice), |_player| {
			Some(vec![BoundedVec::default(), BoundedVec::default()].try_into().unwrap())
		});

		// Check that this removed ALICE from Archived
		assert!(
			!ArchivedPlayers::<Test>::contains_key(&alice),
			"Archived player must be cleared once they sign up again"
		);
		assert!(Players::<Test>::contains_key(&alice), "Player should now reappear in Players");
	});
}

// An account that signs up and misses a game stays a player while it has score left. An absence
// costs the length of the absence streak.
#[test]
fn lite_invited_player_archival_flow() {
	new_test_ext().execute_with(|| {
		let alice = AccountOrPerson::Account(ALICE);
		let score = || indiv_pallet_score::Participants::<Test>::get(&alice).unwrap().score;
		let is_active = || {
			Players::<Test>::contains_key(&alice) && !ArchivedPlayers::<Test>::contains_key(&alice)
		};

		// ALICE attends two games in a row.
		run_game_scenario(solo_player_schedule(10), slice::from_ref(&alice), |_| {
			Some(vec![BoundedVec::default()].try_into().unwrap())
		});
		assert_eq!(score(), 1);
		assert!(is_active());
		run_game_scenario(solo_player_schedule(20), slice::from_ref(&alice), |_| {
			Some(vec![BoundedVec::default()].try_into().unwrap())
		});
		assert_eq!(score(), 3);
		assert!(is_active());

		// ALICE signs up and does not report. She has score left, so she stays a player.
		run_game_scenario(solo_player_schedule(60), slice::from_ref(&alice), |_| None);
		assert_eq!(score(), 2);
		assert!(is_active());

		// The second absence in a row costs her remaining score, so the game archives her.
		run_game_scenario(solo_player_schedule(90), slice::from_ref(&alice), |_| None);
		assert_eq!(score(), 0);
		assert!(!Players::<Test>::contains_key(&alice));
		assert!(ArchivedPlayers::<Test>::contains_key(&alice));
	});
}

#[test]
fn cannot_offboard_during_game() {
	new_test_ext().execute_with(|| {
		// ------------------------------------------------------
		// 1) Create a game with ALICE
		// ------------------------------------------------------

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		assert_ok!(Game::new_game(&schedule));

		// Sign up
		assert_ok!(sign_up_with_lite_invite(ALICE));

		// ------------------------------------------------------
		// 2) try offboarding
		// ------------------------------------------------------
		assert_noop!(
			Game::offboard(RuntimeOrigin::signed(ALICE)),
			Error::<Test>::CannotOffboardWhileRegisteredForGame,
		);
	});
}

#[test]
fn cannot_register_twice() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		// 1) Create a new game
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// 2) First sign_up should succeed
		assert_ok!(sign_up_with_lite_invite(ALICE));

		// The SignedUp event is emitted.
		System::assert_has_event(
			Event::<Test>::SignedUp { who: AccountOrPerson::Account(ALICE) }.into(),
		);

		// 3) Second sign_up should fail with `AlreadyRegistered`
		assert_noop!(
			Game::sign_up_with_account(RuntimeOrigin::signed(ALICE), DEFAULT_IDENTIFIER_KEY, None),
			Error::<Test>::AlreadyRegistered
		);
	});
}

#[test]
fn reports_open_when_the_game_starts() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		assert_ok!(sign_up_with_lite_invite(ALICE));
		advance_to_reporting_phase(&schedule);
		let full_report: FullReport<Test> = vec![BoundedVec::default()].try_into().unwrap();

		// The shuffle ends before the game starts.
		let game_date = u64::from(crate::Game::<Test>::get().unwrap().game_date);
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(game_date - 1));
		assert_noop!(
			Game::report(RuntimeOrigin::signed(ALICE), full_report.clone()),
			Error::<Test>::NoReporting
		);

		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(game_date));
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), full_report));
	});
}

#[test]
fn cannot_report_twice() {
	new_test_ext().execute_with(|| {
		// Create a new game.
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// Sign up player.
		assert_ok!(sign_up_with_lite_invite(ALICE));

		advance_to_reporting_phase(&schedule);

		// Player sees exactly 0 other player.
		let partial_report: BoundedVec<Report, _> = BoundedVec::default();
		let full_report: BoundedVec<_, _> = vec![partial_report]
			.try_into()
			.expect("Failed to convert Vec<BoundedVec<Report>> into FullReport<T>");

		// First call to report is OK.
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), full_report.clone()));

		// The ReportSubmitted event is emitted.
		System::assert_has_event(
			Event::<Test>::ReportSubmitted {
				who: AccountOrPerson::Account(ALICE),
				game_index: GameIndex::<Test>::get(),
			}
			.into(),
		);

		// Second call to report should fail with ReportAlreadySent.
		assert_noop!(
			Game::report(RuntimeOrigin::signed(ALICE), full_report),
			Error::<Test>::ReportAlreadySent
		);
	});
}

mod games_scheduling {
	use super::*;
	use frame_support::pallet_prelude::Get;
	use sp_runtime::Weight;

	#[test]
	fn schedule_games_validates_game_params() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			// No ongoing game
			assert!(crate::Game::<Test>::get().is_none());

			// No scheduled games
			assert_eq!(GameSchedules::<Test>::get().len(), 0);

			// Attempt to schedule a game with invalid number of rounds fails
			assert_noop!(
				Game::schedule_games(
					RuntimeOrigin::root(),
					vec![GameSchedule::<u32, u128> {
						game_play_time: 100,
						rounds: 0, // rounds must be > 0
						max_group_size: 2,
						..Default::default()
					}]
				),
				Error::<Test>::InvalidGameSetup
			);

			// Attempt to schedule a game with invalid group size fails
			assert_noop!(
				Game::schedule_games(
					RuntimeOrigin::root(),
					vec![GameSchedule::<u32, u128> {
						game_play_time: 100,
						rounds: 2,
						max_group_size: 0, // max_group_size must be > MinGroupSize
						..Default::default()
					}]
				),
				Error::<Test>::InvalidGameSetup
			);

			// Success given valid parameters
			assert_ok!(Game::schedule_games(
				RuntimeOrigin::root(),
				vec![GameSchedule::<u32, u128> {
					game_play_time: 100,
					rounds: 2,
					max_group_size: 2,
					..Default::default()
				}]
			));

			// The GamesScheduled event is emitted.
			System::assert_has_event(Event::<Test>::GamesScheduled { count: 1 }.into());

			assert_eq!(GameSchedules::<Test>::get().len(), 1);
		});
	}

	#[test]
	fn schedule_games_requires_min_group_size() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			MinGroupSize::set(&2);

			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 100,
				rounds: 2,
				max_group_size: 2,
				..Default::default()
			};
			assert_noop!(Game::new_game(&schedule), Error::<Test>::InvalidGameSetup);
			assert_noop!(
				Game::schedule_games(RuntimeOrigin::root(), vec![schedule.clone()]),
				Error::<Test>::InvalidGameSetup
			);

			assert_ok!(Game::schedule_games(
				RuntimeOrigin::root(),
				vec![GameSchedule { max_group_size: 3, ..schedule }]
			));
		});
	}

	#[test]
	fn schedule_games_checks_if_max_games_scheduled_limit_is_respected() {
		new_test_ext().execute_with(|| {
			// let offset: u32 = <Test as Config>::GamePhasesOffset::get();

			// No ongoing game
			assert!(crate::Game::<Test>::get().is_none());

			// No scheduled games
			assert_eq!(GameSchedules::<Test>::get().len(), 0);

			// Attempt to schedule more than the limit fails
			let max_games: usize = <Test as Config>::MaxGameSchedules::get();
			// Play times start at 100: a schedule at 0 leaves no room before its registration.
			let too_many_games = (0..max_games + 1)
				.map(|i| GameSchedule::<u32, u128> {
					game_play_time: (i as u32 + 1) * 100,
					rounds: 2,
					max_group_size: 2,
					..Default::default()
				})
				.collect::<Vec<_>>();

			assert_noop!(
				Game::schedule_games(RuntimeOrigin::root(), too_many_games),
				Error::<Test>::TooManyGameSchedules
			);

			// Attempt to schedule less than the limit succeeds
			let games_within_limit = (0..max_games - 1)
				.map(|i| GameSchedule::<u32, u128> {
					game_play_time: (i as u32 + 1) * 100,
					rounds: 2,
					max_group_size: 2,
					..Default::default()
				})
				.collect::<Vec<_>>();

			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), games_within_limit.clone()));

			assert_eq!(GameSchedules::<Test>::get().len(), max_games - 1);

			// Attempt to schedule more games that would cross the limit fails
			assert_noop!(
				Game::schedule_games(
					RuntimeOrigin::root(),
					vec![
						GameSchedule::<u32, u128> {
							game_play_time: 100,
							rounds: 2,
							max_group_size: 2,
							..Default::default()
						},
						GameSchedule::<u32, u128> {
							game_play_time: 200,
							rounds: 2,
							max_group_size: 2,
							..Default::default()
						}
					]
				),
				Error::<Test>::TooManyGameSchedules
			);

			// Attempt to schedule more games, that would reach the limit succeeds
			assert_ok!(Game::schedule_games(
				RuntimeOrigin::root(),
				vec![GameSchedule::<u32, u128> {
					game_play_time: max_games as u32 * 100,
					rounds: 2,
					max_group_size: 2,
					..Default::default()
				}]
			));

			assert_eq!(GameSchedules::<Test>::get().len(), max_games);
		});
	}

	#[test]
	fn schedule_games_checks_chronological_order_of_provided_schedules() {
		new_test_ext().execute_with(|| {
			// No ongoing game
			assert!(crate::Game::<Test>::get().is_none());

			// No scheduled games
			assert_eq!(GameSchedules::<Test>::get().len(), 0);

			// Attempt to schedule games listed in non-chronological order fails
			assert_noop!(
				Game::schedule_games(
					RuntimeOrigin::root(),
					vec![
						GameSchedule::<u32, u128> {
							game_play_time: 200,
							rounds: 2,
							max_group_size: 2,
							..Default::default()
						},
						GameSchedule::<u32, u128> {
							game_play_time: 100, // Earlier than the previous game
							rounds: 2,
							max_group_size: 2,
							..Default::default()
						}
					]
				),
				Error::<Test>::InvalidGameSetup
			);

			// Attempt to schedule games listed in chronological order succeeds
			assert_ok!(Game::schedule_games(
				RuntimeOrigin::root(),
				vec![
					GameSchedule::<u32, u128> {
						game_play_time: 100,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					},
					GameSchedule::<u32, u128> {
						game_play_time: 200,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					}
				]
			));

			// One ongoing game exists - just before the previously scheduled games
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 20,
				rounds: 2,
				max_group_size: 2,
				..Default::default()
			};
			assert_ok!(Game::new_game(&schedule));

			// The above scenario once again - games times correct and past last scheduled game
			assert_ok!(Game::schedule_games(
				RuntimeOrigin::root(),
				vec![
					GameSchedule::<u32, u128> {
						game_play_time: 300,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					},
					GameSchedule::<u32, u128> {
						game_play_time: 400,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					}
				]
			));
		});
	}

	#[test]
	fn schedule_games_checks_for_time_overlaps_between_games() {
		new_test_ext().execute_with(|| {
			// No ongoing game
			assert!(crate::Game::<Test>::get().is_none());

			// No scheduled games
			assert_eq!(GameSchedules::<Test>::get().len(), 0);

			// Attempt to schedule two games that overlap fails
			let game1 = GameSchedule::<u32, u128> {
				game_play_time: 100,
				rounds: 2,
				max_group_size: 2,
				..Default::default()
			};

			let game1_player_process_end = GameTimes::<Test>::player_process_end(&game1);
			let minimal_next_game_play_time = minimal_next_game_play_time(&game1);
			let game2 = GameSchedule::<u32, u128> {
				// game2 reporting would start at game1 estimated end, leaving no time for
				// registration and shuffle
				game_play_time: game1_player_process_end,
				rounds: 2,
				max_group_size: 2,
				..Default::default()
			};

			assert_noop!(
				Game::schedule_games(RuntimeOrigin::root(), vec![game1.clone(), game2]),
				Error::<Test>::InvalidGameSetup
			);

			let game2_bis = GameSchedule::<u32, u128> {
				// Sill off by one second
				game_play_time: minimal_next_game_play_time - 1,
				rounds: 2,
				max_group_size: 2,
				..Default::default()
			};

			assert_noop!(
				Game::schedule_games(RuntimeOrigin::root(), vec![game1.clone(), game2_bis]),
				Error::<Test>::InvalidGameSetup
			);

			// Succeeds otherwise
			let game2_no_overlap = GameSchedule::<u32, u128> {
				game_play_time: minimal_next_game_play_time,
				rounds: 2,
				max_group_size: 2,
				..Default::default()
			};

			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![game1, game2_no_overlap]));

			assert_eq!(GameSchedules::<Test>::get().len(), 2);
		});
	}

	#[test]
	fn games_to_schedule_must_be_after_currently_scheduled_ones() {
		new_test_ext().execute_with(|| {
			// No ongoing game
			assert!(crate::Game::<Test>::get().is_none());

			// Several scheduled games
			let existing_games = vec![
				GameSchedule::<u32, u128> {
					game_play_time: 100,
					rounds: 2,
					max_group_size: 2,
					..Default::default()
				},
				GameSchedule::<u32, u128> {
					game_play_time: 200,
					rounds: 2,
					max_group_size: 2,
					..Default::default()
				},
				GameSchedule::<u32, u128> {
					game_play_time: 300,
					rounds: 2,
					max_group_size: 2,
					..Default::default()
				},
			];

			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), existing_games.clone()));

			// Attempt to schedule a game before the scheduled ones fails
			assert_noop!(
				Game::schedule_games(
					RuntimeOrigin::root(),
					vec![GameSchedule::<u32, u128> {
						game_play_time: 50, // Before first game
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					}]
				),
				Error::<Test>::InvalidGameSetup
			);

			// Attempt to schedule a game in between the scheduled ones fails
			assert_noop!(
				Game::schedule_games(
					RuntimeOrigin::root(),
					vec![GameSchedule::<u32, u128> {
						game_play_time: 150, // Between first and second games
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					}]
				),
				Error::<Test>::InvalidGameSetup
			);

			// Attempt to schedule a games after the scheduled ones succeeds
			assert_ok!(Game::schedule_games(
				RuntimeOrigin::root(),
				vec![GameSchedule::<u32, u128> {
					game_play_time: 400, // After all existing games
					rounds: 2,
					max_group_size: 2,
					..Default::default()
				}]
			));

			assert_eq!(GameSchedules::<Test>::get().len(), 4);
		});
	}

	#[test]
	fn remove_scheduled_game_fails_given_not_existing_game() {
		new_test_ext().execute_with(|| {
			// Two scheduled games
			assert_ok!(Game::schedule_games(
				RuntimeOrigin::root(),
				vec![
					GameSchedule::<u32, u128> {
						game_play_time: 100,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					},
					GameSchedule::<u32, u128> {
						game_play_time: 200,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					}
				]
			));

			// Attempt to remove a game that doesn't exist in the schedule fails
			assert_noop!(
				Game::remove_scheduled_game(RuntimeOrigin::root(), 300),
				Error::<Test>::NoSuchGameScheduled
			);

			// The schedule remains unchanged
			assert_eq!(GameSchedules::<Test>::get().len(), 2);
		});
	}

	#[test]
	fn remove_scheduled_game_succeeds_for_games_regardless_their_order_in_schedule() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			// Several scheduled games
			assert_ok!(Game::schedule_games(
				RuntimeOrigin::root(),
				vec![
					GameSchedule::<u32, u128> {
						game_play_time: 100,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					},
					GameSchedule::<u32, u128> {
						game_play_time: 200,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					},
					GameSchedule::<u32, u128> {
						game_play_time: 300,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					},
					GameSchedule::<u32, u128> {
						game_play_time: 400,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					},
					GameSchedule::<u32, u128> {
						game_play_time: 500,
						rounds: 2,
						max_group_size: 2,
						..Default::default()
					}
				]
			));
			assert_eq!(GameSchedules::<Test>::get().len(), 5);

			// Attempt to remove the 2nd game succeeds
			assert_ok!(Game::remove_scheduled_game(RuntimeOrigin::root(), 200));
			System::assert_has_event(
				Event::<Test>::ScheduledGameRemoved { game_play_time: 200 }.into(),
			);
			assert_eq!(GameSchedules::<Test>::get().len(), 4);

			// Attempt to remove the last game succeeds
			assert_ok!(Game::remove_scheduled_game(RuntimeOrigin::root(), 500));
			System::assert_has_event(
				Event::<Test>::ScheduledGameRemoved { game_play_time: 500 }.into(),
			);
			assert_eq!(GameSchedules::<Test>::get().len(), 3);

			// Attempt to remove the first game succeeds
			assert_ok!(Game::remove_scheduled_game(RuntimeOrigin::root(), 100));
			System::assert_has_event(
				Event::<Test>::ScheduledGameRemoved { game_play_time: 100 }.into(),
			);
			assert_eq!(GameSchedules::<Test>::get().len(), 2);
		});
	}

	/// Describes the full execution flow of games scheduling, including execution of scheduled
	/// games.
	/// Initial state: no ongoing game, no scheduled games.
	/// The flow goes as follows:
	/// 1. A few games are scheduled: ManagerOrigin calls schedule_games.
	/// 2. Enough time passes for the first scheduled game to become the ongoing game (through the
	///    `start_game` step).
	/// 3. The first game passes through all of its phases and is no longer the ongoing game
	///    (removed from the storage item).
	/// 4. The second game from the schedule is scheduled as next game.
	/// 5. The process repeats till there's no more scheduled games.
	#[test]
	fn games_scheduling_flow() {
		new_test_ext().execute_with(|| {
			let players = [AccountOrPerson::Account(ALICE), AccountOrPerson::Account(BOB)];

			// 1. A few games are scheduled
			let schedules = vec![
				GameSchedule::<u32, u128> {
					game_play_time: 100,
					rounds: 1,
					max_group_size: 2,
					..Default::default()
				},
				GameSchedule::<u32, u128> {
					game_play_time: 200,
					rounds: 1,
					max_group_size: 2,
					..Default::default()
				},
				GameSchedule::<u32, u128> {
					game_play_time: 300,
					rounds: 1,
					max_group_size: 2,
					..Default::default()
				},
			];
			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), schedules.clone()));
			assert_eq!(GameSchedules::<Test>::get().len(), 3);

			// 2. Enough time passes for the first scheduled game to become the ongoing game. No
			// ongoing game, so the first one from the schedule will become one.
			advance_process();
			assert!(crate::Game::<Test>::get().is_some());
			assert_eq!(GameSchedules::<Test>::get().len(), 2);

			// 3. The first game passes through all of its phases and is no longer the ongoing game.
			let game_1 = schedules[0].clone();
			run_basic_game_scenario_with_hooks(game_1, &players);

			// 4. The second game from the schedule is scheduled as next game.
			let game_2 = &schedules[1];
			assert_eq!(GameSchedules::<Test>::get().len(), 1);
			assert!(crate::Game::<Test>::get().is_some());
			assert_eq!(crate::Game::<Test>::get().unwrap().game_date, game_2.game_play_time);

			// 5. The process repeats till there's no more scheduled games.

			// The second game is executed
			run_basic_game_scenario_with_hooks(game_2.clone(), &players);

			// The last game becomes the ongoing game
			let game_3 = &schedules[2];
			assert_eq!(GameSchedules::<Test>::get().len(), 0);
			assert!(crate::Game::<Test>::get().is_some());
			assert_eq!(crate::Game::<Test>::get().unwrap().game_date, game_3.game_play_time);

			// The last game is executed
			run_basic_game_scenario_with_hooks(game_3.clone(), &players);
			assert!(crate::Game::<Test>::get().is_none());
		});
	}

	/// Verifies what happens in a case when there are more players to process than what can be
	/// achieved in one block for shuffle and player process phases
	#[test]
	fn many_players_to_process() {
		new_test_ext().execute_with(|| {
			// Generate 1000 players
			let mut players = vec![];
			for i in 0..1000 {
				let player = if i % 2 == 0 {
					AccountOrPerson::Account(id_to_account(i))
				} else {
					AccountOrPerson::Person(id_to_alias(i))
				};
				players.push(player);
			}

			// Some weight: big enough to process some shuffle and player process, and small enough
			// to not be able to process 1000 players in one block. The step budget is half of the
			// block weight, hence the doubling.
			let weights = Weight::from_parts(2 * (15 + 10 * 10), 2 * (15 + 10 * 10));

			// Two games are scheduled
			let schedules = vec![
				GameSchedule::<u32, u128> { game_play_time: 100, rounds: 1, max_group_size: 10, ..Default::default() },
				GameSchedule::<u32, u128> { game_play_time: 200, rounds: 1, max_group_size: 10, ..Default::default() },
			];
			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), schedules.clone()));
			assert_eq!(GameSchedules::<Test>::get().len(), 2);

			// The first game registration starts
			advance_process();
			assert!(crate::Game::<Test>::get().is_some());
			assert_eq!(GameSchedules::<Test>::get().len(), 1);
			assert!(
				crate::Game::<Test>::get().unwrap().state ==
					GameState::Registration { next_player_index: 0 }
			);

			// --- Below the game rolls through all of its phases

			let game = &schedules[0];
			// Sign up
			for p in &players {
				match p {
					AccountOrPerson::Account(account_id) => {
						assert_ok!(sign_up_with_lite_invite(account_id.clone()));
					},
					AccountOrPerson::Person(alias) => {
						let stmt_account = AccountId32::new(*alias);
						assert_ok!(Game::sign_up_with_alias(
							runtime_origin_for_alias(alias),
							DEFAULT_IDENTIFIER_KEY,
							stmt_account.clone(),
							StatementSignature(stmt_account),
							None,
						));
					},
				}
			}

			// Move time, end registration, shuffle
			MOCK_UNIX_TIME.with(|v| {
				*v.borrow_mut() = Duration::from_secs(
					<GameSchedule<u32, u128> as GameTimes<Test>>::registration_end(game) as u64 + 1,
				)
			});
			advance_process_with_weights(weights); // register to shuffle
			assert_eq!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } }
			);

			advance_process_with_weights(weights); // some incomplete shuffle
			assert!(
				matches!(
					crate::Game::<Test>::get().unwrap().state,
					GameState::Shuffle {
						step: ShuffleStep::Step1Insert { last_iteration: Some(_) }
					},
				),
				"Phase must still be in shuffle, we are testing for multi block shuffle",
			);

			let mut stop_at_step2 = false;

			// Finish the shuffle
			while matches!(crate::Game::<Test>::get().unwrap().state, GameState::Shuffle { .. }) {
				advance_process_with_weights(weights); // continue the shuffle
				stop_at_step2 |= matches!(
					crate::Game::<Test>::get().unwrap().state,
					GameState::Shuffle { step: ShuffleStep::Step2Retrieve { .. }}
				);
			}

			assert!(stop_at_step2, "To ensure correct flow if step 2 take multiple steps, we must check that it stopped at least once in step 2");

			// Now state is in report
			assert_eq!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Reporting { player_count: 1000 }
			);

			// Move time to game day
			MOCK_UNIX_TIME.with(|v| {
				*v.borrow_mut() =
					Duration::from_secs(GameTimes::<Test>::game_play_time(game) as u64)
			});

			let mut report = vec![];
			for _ in 0..9 {
				report.push(Report::Person);
			}

			// Each player sends a report for all other players
			for p in players {
				if let AccountOrPerson::Account(account_id) = p {
					assert_ok!(Game::report(
						RuntimeOrigin::signed(account_id),
						vec![report.clone().try_into().unwrap()].try_into().unwrap()
					));
				}
			}

			// Move time to after report_ends
			MOCK_UNIX_TIME.with(|v| {
				*v.borrow_mut() = Duration::from_secs(
					<GameSchedule<u32, u128> as GameTimes<Test>>::reporting_end(game) as u64 + 1,
				)
			});
			advance_process_with_weights(weights); // report to player process
			assert!(matches!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers { last_iteration: None, .. },
				}
			));

			advance_process_with_weights(weights); // some incomplete player process
			assert!(
				matches!(
					crate::Game::<Test>::get().unwrap().state,
					GameState::PlayerProcess {
						step: PlayerProcessStep::Step1ProcessPlayers {
							last_iteration: Some(_),
							..
						},
					}
				),
				"Phase must still be in processing, we are testing for multi block processing",
			);

			// finish the player process, then the clearing-indices and ending phases
			while crate::Game::<Test>::get().is_some() {
				advance_process_with_weights(weights);
			}

			// Now the game is finished
			assert!(crate::Game::<Test>::get().is_none());

			advance_process_with_weights(weights); // finished game to next game

			// New game has started
			assert_eq!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Registration { next_player_index: 0 }
			);
		});
	}
}

#[test]
fn kickout_scenarios() {
	new_test_ext().execute_with(|| {
		let kickout_time: u64 = <Test as Config>::NonPlayingKickoutTime::get();
		use frame_system::Pallet as SystemPallet;

		let alice_key = AccountOrPerson::Account(ALICE);

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario(schedule, &[AccountOrPerson::Account(ALICE)], |_player| None);

		assert!(
			ArchivedPlayers::<Test>::contains_key(&alice_key),
			"alice_account must be in ArchivedPlayers"
		);

		// Check `kickout` fails if not enough blocks have passed (Error::Early)
		let archived_since = match ArchivedPlayers::<Test>::get(&alice_key).unwrap() {
			ArchivedPlayer::Kickable { archived_since, .. } => archived_since,
			ArchivedPlayer::Unkickable { .. } => panic!("alice must be kickable"),
		};
		SystemPallet::<Test>::set_block_number(archived_since + kickout_time);
		assert_noop!(Game::kickout(RuntimeOrigin::signed(EVE), ALICE), Error::<Test>::Early);

		// Succeeds if enough blocks have passed
		SystemPallet::<Test>::set_block_number(archived_since + kickout_time + 1);
		assert_ok!(Game::kickout(RuntimeOrigin::signed(EVE), ALICE));

		// The KickedOut event is emitted.
		System::assert_has_event(Event::<Test>::KickedOut { player: alice_key.clone() }.into());

		// Confirm the archived record is removed, and the score participant is removed
		assert!(
			!ArchivedPlayers::<Test>::contains_key(&alice_key),
			"kickout must remove from ArchivedPlayers"
		);
		assert_eq!(
			indiv_pallet_score::Participants::<Test>::get(&alice_key),
			None,
			"kickout also removes from indiv_pallet_score"
		);
	});
}

#[test]
fn person_cant_be_kicked() {
	new_test_ext().execute_with(|| {
		use crate::ArchivedPlayer;

		// We use a Person.
		let unkickable_player = AccountOrPerson::Person([1u8; 32]);

		// Now run a game scenario in which this externally recognized participant
		// fails to report (=> archived as Unkickable).
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario(
			schedule,
			std::slice::from_ref(&unkickable_player),
			/* no reporting => absent */
			|_p| None,
		);

		// Confirm that the participant is now archived as `Unkickable`.
		let archived = ArchivedPlayers::<Test>::get(&unkickable_player).expect("Must be archived");

		assert!(matches!(archived, ArchivedPlayer::Unkickable { .. }));
	});
}

// `offboard` must not erase `PlayerAttendanceHistory`.
#[test]
fn offboard_retains_attendance_history() {
	new_test_ext().execute_with(|| {
		let alice = AccountOrPerson::Account(ALICE);
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};

		// ALICE never reports → archived for inactivity, satisfies offboard's
		// `archived.is_some()` precondition.
		run_game_scenario(schedule, slice::from_ref(&alice), |_player| None);
		assert!(ArchivedPlayers::<Test>::contains_key(&alice));

		// Inject an attendance from an earlier game so we have something to test the
		// retention against (ALICE didn't report this game, so her natural attendance
		// is empty).
		let earlier_game = 99u32;
		Game::note_attendance(earlier_game, &alice);
		assert!(PlayerAttendanceHistory::<Test>::get(&alice).contains(&earlier_game));

		assert_ok!(Game::offboard(RuntimeOrigin::signed(ALICE)));

		assert!(
			PlayerAttendanceHistory::<Test>::get(&alice).contains(&earlier_game),
			"offboard must not erase PlayerAttendanceHistory",
		);
	});
}

// Same invariant for `kickout`. See `offboard_retains_attendance_history`.
#[test]
fn kickout_retains_attendance_history() {
	new_test_ext().execute_with(|| {
		use frame_system::Pallet as SystemPallet;
		let kickout_time: u64 = <Test as Config>::NonPlayingKickoutTime::get();
		let alice = AccountOrPerson::Account(ALICE);
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		// ALICE doesn't report → archived as kickable.
		run_game_scenario(schedule, slice::from_ref(&alice), |_player| None);
		assert!(ArchivedPlayers::<Test>::contains_key(&alice));

		let earlier_game = 99u32;
		Game::note_attendance(earlier_game, &alice);

		let since = SystemPallet::<Test>::block_number();
		SystemPallet::<Test>::set_block_number(since + kickout_time + 1);
		assert_ok!(Game::kickout(RuntimeOrigin::signed(EVE), ALICE));

		assert!(
			PlayerAttendanceHistory::<Test>::get(&alice).contains(&earlier_game),
			"kickout must not erase PlayerAttendanceHistory",
		);
	});
}

// Both Person- and Account-attendees count toward `GameParticipantCount`.
#[test]
fn note_attendance_counts_both_account_and_person_attendees() {
	new_test_ext().execute_with(|| {
		let game_index = 7u32;
		let alice = AccountOrPerson::Account(ALICE);
		let alias: Alias = [42u8; 32];
		let bob_person = AccountOrPerson::Person(alias);

		Game::note_attendance(game_index, &alice);
		assert!(PlayerAttendanceHistory::<Test>::get(&alice).contains(&game_index));
		assert_eq!(GameParticipantCount::<Test>::get(game_index), 1);

		Game::note_attendance(game_index, &bob_person);
		assert!(PlayerAttendanceHistory::<Test>::get(&bob_person).contains(&game_index));
		assert_eq!(GameParticipantCount::<Test>::get(game_index), 2);
	});
}

#[test]
fn test_player_scenario_dont_pay_fees() {
	new_test_ext().execute_with(|| {
		frame_system::Pallet::<Test>::inc_sufficients(&NOT_FUNDED_ACCOUNT);

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario_with_phase(
			schedule,
			|| {
				// The lite person signs the account up with a lite alias origin, which this mock
				// has no transaction extension for.
				assert_ok!(sign_up_with_lite_invite(NOT_FUNDED_ACCOUNT));
			},
			|| {
				let empty_full_report = vec![vec![].try_into().unwrap()].try_into().unwrap();
				assert_ok!(exec_participant_tx(
					NOT_FUNDED_ACCOUNT,
					0, // nonce
					Call::report { full_report: empty_full_report }
				));
			},
		);

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 40,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario_with_phase(
			schedule,
			|| {
				assert_ok!(exec_participant_tx(
					NOT_FUNDED_ACCOUNT,
					1, // nonce
					Call::sign_up_with_account {
						identifier_key: DEFAULT_IDENTIFIER_KEY,
						airdrops: None
					}
				));
			},
			|| {
				let empty_full_report = vec![vec![].try_into().unwrap()].try_into().unwrap();
				assert_ok!(exec_participant_tx(
					NOT_FUNDED_ACCOUNT,
					2, // nonce
					Call::report { full_report: empty_full_report }
				));
			},
		);

		// Offboard after the scenario
		assert_ok!(exec_participant_tx(
			NOT_FUNDED_ACCOUNT,
			3, // nonce
			Call::offboard {}
		));
	});
}

// Test that the sufficient reference is correctly removed when offboarded
#[test]
fn sufficient_scenario_1_offboarded() {
	new_test_ext().execute_with(|| {
		// Run a first game
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario_with_phase(
			schedule,
			/* sign up */
			|| {
				assert_ok!(sign_up_with_lite_invite(NOT_FUNDED_ACCOUNT));
			},
			/* report_ */
			|| {
				let empty_full_report = vec![vec![].try_into().unwrap()].try_into().unwrap();
				assert_ok!(exec_participant_tx(
					NOT_FUNDED_ACCOUNT,
					0, // participant nonce
					Call::report { full_report: empty_full_report }
				));
			},
		);

		// Account is sufficient
		assert_eq!(frame_system::Account::<Test>::get(NOT_FUNDED_ACCOUNT).sufficients, 1,);

		// At the end, we might offboard that user, if we want:
		assert_ok!(exec_participant_tx(NOT_FUNDED_ACCOUNT, 1, Call::offboard {}));

		// Account is no longer sufficient
		assert_eq!(frame_system::Account::<Test>::get(NOT_FUNDED_ACCOUNT).sufficients, 0,);
	});
}

// Test that the sufficient reference is correctly removed after kickout
#[test]
fn sufficient_scenario_2_archived() {
	new_test_ext().execute_with(|| {
		// Run a first game
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario_with_phase(
			schedule,
			/* sign up */
			|| {
				assert_ok!(sign_up_with_lite_invite(NOT_FUNDED_ACCOUNT));

				// Account is sufficient
				assert_eq!(frame_system::Account::<Test>::get(NOT_FUNDED_ACCOUNT).sufficients, 1);
			},
			/* report_ */
			|| {
				// Account is sufficient
				assert_eq!(frame_system::Account::<Test>::get(NOT_FUNDED_ACCOUNT).sufficients, 1);

				// No report
			},
		);

		// Account is no longer sufficient
		assert_eq!(frame_system::Account::<Test>::get(NOT_FUNDED_ACCOUNT).sufficients, 1);

		for _ in 0u32..<Test as crate::Config>::NonPlayingKickoutTime::get() {
			advance_process()
		}

		assert_ok!(Game::kickout(RuntimeOrigin::signed(ALICE), NOT_FUNDED_ACCOUNT));

		// Account is no longer sufficient
		assert_eq!(frame_system::Account::<Test>::get(NOT_FUNDED_ACCOUNT).sufficients, 0);
	});
}

// Sign-up must fail when there is conflict betwen existing statement accounts or player accounts
#[test]
fn sign_up_fails_if_statement_account_already_used() {
	// Case 1: An account tries to sign-up, but that AccountId is already used as the
	// *statement account* of a person.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// a person registers first, binding `BOB` as its statement account
		let alias_1 = [1u8; 32];
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias_1),
			DEFAULT_IDENTIFIER_KEY,
			BOB, // statement account
			StatementSignature(BOB),
			None,
		));

		// Now the same AccountId (`BOB`) tries to sign-up as an account player -> must fail
		assert_noop!(sign_up_with_lite_invite(BOB), Error::<Test>::StatementAccountAlreadyInUse);
	});

	// Case 2: A second person tries to reuse a statement account that another person has already
	// bound.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// First person binds `BOB`
		let alias_1 = [1u8; 32];
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias_1),
			DEFAULT_IDENTIFIER_KEY,
			BOB,
			StatementSignature(BOB),
			None,
		));

		// Second person, different alias, tries the *same* statement account -> must fail
		let alias_2 = [2u8; 32];
		assert_noop!(
			Game::sign_up_with_alias(
				runtime_origin_for_alias(&alias_2),
				DEFAULT_IDENTIFIER_KEY,
				BOB,
				StatementSignature(BOB),
				None,
			),
			Error::<Test>::StatementAccountAlreadyInUse
		);
	});

	// Case 3: A person tries to sign-up with a statement account that is already
	// an ordinary account-player.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// Account-based player (`BOB`) signs up first
		assert_ok!(sign_up_with_lite_invite(BOB));

		// Person now tries to use `BOB` as their statement account -> must fail
		let alias_1 = [3u8; 32];
		assert_noop!(
			Game::sign_up_with_alias(
				runtime_origin_for_alias(&alias_1),
				DEFAULT_IDENTIFIER_KEY,
				BOB,
				StatementSignature(BOB),
				None,
			),
			Error::<Test>::StatementAccountAlreadyInUse
		);
	});
}

// `GameIdx` must start at 0 and grow by 1.
#[test]
fn game_index_is_incremented_for_each_game() {
	new_test_ext().execute_with(|| {
		assert_eq!(GameIndex::<Test>::get(), 0);

		run_game_scenario(
			GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 1,
				max_group_size: 2,
				..Default::default()
			},
			&[AccountOrPerson::Account(ALICE)],
			|_player| {
				let empty_full_report: FullReport<Test> =
					vec![BoundedVec::default()].try_into().unwrap();
				Some(empty_full_report)
			},
		);

		assert_eq!(GameIndex::<Test>::get(), 1);

		run_game_scenario(
			GameSchedule::<u32, u128> {
				game_play_time: 20,
				rounds: 1,
				max_group_size: 2,
				..Default::default()
			},
			&[AccountOrPerson::Account(ALICE)],
			|_player| {
				let empty_full_report: FullReport<Test> =
					vec![BoundedVec::default()].try_into().unwrap();
				Some(empty_full_report)
			},
		);

		assert_eq!(GameIndex::<Test>::get(), 2);
	});
}

// statements for a statement account are cleared by offchain worker
// * when an alias switches to a new statement account.
// * when an alias player gets archived.
// * when an account-based player gets archived.
#[test]
fn statements_cleared() {
	// when an alias switches to a new statement account.
	new_test_ext().execute_with(|| {
		advance_process();

		let alias: [u8; 32] = [7; 32];
		let old_stmt = ed25519::Pair::generate_with_phrase(None).0;
		let new_stmt = ed25519::Pair::generate_with_phrase(None).0;

		// Game 1: bind alias -> old_stmt and complete the game
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			old_stmt.public().into(),
			StatementSignature(old_stmt.public().into()),
			None,
		));

		// Add statements signed by old_stmt and some by others
		let keep_stmt = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&new_stmt);
			s
		};
		let rm_stmt_1 = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&old_stmt);
			s
		};
		let rm_stmt_2 = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&old_stmt);
			s
		};
		mock_statement_store().add_stmt(keep_stmt.clone());
		mock_statement_store().add_stmt(rm_stmt_1.clone());
		mock_statement_store().add_stmt(rm_stmt_2.clone());

		// Drive Game 1 to completion
		let registration_ends = GameTimes::<Test>::registration_end(&schedule);
		crate::mock::MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(registration_ends as u64 + 1));
		advance_process(); // registration -> shuffle
		let game_play_time = GameTimes::<Test>::game_play_time(&schedule);
		crate::mock::MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(game_play_time as u64 + 1));
		advance_process(); // shuffle -> reporting
		let report_ends = GameTimes::<Test>::reporting_end(&schedule);
		crate::mock::MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(report_ends as u64 + 1));
		advance_process(); // reporting -> player process
		advance_process(); // step1 -> step2
		advance_process(); // step2 -> step3
		advance_process(); // step3 -> done
		advance_process(); // done -> next game

		// Game 2: rebind alias to new_stmt (emits StmtUsageRemoved(old_stmt))
		let schedule2 = GameSchedule::<u32, u128> {
			game_play_time: 40,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule2));
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			new_stmt.public().into(),
			StatementSignature(new_stmt.public().into()),
			None,
		));

		// Offchain worker should call remove_by(old_stmt)
		AllPalletsWithSystem::offchain_worker(System::block_number());

		assert_eq!(remaining_statements(), vec![keep_stmt]);
	});

	// when an alias player gets archived.
	new_test_ext().execute_with(|| {
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(1));
		// Ensure we start on a live block
		advance_process();

		// Alias and its initially bound statement account
		let alias: [u8; 32] = [11; 32];
		let stmt_pair = ed25519::Pair::generate_with_phrase(None).0; // will be removed
		let outsider_pair = ed25519::Pair::generate_with_phrase(None).0; // will be kept

		// Create a short game (1 round, single-member groups to keep it simple)
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// Bind alias -> stmt_pair (so any statements signed by stmt_pair belong to this alias)
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_pair.public().into(),
			StatementSignature(stmt_pair.public().into()),
			None,
		));

		// Add three statements into the mock store:
		// - two signed by `stmt_pair` (must be removed)
		// - one signed by an outsider (must remain)
		let keep_stmt = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&outsider_pair);
			s
		};
		let rm_stmt_1 = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&stmt_pair);
			s
		};
		let rm_stmt_2 = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&stmt_pair);
			s
		};
		mock_statement_store().add_stmt(keep_stmt.clone());
		mock_statement_store().add_stmt(rm_stmt_1.clone());
		mock_statement_store().add_stmt(rm_stmt_2.clone());

		// Fast-forward to after registration -> Reporting
		let registration_ends = GameTimes::<Test>::registration_end(&schedule);
		MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(registration_ends as u64 + 1));
		advance_process(); // registration -> shuffle
		advance_process(); // shuffle -> reporting

		// Do NOT report for the alias (absent) -> they are externally recognised, so archiving
		// triggers Move time past report_ends and run processing.
		let report_ends = GameTimes::<Test>::reporting_end(&schedule);
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(report_ends as u64 + 1));

		advance_process(); // reporting -> player process
		advance_process(); // player process (archives alias & emits StmtUsageRemoved)

		// Run the offchain worker in the SAME block that just processed players.
		AllPalletsWithSystem::offchain_worker(System::block_number());

		// Only the outsider-signed statement must remain.
		assert_eq!(remaining_statements(), vec![keep_stmt]);
	});

	// when an account-based player gets archived.
	new_test_ext().execute_with(|| {
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(1));
		// Ensure we start on a live block
		advance_process();

		// Pick an ed25519 key and use its PUBLIC as the AccountId32 so that
		// the `StmtUsageRemoved { who }` matches the ed25519 signer bytes.
		let acc_pair = ed25519::Pair::generate_with_phrase(None).0; // will be removed
		let account: AccountId32 = acc_pair.public().into();
		let outsider_pair = ed25519::Pair::generate_with_phrase(None).0; // will be kept

		// Create a short game (1 round, single-member groups to keep it simple)
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// Sign up as an account player.
		assert_ok!(sign_up_with_lite_invite(account.clone()));

		// Insert statements: two signed by the account's ed25519 key (to be removed),
		// one by an outsider (to be kept).
		let keep_stmt = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&outsider_pair);
			s
		};
		let rm_stmt_1 = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&acc_pair);
			s
		};
		let rm_stmt_2 = {
			let mut s = Statement::new();
			s.sign_ed25519_private(&acc_pair);
			s
		};
		mock_statement_store().add_stmt(keep_stmt.clone());
		mock_statement_store().add_stmt(rm_stmt_1.clone());
		mock_statement_store().add_stmt(rm_stmt_2.clone());

		// Fast-forward to Reporting
		let registration_ends = GameTimes::<Test>::registration_end(&schedule);
		MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(registration_ends as u64 + 1));
		advance_process(); // registration -> shuffle
		advance_process(); // shuffle -> reporting

		// Do NOT report for the account (absent) so it gets archived (score stays 0).
		let report_ends = GameTimes::<Test>::reporting_end(&schedule);
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(report_ends as u64 + 1));

		advance_process(); // reporting -> player process
		advance_process(); // player process (archives account & emits StmtUsageRemoved)

		// Run the offchain worker in the SAME block that processed players.
		AllPalletsWithSystem::offchain_worker(System::block_number());

		// Only the outsider-signed statement must remain.
		assert_eq!(remaining_statements(), vec![keep_stmt]);
	});
}

/// Read the statements currently held in the mock store.
fn remaining_statements() -> Vec<Statement> {
	mock_statement_store().statements()
}

/// Build a statement signed by `pair`, so `remove_by(pair.public())` matches it.
fn statement_signed_by(pair: &ed25519::Pair) -> Statement {
	let mut s = Statement::new();
	s.sign_ed25519_private(pair);
	s
}

// The offchain worker walks the block's events and, for every `StmtUsageRemoved { who }`, removes
// exactly the statements signed by `who` from the statement store, leaving all others untouched.
#[test]
fn offchain_worker_removes_statements_for_each_emitted_who() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let victim_a = ed25519::Pair::generate_with_phrase(None).0;
		let victim_b = ed25519::Pair::generate_with_phrase(None).0;
		let keeper = ed25519::Pair::generate_with_phrase(None).0;

		let keep_stmt = statement_signed_by(&keeper);
		mock_statement_store().add_stmt(statement_signed_by(&victim_a));
		mock_statement_store().add_stmt(statement_signed_by(&victim_b));
		mock_statement_store().add_stmt(keep_stmt.clone());

		// One event per removed account; the worker must honour every one of them.
		Game::deposit_event(Event::StmtUsageRemoved { who: victim_a.public().0 });
		Game::deposit_event(Event::StmtUsageRemoved { who: victim_b.public().0 });

		AllPalletsWithSystem::offchain_worker(System::block_number());

		// Both victims' statements are gone; the unrelated keeper statement survives.
		assert_eq!(remaining_statements(), vec![keep_stmt]);
	});
}

// The offchain worker must not remove anything when the block carries no `StmtUsageRemoved` event,
// even if other game events are present.
#[test]
fn offchain_worker_keeps_statements_without_removal_event() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let signer = ed25519::Pair::generate_with_phrase(None).0;
		let stmt = statement_signed_by(&signer);
		mock_statement_store().add_stmt(stmt.clone());

		// An unrelated event is present, but no `StmtUsageRemoved`, so nothing is removed.
		Game::deposit_event(Event::GameCancelled { game_index: 0, reason: CancelReason::Manager });

		AllPalletsWithSystem::offchain_worker(System::block_number());

		assert_eq!(remaining_statements(), vec![stmt]);
	});
}

fn acceptable(full_group_size: u32, player_count: u32) -> bool {
	GroupsSetting { full_group_size, player_count }.acceptable_player_count::<Test>()
}

// Every group holds at least `full_group_size - 1` players.
#[test]
fn acceptable_player_count_enforces_full_group_size_minus_one() {
	// One group of one player.
	assert!(!acceptable(3, 1));
	assert!(acceptable(3, 2));
	assert!(acceptable(3, 3));
	assert!(acceptable(3, 4));

	// One group of two players.
	assert!(!acceptable(4, 2));
	assert!(acceptable(4, 3));
	assert!(acceptable(4, 4));
	// Groups of three and two players.
	assert!(!acceptable(4, 5));
	assert!(acceptable(4, 6));

	// One group of three players.
	assert!(!acceptable(5, 3));
	assert!(acceptable(5, 4));
	assert!(acceptable(5, 5));
	// Groups of three and three players.
	assert!(!acceptable(5, 6));
	// Groups of four and three players.
	assert!(!acceptable(5, 7));
	// Groups of four and four players.
	assert!(acceptable(5, 8));
	assert!(acceptable(5, 9));
	assert!(acceptable(5, 10));
	// Groups of four, four and three players.
	assert!(!acceptable(5, 11));
	assert!(acceptable(5, 12));
	// Groups of four, four, four and four players.
	assert!(acceptable(5, 16));
}

// `acceptable_player_count` holds exactly when every dealt group has at least
// `full_group_size - 1` players. Size 1 covers games scheduled before `MinGroupSize` was raised.
#[test]
fn acceptable_player_count_matches_group_members() {
	for full_group_size in 0..=10 {
		for player_count in 0..=100 {
			let groups = GroupsSetting { full_group_size, player_count };
			let expected = player_count > 0 &&
				(0..groups.number_of_group()).all(|g| {
					groups.group_members(g).count() as u32 >= full_group_size.saturating_sub(1)
				});
			assert_eq!(
				acceptable(full_group_size, player_count),
				expected,
				"{full_group_size}, {player_count}"
			);
		}
	}
}

mod game_cancellation {
	use super::*;

	#[test]
	fn game_cancelled_due_to_player_count_too_low() {
		new_test_ext().execute_with(|| {
			// Two players form one group, which is below the minimum of three.
			// The game is initialised with an airdrop scheduled, so the cancellation should
			// also cancel the airdrop event via `T::Airdrop::cancel`.
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 4,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();

			// Game history is written when the game starts.
			assert_eq!(GameHistory::<Test>::get(game_index), Some(schedule.game_play_time));

			// Alice signs up for the game
			assert_ok!(sign_up_with_lite_invite(ALICE));

			// Person player (alias + statement account)
			let alias: Alias = [42u8; 32];
			let stmt_account = id_to_account(999);
			assert_ok!(Game::sign_up_with_alias(
				runtime_origin_for_alias(&alias),
				DEFAULT_IDENTIFIER_KEY,
				stmt_account.clone(),
				StatementSignature(stmt_account.clone()),
				None,
			));

			// Mappings must exist now.
			assert_eq!(StmtAccountToAlias::<Test>::iter().count(), 1);
			assert_eq!(AliasToStmtAccount::<Test>::iter().count(), 1);

			// Game should be in registration state
			assert!(crate::Game::<Test>::get().is_some());
			assert_eq!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Registration { next_player_index: 2 }
			);

			// Time for the registration elapses
			let registration_ends = GameTimes::<Test>::registration_end(&schedule);
			crate::mock::MOCK_UNIX_TIME
				.with(|t| *t.borrow_mut() = Duration::from_secs((registration_ends + 1) as u64));

			// Game should be in cancelling state
			advance_process();
			assert!(crate::Game::<Test>::get().is_some());
			assert!(matches!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Cancelling { .. }
			));
			System::assert_has_event(
				Event::GameCancelled { game_index, reason: CancelReason::TooFewPlayers }.into(),
			);

			// Game should be removed
			advance_process();
			assert!(crate::Game::<Test>::get().is_none());

			// Game history entry is removed when the game is cancelled.
			assert!(GameHistory::<Test>::get(game_index).is_none());

			// Cancellation routed the airdrop event into the airdrop pallet's clean-up pipeline
			// (or dropped it outright if still `Scheduled`).
			let event_id = Game::airdrop_event_id(game_index, 0);
			let event = indiv_pallet_airdrop::Events::<Test>::get(event_id);
			assert!(
				event.is_none() ||
					matches!(
						event.expect("checked").status,
						indiv_pallet_airdrop::types::Status::ClearingRegistrations { .. } |
							indiv_pallet_airdrop::types::Status::ClearingWinners { .. } |
							indiv_pallet_airdrop::types::Status::Finalizing { .. },
					),
			);

			// Participant score should be reset
			let score =
				indiv_pallet_score::Participants::<Test>::get(AccountOrPerson::Account(ALICE))
					.unwrap();
			assert_eq!(score.score, 0);
			assert_eq!(score.streak.absence(), 0);

			assert!(PlayerToIndex::<Test>::get(AccountOrPerson::Account(ALICE)).is_none());

			// Statement account mapping is no longer cleared on cancellation.
			assert_eq!(StmtAccountToAlias::<Test>::iter().count(), 1);
			assert_eq!(AliasToStmtAccount::<Test>::iter().count(), 1);
		});
	}
}

#[test]
fn offboard_allowed_when_game_in_registration_and_player_not_registered() {
	new_test_ext().execute_with(|| {
		// 1. Run a finished game so BOB ends up in `Players` with `registered = false`.
		let finished = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario(finished, &[AccountOrPerson::Account(BOB)], |_| {
			Some(vec![BoundedVec::<Report, _>::default()].try_into().unwrap())
		});

		// Sanity-check: BOB is stored but not registered.
		let bob_key = AccountOrPerson::Account(BOB);
		assert_eq!(
			Players::<Test>::get(&bob_key).map(|p| p.registration),
			Some(PlayerRegistration::NotRegistered),
			"BOB must exist in Players and not be registered"
		);

		// 2. Start a *new* game - still in Registration. ALICE signs up, BOB does *not*.
		let registering = GameSchedule::<u32, u128> {
			game_play_time: 50,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&registering));
		assert_ok!(sign_up_with_lite_invite(ALICE));

		// 2.a Off-boarding ALICE must fail (already registered).
		assert_noop!(
			Game::offboard(RuntimeOrigin::signed(ALICE)),
			Error::<Test>::CannotOffboardWhileRegisteredForGame,
		);

		// 2.b Off-boarding BOB must succeed (not registered in this game).
		assert_ok!(Game::offboard(RuntimeOrigin::signed(BOB)));
		assert!(
			!Players::<Test>::contains_key(&bob_key),
			"BOB should be removed from Players after successful offboard"
		);
		assert_eq!(
			indiv_pallet_score::Participants::<Test>::get(&bob_key),
			None,
			"BOB must also be removed from Score participants"
		);
	});
}

// Test that `PeopleVoteWeight` and `CandidateVoteWeight` are applied correctly
#[test]
fn candidate_and_people_vote_weights_applied() {
	new_test_ext().execute_with(|| {
		// Set value different from 1.
		PeopleVoteWeight::set(&3u8);
		CandidateVoteWeight::set(&2u8);

		// Make sure the mocked runtime is working as expected.
		assert_eq!(<<Test as Config>::PeopleVoteWeight as Get<u8>>::get(), 3u8);
		assert_eq!(<<Test as Config>::CandidateVoteWeight as Get<u8>>::get(), 2u8);

		// Players
		let alias_person: Alias = [10u8; 32]; // recognised "person"
		let alias_origin = runtime_origin_for_alias(&alias_person);
		let stmt_acc_person = id_to_account(10); // statement account for the person
		let candidate_account = id_to_account(20); // ordinary account (candidate)
		let target_account = id_to_account(30); // who will be judged

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 3, // put everyone in the same group
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// Person signs-up (instantly recognised)
		assert_ok!(Game::sign_up_with_alias(
			alias_origin.clone(),
			DEFAULT_IDENTIFIER_KEY,
			stmt_acc_person.clone(),
			StatementSignature(stmt_acc_person.clone()),
			None,
		));

		// Candidate & target sign-up normally
		assert_ok!(sign_up_with_lite_invite(candidate_account.clone()));
		assert_ok!(sign_up_with_lite_invite(target_account.clone()));

		advance_to_reporting_phase(&schedule);

		// Helper that builds a 1-round FullReport with the desired opinion on `target`.
		let build_report = |reporter: &AccountOrPerson<AccountId32>, target_is_person: bool| {
			let reporter_indices = PlayerToIndex::<Test>::get(reporter).unwrap();
			let reporter_idx = reporter_indices[0];

			let game = crate::Game::<Test>::get().unwrap();
			let player_count = match game.state {
				GameState::Reporting { player_count } => player_count,
				_ => unreachable!("must be Reporting"),
			};

			let groups = GroupsSetting { full_group_size: game.max_group_size, player_count };
			let group_idx = groups.group_index_from_player_index(reporter_idx);

			// Build the partial report in the deterministic `(round, player_index)` order.
			let mut partial: Vec<Report> = Vec::new();
			for member_idx in groups.group_members(group_idx) {
				if member_idx == reporter_idx {
					continue;
				}
				let member_player = IndexToPlayer::<Test>::get((0, member_idx)).unwrap();
				let about_target =
					member_player == AccountOrPerson::Account(target_account.clone());
				partial.push(if about_target {
					if target_is_person {
						Report::Person
					} else {
						Report::NotPerson
					}
				} else {
					// Opinion on the "other" member doesn't matter for this test.
					Report::Person
				});
			}

			vec![partial.try_into().unwrap()].try_into().unwrap()
		};

		// Recognised person votes **Person** for the target -> +3
		assert_ok!(Game::report(
			alias_origin.clone(),
			build_report(&AccountOrPerson::Person(alias_person), /* target_is_person */ true)
		));

		// Candidate votes **NotPerson** for the target -> +2
		assert_ok!(Game::report(
			RuntimeOrigin::signed(candidate_account.clone()),
			build_report(
				&AccountOrPerson::Account(candidate_account),
				/* target_is_person */ false
			)
		));

		// Inspect the accumulated tallies
		let info = Players::<Test>::get(AccountOrPerson::Account(target_account))
			.expect("target must exist");
		assert_eq!(info.yes_person, 3, "`yes_person` must equal PeopleVoteWeight (3)");
		assert_eq!(info.no_not_person, 2, "`no_not_person` must equal CandidateVoteWeight (2)");
	});
}

// The three recognised persons must be distributed one-per-group.
// Setup: 3 persons + 6 candidates, group-size 3, rounds 2.
#[test]
fn recognised_people_are_evenly_distributed() {
	new_test_ext().execute_with(|| {
		use crate::types::GroupsSetting;
		use std::collections::HashSet;

		// 1. Create the game (2 rounds, groups of 3)
		let sched = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 2,
			max_group_size: 3,
			..Default::default()
		};
		assert_ok!(Game::new_game(&sched));

		// 2. Sign-up: three recognised persons ...
		let aliases = [[1u8; 32], [2u8; 32], [3u8; 32]];
		for (i, alias) in aliases.iter().enumerate() {
			let stmt_acc = id_to_account(1_000 + i as u64);
			assert_ok!(Game::sign_up_with_alias(
				runtime_origin_for_alias(alias),
				DEFAULT_IDENTIFIER_KEY,
				stmt_acc.clone(),
				StatementSignature(stmt_acc),
				None,
			));
		}

		// ... plus six ordinary candidate accounts.
		for i in 0..6 {
			let acc = id_to_account(2_000 + i);
			assert_ok!(sign_up_with_lite_invite(acc));
		}

		// 3. Fast-forward to *after* registration so that the shuffle phase completes.
		let reg_end = GameTimes::<Test>::registration_end(&sched);
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((reg_end + 1) as u64));

		// Advance blocks until the game reaches Reporting.
		loop {
			advance_process(); // run on-poll / on-idle once
			if let Some(g) = crate::Game::<Test>::get() {
				if matches!(g.state, GameState::Reporting { .. }) {
					break;
				}
			} else {
				panic!("game vanished before Reporting phase");
			}
		}

		// 4. Build the GroupsSetting helper
		let (player_cnt, full_group_size) = {
			let game = crate::Game::<Test>::get().unwrap();
			let player_count = match game.state {
				GameState::Reporting { player_count } => player_count,
				_ => unreachable!("must be Reporting"),
			};
			(player_count, game.max_group_size)
		};
		let groups = GroupsSetting { full_group_size, player_count: player_cnt };
		assert_eq!(groups.number_of_group(), 3, "should be exactly 3 groups for 9 players");

		// 5. For each round ensure the 3 aliases occupy three distinct group indices {0,1,2}.
		for round in 0..sched.rounds {
			let mut grp_set: HashSet<u32> = HashSet::new();

			for alias in aliases {
				let indices = PlayerToIndex::<Test>::get(AccountOrPerson::Person(alias))
					.expect("alias must have indices");
				let idx = indices[round as usize];
				grp_set.insert(groups.group_index_from_player_index(idx));
			}

			assert_eq!(
				grp_set,
				HashSet::from([0, 1, 2]),
				"round {round}: recognised players not spread one-per-group"
			);
		}
	});
}

mod one_group_scenario {
	use super::*;

	fn build_good_report(size: u32) -> FullReport<Test> {
		use crate::Report;
		use frame_support::BoundedVec;

		let per_round = size as usize;
		let partial_vec = vec![Report::Person; per_round];
		let partial_bv: BoundedVec<Report, <Test as Config>::MaxGroupSize> =
			partial_vec.try_into().expect("fits into max group size");

		// Exactly 3 identical rounds
		let full = vec![partial_bv.clone(), partial_bv.clone(), partial_bv.clone()];
		full.try_into().expect("3 rounds <= MaxRounds")
	}

	// max_group_size = 6 and player_count = 5
	#[test]
	fn group6_players5_everybody_attends() {
		new_test_ext().execute_with(|| {
			let players: Vec<AccountOrPerson<AccountId32>> =
				(0u64..5).map(|i| AccountOrPerson::Account(id_to_account(i))).collect();

			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 3,
				max_group_size: 6,
				..Default::default()
			};

			run_game_scenario(schedule, &players, |_| Some(build_good_report(4)));

			// Everyone must have a strictly-positive score afterwards
			for p in &players {
				let score = indiv_pallet_score::Participants::<Test>::get(p)
					.expect("participant must exist")
					.score;
				assert!(score > 0, "everybody should be considered 'attended'");
			}
		});
	}

	// max_group_size = 6 and player_count = 6
	#[test]
	fn group6_players6_everybody_attends() {
		new_test_ext().execute_with(|| {
			let players: Vec<AccountOrPerson<AccountId32>> =
				(0..6).map(|i| AccountOrPerson::Account(id_to_account(i))).collect();

			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 20,
				rounds: 3,
				max_group_size: 6,
				..Default::default()
			};

			run_game_scenario(schedule, &players, |_| Some(build_good_report(5)));

			for p in &players {
				let score = indiv_pallet_score::Participants::<Test>::get(p)
					.expect("participant must exist")
					.score;
				assert!(score > 0, "everybody should be considered 'attended'");
			}
		});
	}

	#[test]
	fn groups_5_6_scenario() {
		use crate::types::GroupsSetting;

		let gs = GroupsSetting { full_group_size: 6, player_count: 5 };
		assert_eq!(gs.number_of_group(), 1);

		for idx in 0..5 {
			assert_eq!(gs.group_index_from_player_index(idx), 0);
		}

		assert_eq!(gs.group_members(0).collect::<Vec<_>>(), vec![0, 1, 2, 3, 4]);
	}

	#[test]
	fn groups_6_6_scenario() {
		use crate::types::GroupsSetting;

		let gs = GroupsSetting { full_group_size: 6, player_count: 6 };
		assert_eq!(gs.number_of_group(), 1);

		for idx in 0..6 {
			assert_eq!(gs.group_index_from_player_index(idx), 0);
		}

		assert_eq!(gs.group_members(0).collect::<Vec<_>>(), vec![0, 1, 2, 3, 4, 5]);
	}
}

#[test]
fn reach_lose_and_regain_personhood() {
	new_test_ext().execute_with(|| {
		use frame_support::BoundedVec;

		// Create the people collection first
		assert_ok!(Members::create_collection(
			0,
			PEOPLE_MEMBER_IDENTIFIER,
			1,
			RingMode::Flexible,
			RingExponent::R2e9,
			None,
		));

		let alice = AccountOrPerson::Account(ALICE);

		let mut schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		let attend_report: FullReport<Test> = vec![BoundedVec::default()].try_into().unwrap();

		// 1) Reach personhood: run games where ALICE attends until personhood is true.
		let mut safety = 0;
		while !Score::reached_personhood(&alice) {
			run_game_scenario(schedule.clone(), slice::from_ref(&alice), |_p| {
				Some(attend_report.clone()) // attend
			});
			schedule.game_play_time += 10; // ensure times don't overlap
			safety += 1;
			assert!(safety < 200, "took too many games to reach personhood");
		}
		assert!(Score::reached_personhood(&alice), "must have reached personhood");

		let (key_for_person, sk) = mock_key(1234);
		let proof = {
			let mut m = b"pop register using".to_vec();
			m.extend_from_slice(&ALICE.encode()[..]);
			Mock::sign(&sk, &m[..]).unwrap()
		};
		assert_ok!(Score::register(RuntimeOrigin::signed(ALICE), Some((key_for_person, proof))));

		// 2) Lose personhood: run games where ALICE signs up but does NOT report (absent) until
		//    personhood becomes false.
		let mut safety2 = 0;
		while Score::reached_personhood(&alice) {
			run_game_scenario(schedule.clone(), slice::from_ref(&alice), |_p| {
				None // absent (no report)
			});
			schedule.game_play_time += 10;
			safety2 += 1;
			assert!(safety2 < 200, "took too many games to lose personhood");
		}
		assert!(!Score::reached_personhood(&alice), "personhood should have been lost");

		// 3) Regain personhood: attend again until personhood becomes true.
		let mut safety3 = 0;
		while !Score::reached_personhood(&alice) {
			run_game_scenario(schedule.clone(), slice::from_ref(&alice), |_p| {
				Some(attend_report.clone()) // attend
			});
			schedule.game_play_time += 10;
			safety3 += 1;
			assert!(safety3 < 200, "took too many games to regain personhood");
		}
		assert!(Score::reached_personhood(&alice), "must have regained personhood");
		assert_ok!(Score::register(RuntimeOrigin::signed(ALICE), None));
	});
}

#[test]
fn offboard_suspends_recognized_player() {
	new_test_ext().execute_with(|| {
		// Create the people collection first
		assert_ok!(Members::create_collection(
			0,
			PEOPLE_MEMBER_IDENTIFIER,
			1,
			RingMode::Flexible,
			RingExponent::R2e9,
			None,
		));

		let alice = AccountOrPerson::Account(ALICE);

		let mut schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		let attend_report: FullReport<Test> = vec![BoundedVec::default()].try_into().unwrap();

		// Reach personhood and register, so ALICE is `Recognized`.
		let mut safety = 0;
		while !Score::reached_personhood(&alice) {
			run_game_scenario(schedule.clone(), slice::from_ref(&alice), |_p| {
				Some(attend_report.clone()) // attend
			});
			schedule.game_play_time += 10; // ensure times don't overlap
			safety += 1;
			assert!(safety < 200, "took too many games to reach personhood");
		}
		let (key, sk) = mock_key(1234);
		let proof = {
			let mut m = b"pop register using".to_vec();
			m.extend_from_slice(&ALICE.encode()[..]);
			Mock::sign(&sk, &m[..]).unwrap()
		};
		assert_ok!(Score::register(RuntimeOrigin::signed(ALICE), Some((key, proof))));

		// Offboard while no game is ongoing.
		assert_ok!(Game::offboard(RuntimeOrigin::signed(ALICE)));

		assert!(!indiv_pallet_score::Participants::<Test>::contains_key(&alice));
		// The offboard suspended the personhood: the member key is suspended in the people
		// ring.
		assert_eq!(
			indiv_pallet_members::Members::<Test>::get(PEOPLE_MEMBER_IDENTIFIER, key),
			Some(RingPosition::Suspended)
		);
		// The mutation session opened by the offboard is closed again.
		assert!(
			indiv_pallet_members::RingsState::<Test>::get(PEOPLE_MEMBER_IDENTIFIER).append_only()
		);
	});
}

#[test]
fn kickout_suspends_recognized_player() {
	new_test_ext().execute_with(|| {
		// Create the people collection first
		assert_ok!(Members::create_collection(
			0,
			PEOPLE_MEMBER_IDENTIFIER,
			1,
			RingMode::Flexible,
			RingExponent::R2e9,
			None,
		));

		let player = AccountOrPerson::Account(ALICE);

		// An archived kickable player whose recognition is `Recognized`, backed by a real
		// person.
		assert_ok!(indiv_pallet_score::Pallet::<Test>::onboard_for_recognition(&ALICE));
		let id = People::reserve_new_id();
		let (key, _sk) = mock_key(1234);
		assert_ok!(People::recognize_personhood(id, Some(key)));
		indiv_pallet_score::Participants::<Test>::mutate(&player, |p| {
			p.as_mut().unwrap().recognition =
				indiv_pallet_score::Recognition::Recognized { id, newly_recognized: false };
		});
		ArchivedPlayers::<Test>::insert(
			&player,
			ArchivedPlayer::Kickable { archived_since: 0, first_game: 0 },
		);

		let kickout_time: u64 = <Test as Config>::NonPlayingKickoutTime::get();
		System::set_block_number(kickout_time + 1);

		assert_ok!(Game::kickout(RuntimeOrigin::signed(EVE), ALICE));

		assert!(!indiv_pallet_score::Participants::<Test>::contains_key(&player));
		// The kickout suspended the personhood: the member key is suspended in the people
		// ring.
		assert_eq!(
			indiv_pallet_members::Members::<Test>::get(PEOPLE_MEMBER_IDENTIFIER, key),
			Some(RingPosition::Suspended)
		);
		// The mutation session opened by the kickout is closed again.
		assert!(
			indiv_pallet_members::RingsState::<Test>::get(PEOPLE_MEMBER_IDENTIFIER).append_only()
		);
	});
}

#[test]
fn offboard_fails_when_suspension_fails() {
	new_test_ext().execute_with(|| {
		let alice = AccountOrPerson::Account(ALICE);

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario(schedule, slice::from_ref(&alice), |_player| {
			Some(vec![BoundedVec::default(), BoundedVec::default()].try_into().unwrap())
		});

		// Make ALICE `Recognized` with a personal id that does not belong to any person, so
		// the suspension on offboard fails.
		indiv_pallet_score::Participants::<Test>::mutate(&alice, |p| {
			p.as_mut().unwrap().recognition =
				indiv_pallet_score::Recognition::Recognized { id: 404, newly_recognized: false };
		});

		let err = Game::offboard(RuntimeOrigin::signed(ALICE)).unwrap_err();
		assert_eq!(err.error, indiv_pallet_people::Error::<Test>::NotPerson.into());
	});
}

#[test]
fn kickout_fails_when_suspension_fails() {
	new_test_ext().execute_with(|| {
		let player = AccountOrPerson::Account(ALICE);

		// An archived kickable player who is `Recognized` with a personal id that does not
		// belong to any person, so the suspension on kickout fails.
		assert_ok!(indiv_pallet_score::Pallet::<Test>::onboard_for_recognition(&ALICE));
		indiv_pallet_score::Participants::<Test>::mutate(&player, |p| {
			p.as_mut().unwrap().recognition =
				indiv_pallet_score::Recognition::Recognized { id: 404, newly_recognized: false };
		});
		ArchivedPlayers::<Test>::insert(
			&player,
			ArchivedPlayer::Kickable { archived_since: 0, first_game: 0 },
		);

		let kickout_time: u64 = <Test as Config>::NonPlayingKickoutTime::get();
		System::set_block_number(kickout_time + 1);

		let err = Game::kickout(RuntimeOrigin::signed(EVE), ALICE).unwrap_err();
		assert_eq!(err.error, indiv_pallet_people::Error::<Test>::NotPerson.into());
	});
}

#[test]
fn game_cancelled_due_to_shuffle_deadline_missed() {
	new_test_ext().execute_with(|| {
		// Set up a game that *would* be acceptable to shuffle (2 players; max_group_size = 3).
		// With max_group_size = 3, GroupsSetting::acceptable_player_count() is true for 2 players.
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 2,
			max_group_size: 3,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// Register one account player and one person (alias + statement account).
		assert_ok!(sign_up_with_lite_invite(ALICE));
		let alias: Alias = [77u8; 32];
		let stmt_account = id_to_account(777);
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_account.clone(),
			StatementSignature(stmt_account),
			None,
		));

		// Sanity: we are in registration with two registered players.
		assert!(crate::Game::<Test>::get().is_some());
		assert_eq!(
			crate::Game::<Test>::get().unwrap().state,
			GameState::Registration { next_player_index: 2 }
		);

		// Move time to exactly registration_end + 1 (which equals shuffle_deadline).
		let reg_end = GameTimes::<Test>::registration_end(&schedule);
		let shuffle_deadline = GameTimes::<Test>::shuffle_deadline(&schedule);
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((reg_end + 1) as u64));

		// One step: Registration -> Shuffle (no shuffle work yet).
		advance_process();
		assert!(crate::Game::<Test>::get().is_some());
		assert_eq!(
			crate::Game::<Test>::get().unwrap().state,
			GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } }
		);

		// Push time beyond shuffle_deadline so shuffles() cancels immediately.
		MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs((shuffle_deadline + 1) as u64));
		advance_process();
		assert!(crate::Game::<Test>::get().is_some());
		assert!(matches!(crate::Game::<Test>::get().unwrap().state, GameState::Cancelling { .. }));
		// The event names the missed deadline, so an operator can tell this cancellation from one
		// over too few players.
		System::assert_has_event(
			Event::GameCancelled {
				game_index: GameIndex::<Test>::get(),
				reason: CancelReason::ShuffleDeadlineMissed,
			}
			.into(),
		);

		// Let the Cancelling phase do its cleanup in the next block.
		advance_process();
		assert!(crate::Game::<Test>::get().is_none());

		// Participant (ALICE) remains in score with zero score and no absence recorded.
		let score =
			indiv_pallet_score::Participants::<Test>::get(AccountOrPerson::Account(ALICE)).unwrap();
		assert_eq!(score.score, 0);
		assert_eq!(score.streak.absence(), 0);

		// No PlayerToIndex mappings should remain.
		assert!(PlayerToIndex::<Test>::get(AccountOrPerson::Account(ALICE)).is_none());

		// The corresponding GameHistory entry was removed.
		let current_index = GameIndex::<Test>::get(); // == 1 in a fresh test ext
		assert_eq!(GameHistory::<Test>::get(current_index), None);
	});
}

#[test]
fn credibility_flow_invited_to_recognized_in_score_to_archived() {
	new_test_ext().execute_with(|| {
		// 1 active member yields a personhood threshold of 1.
		indiv_pallet_members::ActiveMembers::<Test>::insert(PEOPLE_MEMBER_IDENTIFIER, 1);

		// A lite person invites `invited`.
		let invited = AccountId32::new(*b"ivtd____________________________");
		let invited_key = AccountOrPerson::Account(invited.clone());

		// ─────────────────────────────────────────────────────────────────────────────
		// Game #1 (invited -> recognized in SCORE): a single attendance flips personhood.
		// ─────────────────────────────────────────────────────────────────────────────
		let g1 = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario_with_phase(
			g1,
			|| {
				assert_ok!(sign_up_with_lite_invite(invited.clone()));
			},
			|| {
				let empty = vec![BoundedVec::<Report, <Test as Config>::MaxGroupSize>::default()]
					.try_into()
					.unwrap();
				assert_ok!(Game::report(RuntimeOrigin::signed(invited.clone()), empty));
			},
		);

		// SCORE-level recognition happened…
		assert!(Score::reached_personhood(&invited_key));

		// …but pallet credibility (by design today) stays Invited.
		let cred_now = Players::<Test>::get(&invited_key)
			.expect("player should be present")
			.credibility;
		assert!(matches!(cred_now, PlayerCredibility::Invited));

		// ─────────────────────────────────────────────────────────────────────────────
		// Games #2+ (to archive): be absent until SCORE hits 0.
		// ─────────────────────────────────────────────────────────────────────────────
		let mut when = 20u32;
		while let Some(part) = indiv_pallet_score::Participants::<Test>::get(&invited_key) {
			if part.score == 0 {
				break;
			}
			let g = GameSchedule::<u32, u128> {
				game_play_time: when,
				rounds: 1,
				max_group_size: 2,
				..Default::default()
			};
			run_game_scenario_with_phase(
				g,
				|| {
					// Not archived yet -> the account signs up with `sign_up_with_account`.
					assert_ok!(Game::sign_up_with_account(
						RuntimeOrigin::signed(invited.clone()),
						DEFAULT_IDENTIFIER_KEY,
						None,
					));
				},
				|| {
					// No report => absent
				},
			);
			when += 10;
		}

		// Archived as Kickable (not externally recognized).
		let archived = ArchivedPlayers::<Test>::get(&invited_key).expect("must be archived");
		assert!(matches!(archived, ArchivedPlayer::Kickable { .. }));
		assert!(!Players::<Test>::contains_key(&invited_key));
	});
}

#[test]
fn vote_weight_tracks_current_recognition_and_drops_when_lost() {
	new_test_ext().execute_with(|| {
		// Make the two weights obviously different.
		PeopleVoteWeight::set(&5u8);
		CandidateVoteWeight::set(&2u8);

		// Reporter is an ordinary account. We'll reuse it through all scenarios.
		let reporter_acc = ALICE;
		let reporter = AccountOrPerson::Account(reporter_acc.clone());

		// Three distinct targets—one per scenario (to avoid state coupling).
		let target1 = id_to_account(2_001);
		let target2 = id_to_account(2_002);
		let target3 = id_to_account(2_003);

		// Small helper: start a 1-round, 2-per-group game, have `reporter_acc` report
		// "Person" on `target_acc`, and assert that the `yes_person` tally equals `expected_w`.
		let assert_vote_weight =
			|game_time: u32, reporter_acc: AccountId32, target_acc: AccountId32, expected_w: u8| {
				let schedule = GameSchedule::<u32, u128> {
					game_play_time: game_time,
					rounds: 1,
					max_group_size: 2, // reporter and target in the same group
					..Default::default()
				};

				// New game + sign-ups.
				assert_ok!(Game::new_game(&schedule));
				assert_ok!(sign_up_account(reporter_acc.clone()));
				assert_ok!(sign_up_with_lite_invite(target_acc.clone()));

				advance_to_reporting_phase(&schedule);

				// Reporter submits a single opinion (there's exactly one peer in the group).
				let partial: BoundedVec<Report, <Test as Config>::MaxGroupSize> =
					vec![Report::Person].try_into().unwrap();
				let full: FullReport<Test> = vec![partial].try_into().unwrap();
				assert_ok!(Game::report(RuntimeOrigin::signed(reporter_acc.clone()), full));

				// Check immediate tallies (before PlayerProcess resets them).
				let info = Players::<Test>::get(AccountOrPerson::Account(target_acc.clone()))
					.expect("target must be registered");
				assert_eq!(
					info.yes_person, expected_w,
					"reporter should contribute exactly the expected vote weight"
				);

				// Finish the game so we can start another one.
				let rep_end = GameTimes::<Test>::reporting_end(&schedule);
				MOCK_UNIX_TIME
					.with(|t| *t.borrow_mut() = Duration::from_secs((rep_end + 1) as u64));
				advance_process(); // reporting -> player process
				advance_process(); // step1 -> step2
				advance_process(); // step2 -> step3
				advance_process(); // step3 -> done
			};

		// ─────────────────────────────────────────────────────────────────────────────
		// Scenario 1: NOT recognized => candidate weight.
		// ─────────────────────────────────────────────────────────────────────────────
		assert!(
			!Score::reached_personhood(&reporter),
			"fresh reporter must not be recognized at start"
		);
		assert_vote_weight(
			/* game_time */ 10,
			reporter_acc.clone(),
			target1,
			<Test as Config>::CandidateVoteWeight::get(),
		);

		// ─────────────────────────────────────────────────────────────────────────────
		// Build the reporter UP to recognition (personhood).
		// We just run small one-player games where the reporter attends (empty report).
		// ─────────────────────────────────────────────────────────────────────────────
		let mut t = 100;
		let mut sched = GameSchedule::<u32, u128> {
			game_play_time: t,
			rounds: 1,
			max_group_size: 2, // single-player "group" => empty report is valid attendance
			..Default::default()
		};
		let empty_full_report: FullReport<Test> =
			vec![BoundedVec::<Report, <Test as Config>::MaxGroupSize>::default()]
				.try_into()
				.unwrap();

		// One "attend" to initialize, then loop until personhood is reached.
		run_game_scenario(sched.clone(), slice::from_ref(&reporter), |_p| {
			Some(empty_full_report.clone())
		});
		t += 10;
		while !Score::reached_personhood(&reporter) {
			sched.game_play_time = t;
			run_game_scenario(sched.clone(), slice::from_ref(&reporter), |_p| {
				Some(empty_full_report.clone())
			});
			t += 10;
		}
		assert!(Score::reached_personhood(&reporter), "reporter should be recognized now");

		// ─────────────────────────────────────────────────────────────────────────────
		// Scenario 2: recognized => people weight.
		// ─────────────────────────────────────────────────────────────────────────────
		assert_vote_weight(
			/* game_time */ 1_000,
			reporter_acc.clone(),
			target2,
			<Test as Config>::PeopleVoteWeight::get(),
		);

		// ─────────────────────────────────────────────────────────────────────────────
		// Register the reporter as a person so that absence triggers suspension
		// (reached_personhood only resets via the grace-period suspension path,
		// which requires Recognized status).
		// ─────────────────────────────────────────────────────────────────────────────
		{
			assert_ok!(Members::create_collection(
				0,
				PEOPLE_MEMBER_IDENTIFIER,
				1,
				RingMode::Flexible,
				RingExponent::R2e9,
				None,
			));
			let (key, sk) = mock_key(42);
			let proof = {
				let mut msg = b"pop register using".to_vec();
				msg.extend_from_slice(&reporter_acc.encode()[..]);
				Mock::sign(&sk, &msg[..]).unwrap()
			};
			assert_ok!(Score::register(
				RuntimeOrigin::signed(reporter_acc.clone()),
				Some((key, proof))
			));
		}

		// ─────────────────────────────────────────────────────────────────────────────
		// Push the reporter BELOW recognition via suspension.
		// With 100k active members the absence grace ratio is (1, 6), so two
		// consecutive absences are needed to exceed the allowance and suspend.
		// ─────────────────────────────────────────────────────────────────────────────
		let down1 = GameSchedule::<u32, u128> {
			game_play_time: 1_100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario(down1, slice::from_ref(&reporter), |_p| None); // 1st absence
		let down2 = GameSchedule::<u32, u128> {
			game_play_time: 1_110,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario(down2, slice::from_ref(&reporter), |_p| None); // 2nd absence → suspended
		assert!(
			!Score::reached_personhood(&reporter),
			"reporter should have lost personhood after suspension"
		);
		let part = indiv_pallet_score::Participants::<Test>::get(&reporter).unwrap();
		assert!(part.score > 0);

		// ─────────────────────────────────────────────────────────────────────────────
		// Scenario 3: once recognition is lost (but not archived) => candidate weight.
		// ─────────────────────────────────────────────────────────────────────────────
		assert_vote_weight(
			/* game_time */ 2_000,
			reporter_acc,
			target3,
			<Test as Config>::CandidateVoteWeight::get(),
		);
	});
}

/// Test that statement allowance is correctly managed for account-based players:
/// - Allowance increases when a player signs up for a game
/// - Allowance decreases when a player gets archived
/// - Allowance is NOT decreased between consecutive games if the player is still active
#[test]
fn statement_allowance_for_account_players() {
	use sp_statement_store::{get_allowance, StatementAllowance};

	new_test_ext().execute_with(|| {
		let player1 = AccountOrPerson::Account(ALICE);
		let player2 = AccountOrPerson::Account(BOB);
		let expected_allowance: StatementAllowance = PlayerStatementLimit::get();
		let zero_allowance = StatementAllowance::default();

		// Initial allowance should be zero for both players
		assert_eq!(get_allowance(ALICE), zero_allowance);
		assert_eq!(get_allowance(BOB), zero_allowance);

		// ─────────────────────────────────────────────────────────────────────────────
		// Game 1: Both players sign up
		// ─────────────────────────────────────────────────────────────────────────────
		let schedule1 = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		assert_ok!(Game::new_game(&schedule1));

		// Player 1 (ALICE) signs up - allowance should increase
		assert_ok!(sign_up_with_lite_invite(ALICE));
		assert_eq!(get_allowance(ALICE), expected_allowance);

		// Player 2 (BOB) signs up - allowance should increase
		assert_ok!(sign_up_with_lite_invite(BOB));
		assert_eq!(get_allowance(BOB), expected_allowance);

		advance_to_reporting_phase(&schedule1);

		// ALICE does NOT report (will be absent)
		// BOB reports (will attend)
		let partial: BoundedVec<Report, <Test as Config>::MaxGroupSize> =
			vec![Report::Person].try_into().unwrap();
		let full: FullReport<Test> = vec![partial].try_into().unwrap();
		assert_ok!(Game::report(RuntimeOrigin::signed(BOB), full));

		// Finish game 1
		let report_ends = GameTimes::<Test>::reporting_end(&schedule1);
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((report_ends + 1) as u64));
		advance_process(); // reporting -> player process
		advance_process(); // step1 -> step2
		advance_process(); // step2 -> step3
		advance_process(); // step3 -> done

		// After game 1:
		// - ALICE was absent (no report), should have score 0 and be archived
		// - BOB attended, should still be active
		assert!(
			ArchivedPlayers::<Test>::contains_key(&player1),
			"ALICE should be archived after being absent"
		);
		assert!(
			!ArchivedPlayers::<Test>::contains_key(&player2),
			"BOB should NOT be archived after attending"
		);

		// ALICE's allowance should be cleared (archived player has allowance removed)
		assert_eq!(
			get_allowance(ALICE),
			zero_allowance,
			"ALICE allowance should be 0 after being archived"
		);

		// BOB's allowance should still be set (still active player)
		assert_eq!(
			get_allowance(BOB),
			expected_allowance,
			"BOB allowance should remain after game 1"
		);

		// ─────────────────────────────────────────────────────────────────────────────
		// Game 2: BOB participates again (allowance should NOT change between games)
		// ─────────────────────────────────────────────────────────────────────────────
		let schedule2 = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		assert_ok!(Game::new_game(&schedule2));

		// BOB signs up for game 2 - allowance should NOT increase (already has allowance)
		assert_ok!(Game::sign_up_with_account(
			RuntimeOrigin::signed(BOB),
			DEFAULT_IDENTIFIER_KEY,
			None
		));
		assert_eq!(
			get_allowance(BOB),
			expected_allowance,
			"BOB allowance should not double after signing up for game 2"
		);

		advance_to_reporting_phase(&schedule2);

		// BOB does NOT report this time (will be absent and eventually archived)
		// Finish game 2
		let report_ends2 = GameTimes::<Test>::reporting_end(&schedule2);
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((report_ends2 + 1) as u64));
		advance_process(); // reporting -> player process
		advance_process(); // step1 -> step2
		advance_process(); // step2 -> step3
		advance_process(); // step3 -> done

		// ─────────────────────────────────────────────────────────────────────────────
		// Continue with more games until BOB is archived (score reaches 0)
		// ─────────────────────────────────────────────────────────────────────────────
		let mut game_time = 40u32;
		while !ArchivedPlayers::<Test>::contains_key(&player2) {
			// Check allowance is still set while player is active
			assert_eq!(
				get_allowance(BOB),
				expected_allowance,
				"BOB allowance should remain while not archived"
			);

			let schedule = GameSchedule::<u32, u128> {
				game_play_time: game_time,
				rounds: 1,
				max_group_size: 2,
				..Default::default()
			};

			run_game_scenario(schedule, slice::from_ref(&player2), |_| None); // absent
			game_time += 15;
		}

		// After BOB is archived, allowance should be cleared
		assert!(ArchivedPlayers::<Test>::contains_key(&player2), "BOB should now be archived");
		assert_eq!(
			get_allowance(BOB),
			zero_allowance,
			"BOB allowance should be 0 after being archived"
		);
	});
}

/// Test that statement allowance is correctly managed for alias-based players:
/// - Allowance increases on first sign-up with a statement account
/// - Allowance transfers when the alias switches statement accounts
/// - Allowance decreases when the alias is archived
#[test]
fn statement_allowance_for_alias_players() {
	use sp_statement_store::{get_allowance, StatementAllowance};

	new_test_ext().execute_with(|| {
		let alias = id_to_alias(101);
		let player = AccountOrPerson::Person(alias);
		let stmt_account_1 = id_to_account(201);
		let stmt_account_2 = id_to_account(202);
		let expected_allowance: StatementAllowance = PlayerStatementLimit::get();
		let zero_allowance = StatementAllowance::default();
		let empty_report: FullReport<Test> =
			vec![BoundedVec::<Report, <Test as Config>::MaxGroupSize>::default()]
				.try_into()
				.unwrap();

		let finish_game = |schedule: &GameSchedule<u32, u128>| {
			let report_ends = GameTimes::<Test>::reporting_end(schedule);
			MOCK_UNIX_TIME
				.with(|t| *t.borrow_mut() = Duration::from_secs((report_ends + 1) as u64));
			advance_process(); // reporting -> player process
			advance_process(); // step1 -> step2
			advance_process(); // step2 -> step3
			advance_process(); // step3 -> done
		};

		// Initial allowance should be zero for both statement accounts.
		assert_eq!(get_allowance(&stmt_account_1), zero_allowance);
		assert_eq!(get_allowance(&stmt_account_2), zero_allowance);

		// ─────────────────────────────────────────────────────────────────────────────
		// Game 1: alias signs up with statement account 1, allowance increases.
		// ─────────────────────────────────────────────────────────────────────────────
		let schedule1 = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		assert_ok!(Game::new_game(&schedule1));
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_account_1.clone(),
			StatementSignature(stmt_account_1.clone()),
			None,
		));
		assert_eq!(get_allowance(&stmt_account_1), expected_allowance);
		assert_eq!(get_allowance(&stmt_account_2), zero_allowance);

		advance_to_reporting_phase(&schedule1);
		assert_ok!(Game::report(runtime_origin_for_alias(&alias), empty_report.clone()));
		finish_game(&schedule1);

		assert!(!ArchivedPlayers::<Test>::contains_key(&player));
		assert_eq!(get_allowance(&stmt_account_1), expected_allowance);

		// ─────────────────────────────────────────────────────────────────────────────
		// Game 2: alias signs up again with the same statement account, allowance unchanged.
		// ─────────────────────────────────────────────────────────────────────────────
		let schedule2 = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		assert_ok!(Game::new_game(&schedule2));
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_account_1.clone(),
			StatementSignature(stmt_account_1.clone()),
			None,
		));
		assert_eq!(get_allowance(&stmt_account_1), expected_allowance);

		advance_to_reporting_phase(&schedule2);
		assert_ok!(Game::report(runtime_origin_for_alias(&alias), empty_report.clone()));
		finish_game(&schedule2);

		assert!(!ArchivedPlayers::<Test>::contains_key(&player));
		assert_eq!(get_allowance(&stmt_account_1), expected_allowance);

		// ─────────────────────────────────────────────────────────────────────────────
		// Game 3: alias switches statement account, allowance transfers.
		// ─────────────────────────────────────────────────────────────────────────────
		let schedule3 = GameSchedule::<u32, u128> {
			game_play_time: 40,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		assert_ok!(Game::new_game(&schedule3));
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_account_2.clone(),
			StatementSignature(stmt_account_2.clone()),
			None,
		));
		assert_eq!(get_allowance(&stmt_account_1), zero_allowance);
		assert_eq!(get_allowance(&stmt_account_2), expected_allowance);

		advance_to_reporting_phase(&schedule3);
		assert_ok!(Game::report(runtime_origin_for_alias(&alias), empty_report.clone()));
		finish_game(&schedule3);

		assert!(!ArchivedPlayers::<Test>::contains_key(&player));
		assert_eq!(get_allowance(&stmt_account_2), expected_allowance);

		// ─────────────────────────────────────────────────────────────────────────────
		// Game 4: alias is absent, gets archived, allowance decreases.
		// ─────────────────────────────────────────────────────────────────────────────
		let schedule4 = GameSchedule::<u32, u128> {
			game_play_time: 55,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		assert_ok!(Game::new_game(&schedule4));
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_account_2.clone(),
			StatementSignature(stmt_account_2.clone()),
			None,
		));
		assert_eq!(get_allowance(&stmt_account_2), expected_allowance);

		advance_to_reporting_phase(&schedule4);
		// No report => absent.
		finish_game(&schedule4);

		assert!(ArchivedPlayers::<Test>::contains_key(&player));
		assert_eq!(get_allowance(&stmt_account_2), zero_allowance);
	});
}

// ─────────────────────────────────────────────────────────────────────────────
// Early attendance enactment, pending_attendance tracking, early reporting-
// phase transition, and vote_weight snapshotting.
// ─────────────────────────────────────────────────────────────────────────────

/// Build a `FullReport` for `reporter` where the opinion on each co-player in
/// each round is chosen by `opinion`.
fn build_report_with_opinion(
	reporter: &AccountOrPerson<AccountId32>,
	opinion: impl Fn(&AccountOrPerson<AccountId32>) -> Report,
) -> FullReport<Test> {
	let reporter_indices = PlayerToIndex::<Test>::get(reporter).expect("reporter has indices");
	let game = crate::Game::<Test>::get().expect("game exists");
	let player_count = match game.state {
		GameState::Reporting { player_count } => player_count,
		_ => panic!("game must be in Reporting state"),
	};
	let groups = GroupsSetting { full_group_size: game.max_group_size, player_count };
	let mut full = Vec::new();
	for round in 0..game.rounds {
		let reporter_idx = reporter_indices[round as usize];
		let group_idx = groups.group_index_from_player_index(reporter_idx);
		let partial: Vec<Report> = groups
			.group_members(group_idx)
			.filter(|&idx| idx != reporter_idx)
			.map(|idx| {
				let member = IndexToPlayer::<Test>::get((round, idx)).expect("member exists");
				opinion(&member)
			})
			.collect();
		full.push(partial.try_into().expect("fits MaxGroupSize"));
	}
	full.try_into().expect("fits MaxRounds")
}

/// Advance through registration and the full shuffle phase to the start of the game.
fn advance_to_reporting_phase(schedule: &GameSchedule<u32, u128>) {
	let reg_end = GameTimes::<Test>::registration_end(schedule);
	MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((reg_end + 1) as u64));
	advance_process(); // registration -> shuffle
	advance_process(); // shuffle -> reporting (steps 1-4)
	assert!(matches!(crate::Game::<Test>::get().unwrap().state, GameState::Reporting { .. }));
	// Reports are accepted from the start of the game.
	let game_play_time = GameTimes::<Test>::game_play_time(schedule);
	MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(game_play_time.into()));
}

#[test]
fn early_enactment_attended_when_group_saturates_yes() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		assert_ok!(sign_up_with_lite_invite(ALICE));
		assert_ok!(sign_up_with_lite_invite(BOB));
		advance_to_reporting_phase(&schedule);

		// Each player has exactly one co-player in the single round.
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), report.clone()));
		assert_ok!(Game::report(RuntimeOrigin::signed(BOB), report));

		for acc in [ALICE, BOB] {
			let info = Players::<Test>::get(AccountOrPerson::Account(acc.clone())).unwrap();
			assert!(
				matches!(
					info.early_attendance_enactment,
					Some(EarlyAttendanceEnactment { attendance: true, .. })
				),
				"{acc:?} should be early-enacted as attended"
			);
		}
		assert_eq!(crate::Game::<Test>::get().unwrap().pending_attendance, 0);
	});
}

#[test]
fn early_enactment_not_attended_without_own_report() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 3,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		for acc in [ALICE, BOB, CHARLIE] {
			assert_ok!(sign_up_with_lite_invite(acc));
		}
		advance_to_reporting_phase(&schedule);

		let alice_key = AccountOrPerson::Account(ALICE);

		// BOB and CHARLIE both report ALICE as NotPerson; their opinion on the
		// third co-player is Person (we don't want to accidentally early-enact them).
		let opinion = |target: &AccountOrPerson<AccountId32>| {
			if target == &alice_key {
				Report::NotPerson
			} else {
				Report::Person
			}
		};
		assert_ok!(Game::report(
			RuntimeOrigin::signed(BOB),
			build_report_with_opinion(&AccountOrPerson::Account(BOB), opinion),
		));
		assert_ok!(Game::report(
			RuntimeOrigin::signed(CHARLIE),
			build_report_with_opinion(&AccountOrPerson::Account(CHARLIE), opinion),
		));

		let alice_info = Players::<Test>::get(&alice_key).unwrap();
		assert!(!alice_info.sent_report, "ALICE never called report in this test");
		assert!(matches!(
			alice_info.early_attendance_enactment,
			Some(EarlyAttendanceEnactment { attendance: false, .. })
		));
	});
}

#[test]
fn early_enactment_pending_with_partial_votes() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		for acc in [ALICE, BOB, CHARLIE, DAVE] {
			assert_ok!(sign_up_with_lite_invite(acc));
		}
		advance_to_reporting_phase(&schedule);

		// Only BOB reports; ALICE has received 1 of 3 possible votes.
		assert_ok!(Game::report(
			RuntimeOrigin::signed(BOB),
			build_report_with_opinion(&AccountOrPerson::Account(BOB), |_| Report::Person),
		));

		let alice_info = Players::<Test>::get(AccountOrPerson::Account(ALICE)).unwrap();
		assert_eq!(alice_info.yes_person, 1);
		assert_eq!(alice_info.early_attendance_enactment, None);
	});
}

#[test]
fn pending_attendance_counts_registered_only() {
	new_test_ext().execute_with(|| {
		// Game 1: three players attend so they remain in `Players` with `registered = false`.
		let schedule1 = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 3,
			..Default::default()
		};
		run_game_scenario(
			schedule1,
			&[
				AccountOrPerson::Account(ALICE),
				AccountOrPerson::Account(BOB),
				AccountOrPerson::Account(CHARLIE),
			],
			|_| {
				Some(
					vec![vec![Report::Person, Report::Person].try_into().unwrap()]
						.try_into()
						.unwrap(),
				)
			},
		);
		for acc in [ALICE, BOB, CHARLIE] {
			let p = Players::<Test>::get(AccountOrPerson::Account(acc))
				.expect("player still in Players after game 1");
			assert_eq!(p.registration, PlayerRegistration::NotRegistered);
		}

		// Game 2: only DAVE and EVE sign up. The three non-registered players linger
		// in `Players` but must not contribute to `pending_attendance`.
		let schedule2 = GameSchedule::<u32, u128> {
			game_play_time: 30,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule2));
		assert_ok!(sign_up_with_lite_invite(DAVE));
		assert_ok!(sign_up_with_lite_invite(EVE));
		advance_to_reporting_phase(&schedule2);

		assert_eq!(crate::Game::<Test>::get().unwrap().pending_attendance, 2);
	});
}

#[test]
fn reporting_ends_early_when_all_attendance_determined() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		assert_ok!(sign_up_with_lite_invite(ALICE));
		assert_ok!(sign_up_with_lite_invite(BOB));
		advance_to_reporting_phase(&schedule);

		let report_ends = GameTimes::<Test>::reporting_end(&schedule);

		// Both players report the other Person; both become early-enacted Attended.
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), report.clone()));
		assert_ok!(Game::report(RuntimeOrigin::signed(BOB), report));

		let game = crate::Game::<Test>::get().unwrap();
		assert_eq!(game.pending_attendance, 0);
		assert!(
			matches!(game.state, GameState::Reporting { .. }),
			"report calls don't flip state on their own"
		);

		// Time must remain strictly below `report_ends` so that the state
		// transition below can only come from the `pending_attendance == 0` branch.
		let time_before = MOCK_UNIX_TIME.with(|t| *t.borrow()).as_secs();
		assert!(time_before < report_ends as u64);

		// Run to completion without ever advancing time past `report_ends`.
		while crate::Game::<Test>::get().is_some() {
			advance_process();
		}
		let time_after = MOCK_UNIX_TIME.with(|t| *t.borrow()).as_secs();
		assert!(
			time_after < report_ends as u64,
			"the full game must finish before report_ends — proves the early-exit branch fired",
		);

		// Both players attended in the new attendance history.
		let idx = GameIndex::<Test>::get();
		for acc in [ALICE, BOB] {
			assert_eq!(
				PlayerAttendanceHistory::<Test>::get(AccountOrPerson::Account(acc)).into_inner(),
				vec![idx],
			);
		}
	});
}

/// Runs `setup` and commits its storage, as the blocks before a step do.
///
/// A `clear` with a limit removes every uncommitted entry in one pass. The limit therefore only
/// applies to committed entries.
fn committed_ext(setup: impl FnOnce()) -> sp_io::TestExternalities {
	let mut ext = new_test_ext();
	ext.execute_with(setup);
	ext.commit_all().expect("the test storage commits");
	ext
}

/// Puts game 0 in step 2 of the player process, with `index_entries` entries in `IndexToPlayer`
/// and `player_entries` entries in `PlayerToIndex`.
fn put_step2_game(index_entries: u32, player_entries: u32) {
	// Matches `mock::Test`'s `Config::MaxRounds = ConstUint<10>`.
	let rounds = 10u8;
	let player = |i: u32| {
		let mut alias = [0u8; 32];
		let i_bytes = i.to_le_bytes();
		alias[..i_bytes.len()].copy_from_slice(&i_bytes);
		AccountOrPerson::<AccountId32>::Person(alias)
	};
	for i in 0..index_entries {
		IndexToPlayer::<Test>::insert((0u8, i), player(i));
	}
	for i in 0..player_entries {
		let indices = BoundedVec::try_from(vec![i; rounds as usize]).expect("rounds within bound");
		PlayerToIndex::<Test>::insert(player(i), indices);
	}

	crate::Game::<Test>::put(GameInfo {
		index: 0,
		registration_ends: 0,
		shuffle_deadline: 0,
		game_date: 0,
		report_ends: 0,
		state: GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices },
		max_group_size: <Test as Config>::MaxGroupSize::get(),
		rounds,
		pending_attendance: 0,
		airdrops_scheduled: 0,
		tenure_claim_opens: 0,
	});
}

/// The weight of a step 2 call that clears `chunks` chunks.
fn step2_weight(chunks: u64) -> Weight {
	<MockWeightInfo as WeightInfo>::player_process_step2().saturating_add(
		<MockWeightInfo as WeightInfo>::player_process_step2_inner_loop().saturating_mul(chunks),
	)
}

/// Step 2 charges its base weight once. A chunk after the first costs the chunk weight only.
#[test]
fn player_process_step2_uses_marginal_weight_for_follow_up_chunks() {
	// One entry more than a chunk holds needs a second chunk.
	let entries = PLAYER_PROCESS_STEP2_CHUNK + 1;
	committed_ext(|| put_step2_game(entries, entries)).execute_with(|| {
		let mut meter = WeightMeter::with_limit(step2_weight(2));

		Game::player_process_step2(&mut meter);

		assert!(crate::Game::<Test>::get().is_none());
		assert_eq!(IndexToPlayer::<Test>::iter().count(), 0);
		assert_eq!(PlayerToIndex::<Test>::iter().count(), 0);
		assert_eq!(meter.consumed(), step2_weight(2));
	});
}

/// Step 2 clears every chunk of each index map that its weight covers.
///
/// The test commits the entries before the step. A `clear` with a limit removes every uncommitted
/// entry in one pass, so the limit only applies to committed entries.
#[test]
fn player_process_step2_clears_every_chunk_its_weight_covers() {
	let entries = 3 * PLAYER_PROCESS_STEP2_CHUNK;
	committed_ext(|| put_step2_game(entries, entries)).execute_with(|| {
		// The meter covers 10 chunks. The entries need 3.
		let mut meter = WeightMeter::with_limit(step2_weight(10));

		Game::player_process_step2(&mut meter);

		assert_eq!(IndexToPlayer::<Test>::iter().count(), 0, "`IndexToPlayer` entries left");
		assert_eq!(PlayerToIndex::<Test>::iter().count(), 0, "`PlayerToIndex` entries left");
		assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
	});
}

/// Step 2 charges the chunks of the longest map and refunds the rest of its budget.
#[test]
fn player_process_step2_charges_the_chunks_it_clears() {
	// 250 entries need 3 chunks. The shorter map does not add to the charge. Each map is the
	// longer map in one case.
	for (index_entries, player_entries) in [(250, 30), (30, 250)] {
		committed_ext(|| put_step2_game(index_entries, player_entries)).execute_with(|| {
			let mut meter = WeightMeter::with_limit(step2_weight(10));

			Game::player_process_step2(&mut meter);

			assert_eq!(meter.consumed(), step2_weight(3));
			assert_eq!(IndexToPlayer::<Test>::iter().count(), 0);
			assert_eq!(PlayerToIndex::<Test>::iter().count(), 0);
			assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
		});
	}
}

/// The game continues while one map still holds entries, also when the other map is empty.
#[test]
fn player_process_step2_stops_at_the_chunks_its_weight_covers() {
	let mut ext = committed_ext(|| put_step2_game(300, 30));
	ext.execute_with(|| {
		let mut meter = WeightMeter::with_limit(step2_weight(2));

		Game::player_process_step2(&mut meter);

		assert_eq!(meter.consumed(), step2_weight(2));
		assert_eq!(IndexToPlayer::<Test>::iter().count(), 100);
		assert_eq!(PlayerToIndex::<Test>::iter().count(), 0);
		assert_eq!(
			crate::Game::<Test>::get().expect("the game continues").state,
			GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices }
		);
	});
	// The next call runs in a later block.
	ext.commit_all().expect("the test storage commits");

	ext.execute_with(|| {
		let mut meter = WeightMeter::with_limit(step2_weight(10));

		Game::player_process_step2(&mut meter);

		assert_eq!(meter.consumed(), step2_weight(1));
		assert_eq!(IndexToPlayer::<Test>::iter().count(), 0);
		assert_eq!(PlayerToIndex::<Test>::iter().count(), 0);
		assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
	});
}

/// A second step 2 call in a block walks the keys that the first call removed. It charges the
/// walk, clears nothing more and does not end the game.
#[test]
fn player_process_step2_makes_no_progress_in_a_second_call_of_a_block() {
	let mut ext = committed_ext(|| put_step2_game(300, 30));
	ext.execute_with(|| {
		for _ in 0..2 {
			let mut meter = WeightMeter::with_limit(step2_weight(2));

			Game::player_process_step2(&mut meter);

			assert_eq!(meter.consumed(), step2_weight(2));
			assert_eq!(IndexToPlayer::<Test>::iter().count(), 100);
			assert_eq!(PlayerToIndex::<Test>::iter().count(), 0);
			assert!(crate::Game::<Test>::get().is_some(), "the game continues");
		}
	});
	// The next call runs in a later block.
	ext.commit_all().expect("the test storage commits");

	ext.execute_with(|| {
		let mut meter = WeightMeter::with_limit(step2_weight(2));

		Game::player_process_step2(&mut meter);

		assert_eq!(meter.consumed(), step2_weight(1));
		assert_eq!(IndexToPlayer::<Test>::iter().count(), 0);
		assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
	});
}

/// Step 2 ends the game in the call that clears the last entries, also when the entries use the
/// whole limit.
#[test]
fn player_process_step2_ends_the_game_when_the_entries_fill_its_chunks() {
	committed_ext(|| put_step2_game(200, 200)).execute_with(|| {
		let mut meter = WeightMeter::with_limit(step2_weight(2));

		Game::player_process_step2(&mut meter);

		assert_eq!(meter.consumed(), step2_weight(2));
		assert_eq!(IndexToPlayer::<Test>::iter().count(), 0);
		assert_eq!(PlayerToIndex::<Test>::iter().count(), 0);
		assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
	});
}

#[test]
fn player_process_step2_clears_nothing_below_the_weight_of_one_chunk() {
	// One unit short of a chunk, in either weight component.
	for shortfall in [Weight::from_parts(1, 0), Weight::from_parts(0, 1)] {
		committed_ext(|| put_step2_game(100, 100)).execute_with(|| {
			let mut meter = WeightMeter::with_limit(step2_weight(1).saturating_sub(shortfall));

			Game::player_process_step2(&mut meter);

			assert_eq!(meter.consumed(), step2_weight(0));
			assert_eq!(IndexToPlayer::<Test>::iter().count(), 100);
			assert_eq!(PlayerToIndex::<Test>::iter().count(), 100);
			assert!(crate::Game::<Test>::get().is_some(), "the game continues");
		});
	}
}

#[test]
fn player_process_step2_charges_one_chunk_for_empty_maps() {
	committed_ext(|| put_step2_game(0, 0)).execute_with(|| {
		let mut meter = WeightMeter::with_limit(step2_weight(10));

		Game::player_process_step2(&mut meter);

		assert_eq!(meter.consumed(), step2_weight(1));
		assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
	});
}

#[test]
fn affordable_chunks_follow_the_scarcer_weight_component() {
	let chunk_weight = Weight::from_parts(100, 10);
	let mut meter = WeightMeter::with_limit(Weight::from_parts(1_000, 70));
	// The ref time covers 10 chunks. The proof size covers 7.
	assert_eq!(Game::affordable_chunks(&meter, chunk_weight), 7);

	// The consumed weight is not available: 45 of proof size cover 4 chunks.
	meter.consume(Weight::from_parts(0, 25));
	assert_eq!(Game::affordable_chunks(&meter, chunk_weight), 4);

	// A component that a chunk does not use does not bound the count.
	assert_eq!(Game::affordable_chunks(&meter, Weight::from_parts(100, 0)), 10);
	assert_eq!(Game::affordable_chunks(&meter, Weight::from_parts(1_001, 0)), 0);
}

#[test]
fn affordable_chunks_stop_at_the_operation_bound() {
	let chunk_weight = Weight::from_parts(1, 1);
	let bound = u64::from(OP_UPPER_BOUND);
	let below = WeightMeter::with_limit(Weight::from_parts(bound - 1, bound - 1));
	assert_eq!(Game::affordable_chunks(&below, chunk_weight), OP_UPPER_BOUND - 1);
	let above = WeightMeter::with_limit(Weight::from_parts(bound + 1, bound + 1));
	assert_eq!(Game::affordable_chunks(&above, chunk_weight), OP_UPPER_BOUND);
	// A count that does not fit `u32`.
	assert_eq!(Game::affordable_chunks(&WeightMeter::new(), chunk_weight), OP_UPPER_BOUND);
	// A chunk without weight is not bounded by the meter.
	assert_eq!(
		Game::affordable_chunks(&WeightMeter::with_limit(Weight::zero()), Weight::zero()),
		OP_UPPER_BOUND
	);
}

#[test]
fn chunked_clear_charges_the_chunks_it_walks_within_its_limit() {
	let removal =
		sp_io::MultiRemovalResults { maybe_cursor: None, backend: 250, unique: 250, loops: 250 };

	assert_eq!(ChunkedClear::from_removals(slice::from_ref(&removal), 100, 3).chunks, 3);
	assert_eq!(ChunkedClear::from_removals(slice::from_ref(&removal), 100, 4).chunks, 3);
}

/// An implementation of `clear_game_credits` outside this pallet can walk more keys than the
/// limit. The overrun panics in debug builds. A release build logs it and charges every chunk
/// that the clear walked.
#[test]
fn chunked_clear_reports_a_walk_past_its_limit() {
	let removal =
		sp_io::MultiRemovalResults { maybe_cursor: None, backend: 250, unique: 250, loops: 250 };

	let result =
		std::panic::catch_unwind(|| ChunkedClear::from_removals(slice::from_ref(&removal), 100, 2));

	#[cfg(debug_assertions)]
	assert!(result.is_err());
	#[cfg(not(debug_assertions))]
	assert_eq!(result.unwrap().chunks, 3);
}

/// Puts game 0 in the shuffle drain of a cancellation, with `recognized` entries in
/// `ShuffleRecognized` and `not_recognized` entries in `ShuffleNotRecognized`. The game has no
/// player.
fn put_cancelling_game(recognized: u32, not_recognized: u32) {
	let player = AccountOrPerson::<AccountId32>::Account(ALICE);
	for i in 0..recognized {
		let key = sp_io::hashing::blake2_256(&i.to_le_bytes());
		crate::ShuffleRecognized::<Test>::insert(0u8, key, &player);
	}
	for i in 0..not_recognized {
		let key = sp_io::hashing::blake2_256(&i.to_le_bytes());
		crate::ShuffleNotRecognized::<Test>::insert(0u8, key, &player);
	}

	crate::Game::<Test>::put(GameInfo {
		index: 0,
		registration_ends: 0,
		shuffle_deadline: 0,
		game_date: 0,
		report_ends: 0,
		state: GameState::Cancelling { step: CancellingStep::Step1DrainShuffle },
		max_group_size: <Test as Config>::MaxGroupSize::get(),
		rounds: 1,
		pending_attendance: 0,
		airdrops_scheduled: 0,
		tenure_claim_opens: 0,
	});
}

/// The weight of a cancelling call that clears `chunks` shuffle chunks.
fn shuffle_drain_weight(chunks: u64) -> Weight {
	<MockWeightInfo as WeightInfo>::process_cancelling().saturating_add(
		<MockWeightInfo as WeightInfo>::process_cancelling_step_shuffle().saturating_mul(chunks),
	)
}

/// The weight of the player drain iteration that finds no player and ends the cancellation.
fn last_player_drain_weight() -> Weight {
	<MockWeightInfo as WeightInfo>::process_cancelling_step_player(1)
}

/// The cancellation charges the shuffle chunks of the longest map, then drains the players in the
/// same call.
#[test]
fn process_cancelling_charges_the_shuffle_chunks_it_clears() {
	// 250 entries need 3 chunks. The shorter map does not add to the charge.
	committed_ext(|| put_cancelling_game(250, 30)).execute_with(|| {
		let mut meter = WeightMeter::with_limit(
			shuffle_drain_weight(10).saturating_add(last_player_drain_weight()),
		);

		Game::process_cancelling(&mut meter);

		assert_eq!(
			meter.consumed(),
			shuffle_drain_weight(3).saturating_add(last_player_drain_weight())
		);
		assert_eq!(crate::ShuffleRecognized::<Test>::iter().count(), 0);
		assert_eq!(crate::ShuffleNotRecognized::<Test>::iter().count(), 0);
		assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
	});
}

/// The shuffle drain continues while one map still holds entries, also when the other map is
/// empty.
#[test]
fn process_cancelling_stops_at_the_shuffle_chunks_its_weight_covers() {
	let mut ext = committed_ext(|| put_cancelling_game(30, 300));
	ext.execute_with(|| {
		let mut meter = WeightMeter::with_limit(shuffle_drain_weight(2));

		Game::process_cancelling(&mut meter);

		assert_eq!(meter.consumed(), shuffle_drain_weight(2));
		assert_eq!(crate::ShuffleRecognized::<Test>::iter().count(), 0);
		assert_eq!(crate::ShuffleNotRecognized::<Test>::iter().count(), 100);
		assert_eq!(
			crate::Game::<Test>::get().expect("the game continues").state,
			GameState::Cancelling { step: CancellingStep::Step1DrainShuffle }
		);
	});
	// The next call runs in a later block.
	ext.commit_all().expect("the test storage commits");

	ext.execute_with(|| {
		let mut meter = WeightMeter::with_limit(
			shuffle_drain_weight(10).saturating_add(last_player_drain_weight()),
		);

		Game::process_cancelling(&mut meter);

		assert_eq!(
			meter.consumed(),
			shuffle_drain_weight(1).saturating_add(last_player_drain_weight())
		);
		assert_eq!(crate::ShuffleRecognized::<Test>::iter().count(), 0);
		assert_eq!(crate::ShuffleNotRecognized::<Test>::iter().count(), 0);
		assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
	});
}

/// A call that clears the last shuffle entries and has no weight left stores the player drain as
/// the next step.
#[test]
fn process_cancelling_stores_the_player_drain_when_the_shuffle_drain_ends() {
	committed_ext(|| put_cancelling_game(250, 30)).execute_with(|| {
		let mut meter = WeightMeter::with_limit(shuffle_drain_weight(3));

		Game::process_cancelling(&mut meter);

		assert_eq!(meter.consumed(), shuffle_drain_weight(3));
		assert_eq!(crate::ShuffleRecognized::<Test>::iter().count(), 0);
		assert_eq!(crate::ShuffleNotRecognized::<Test>::iter().count(), 0);
		assert_eq!(
			crate::Game::<Test>::get().expect("the game continues").state,
			GameState::Cancelling {
				step: CancellingStep::Step2DrainPlayers { last_iteration: None }
			}
		);
	});
}

#[test]
fn process_cancelling_clears_nothing_below_the_weight_of_one_shuffle_chunk() {
	// One unit short of a chunk, in either weight component.
	for shortfall in [Weight::from_parts(1, 0), Weight::from_parts(0, 1)] {
		committed_ext(|| put_cancelling_game(100, 100)).execute_with(|| {
			let mut meter =
				WeightMeter::with_limit(shuffle_drain_weight(1).saturating_sub(shortfall));

			Game::process_cancelling(&mut meter);

			assert_eq!(meter.consumed(), shuffle_drain_weight(0));
			assert_eq!(crate::ShuffleRecognized::<Test>::iter().count(), 100);
			assert_eq!(crate::ShuffleNotRecognized::<Test>::iter().count(), 100);
			assert_eq!(
				crate::Game::<Test>::get().expect("the game continues").state,
				GameState::Cancelling { step: CancellingStep::Step1DrainShuffle }
			);
		});
	}
}

#[test]
fn vote_weight_snapshotted_during_shuffle() {
	new_test_ext().execute_with(|| {
		PeopleVoteWeight::set(&3u8);
		CandidateVoteWeight::set(&2u8);

		let alias: Alias = [10u8; 32];
		let stmt_acc = id_to_account(10);
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_acc.clone(),
			StatementSignature(stmt_acc),
			None,
		));
		assert_ok!(sign_up_with_lite_invite(ALICE));
		advance_to_reporting_phase(&schedule);

		let alias_info = Players::<Test>::get(AccountOrPerson::Person(alias)).unwrap();
		let candidate_info = Players::<Test>::get(AccountOrPerson::Account(ALICE)).unwrap();

		assert_eq!(alias_info.vote_weight, 3, "alias is externally recognized");
		assert_eq!(candidate_info.vote_weight, 2, "account is a candidate");
	});
}

#[test]
fn expected_max_vote_weight_is_sum_over_coplayers() {
	new_test_ext().execute_with(|| {
		PeopleVoteWeight::set(&3u8);
		CandidateVoteWeight::set(&2u8);

		let alias: Alias = [10u8; 32];
		let stmt_acc = id_to_account(10);
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 2,
			max_group_size: 3,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_acc.clone(),
			StatementSignature(stmt_acc),
			None,
		));
		assert_ok!(sign_up_with_lite_invite(ALICE));
		assert_ok!(sign_up_with_lite_invite(BOB));
		advance_to_reporting_phase(&schedule);

		// 3 players in one group, 2 rounds. Every player's co-players are always
		// the other two.
		//   alias (vw=3): co-players (2 + 2) per round, 2 rounds => 8
		//   ALICE (vw=2): co-players (3 + 2) per round, 2 rounds => 10
		//   BOB   (vw=2): co-players (3 + 2) per round, 2 rounds => 10
		let alias_info = Players::<Test>::get(AccountOrPerson::Person(alias)).unwrap();
		let alice_info = Players::<Test>::get(AccountOrPerson::Account(ALICE)).unwrap();
		let bob_info = Players::<Test>::get(AccountOrPerson::Account(BOB)).unwrap();

		assert_eq!(alias_info.expected_max_vote_weight, (2 + 2) * 2);
		assert_eq!(alice_info.expected_max_vote_weight, (3 + 2) * 2);
		assert_eq!(bob_info.expected_max_vote_weight, (3 + 2) * 2);
	});
}

/// End-to-end equivalence guard for the arithmetic `shuffle_step_compute_weights`, exercising
/// *multiple* groups and rounds with a mix of recognized (person) and not-recognized (candidate)
/// players. For every player we recompute the expected weight the "slow" way the optimization
/// replaced - reading each actual co-player's snapshotted `vote_weight` via `IndexToPlayer` - and
/// assert it matches the value the optimization derived from index arithmetic alone. A divergence
/// would mean the recognized/not-recognized index band (or `recognized_count`) is wrong.
#[test]
fn expected_max_vote_weight_matches_per_member_oracle_multi_group() {
	use crate::types::GroupsSetting;

	new_test_ext().execute_with(|| {
		PeopleVoteWeight::set(&3u8);
		CandidateVoteWeight::set(&2u8);

		const RECOGNIZED: u64 = 4;
		const CANDIDATES: u64 = 4;
		let max_group_size = 3u32;
		let rounds = 2u8;
		let player_count = (RECOGNIZED + CANDIDATES) as u32;

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds,
			max_group_size,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		// Recognized players: externally recognized aliases (snapshot = PeopleVoteWeight).
		for i in 0..RECOGNIZED {
			let alias = id_to_alias(i);
			let stmt_acc = id_to_account(1000 + i);
			assert_ok!(Game::sign_up_with_alias(
				runtime_origin_for_alias(&alias),
				DEFAULT_IDENTIFIER_KEY,
				stmt_acc.clone(),
				StatementSignature(stmt_acc),
				None,
			));
		}
		// Candidates: account players (snapshot = CandidateVoteWeight).
		for i in 0..CANDIDATES {
			assert_ok!(sign_up_with_lite_invite(id_to_account(i)));
		}

		advance_to_reporting_phase(&schedule);

		// The scenario must span more than one group, otherwise group membership is trivial.
		let groups = GroupsSetting { full_group_size: max_group_size, player_count };
		assert!(groups.number_of_group() >= 2, "test must span multiple groups");

		// Oracle: recompute every player's expected weight from the actual co-players, exactly as
		// the pre-optimization code did, and compare to the stored arithmetic result.
		for (player_id, round_indices) in PlayerToIndex::<Test>::iter() {
			let mut oracle: u32 = 0;
			for round in 0..rounds {
				let player_idx = round_indices[usize::from(round)];
				let group_index = groups.group_index_from_player_index(player_idx);
				for member_idx in groups.group_members(group_index) {
					if member_idx == player_idx {
						continue;
					}
					let member_id = IndexToPlayer::<Test>::get((round, member_idx))
						.expect("index maps to a player");
					let member = Players::<Test>::get(&member_id).expect("player exists");
					oracle = oracle.saturating_add(member.vote_weight as u32);
				}
			}
			let oracle_u16: u16 = oracle.try_into().unwrap_or(u16::MAX);
			let stored = Players::<Test>::get(&player_id).unwrap().expected_max_vote_weight;
			assert_eq!(
				stored, oracle_u16,
				"expected_max_vote_weight mismatch for {player_id:?}: \
				 arithmetic={stored} vs per-member oracle={oracle_u16}",
			);
		}
	});
}

#[test]
fn reporter_vote_weight_read_from_stored_snapshot() {
	new_test_ext().execute_with(|| {
		PeopleVoteWeight::set(&5u8);
		CandidateVoteWeight::set(&2u8);

		let alias: Alias = [77u8; 32];
		let stmt_acc = id_to_account(77);
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		// Externally recognized reporter.
		assert_ok!(Game::sign_up_with_alias(
			runtime_origin_for_alias(&alias),
			DEFAULT_IDENTIFIER_KEY,
			stmt_acc.clone(),
			StatementSignature(stmt_acc),
			None,
		));
		// Account-based target.
		assert_ok!(sign_up_with_lite_invite(ALICE));
		advance_to_reporting_phase(&schedule);

		let alias_key = AccountOrPerson::Person(alias);
		// Sanity: alias is live-recognized and its snapshot is PeopleVoteWeight.
		assert!(Score::reached_personhood(&alias_key));
		assert_eq!(Players::<Test>::get(&alias_key).unwrap().vote_weight, 5);

		// Overwrite the snapshot to diverge from live recognition. Also lift the
		// target's `expected_max_vote_weight` so the received weight isn't clipped
		// by the early-enactment bound.
		Players::<Test>::mutate(&alias_key, |p| {
			p.as_mut().unwrap().vote_weight = 2;
		});
		let alice_key = AccountOrPerson::Account(ALICE);
		Players::<Test>::mutate(&alice_key, |p| {
			p.as_mut().unwrap().expected_max_vote_weight = u16::MAX;
		});

		// Alias reports ALICE as Person. If the reporter weight comes from the
		// snapshot, ALICE.yes_person == 2. If it came from live `reached_personhood`,
		// it would be 5.
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();
		assert_ok!(Game::report(runtime_origin_for_alias(&alias), report));

		let alice_info = Players::<Test>::get(&alice_key).unwrap();
		assert_eq!(
			alice_info.yes_person, 2,
			"reporter_vote_weight must come from the stored snapshot",
		);
	});
}

// With realistic parameters (8 players, max_group_size=8, rounds=6,
// PeopleVoteWeight=7) the per-player raw sum is `7 * 7 * 6 = 294`, which
// exceeds u8 range. The field is stored as `u16`, so the value must be
// recorded exactly without truncation.
#[test]
fn expected_max_vote_weight_does_not_truncate() {
	new_test_ext().execute_with(|| {
		PeopleVoteWeight::set(&7u8);
		CandidateVoteWeight::set(&1u8);

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 20,
			rounds: 6,
			max_group_size: 8,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));

		let mut aliases: Vec<Alias> = vec![];
		for i in 0u64..8 {
			let alias: Alias = [(20 + i) as u8; 32];
			let stmt_acc = id_to_account(20 + i);
			assert_ok!(Game::sign_up_with_alias(
				runtime_origin_for_alias(&alias),
				DEFAULT_IDENTIFIER_KEY,
				stmt_acc.clone(),
				StatementSignature(stmt_acc),
				None,
			));
			aliases.push(alias);
		}
		advance_to_reporting_phase(&schedule);

		// Each player has 7 co-players per round, weight 7, over 6 rounds.
		let expected_raw_sum: u32 = 7 * 7 * 6;
		for alias in &aliases {
			let info = Players::<Test>::get(AccountOrPerson::Person(*alias)).unwrap();
			assert_eq!(info.expected_max_vote_weight as u32, expected_raw_sum);
		}
	});
}

#[test]
fn report_post_dispatch_refunds_unused_weight() {
	use frame_support::dispatch::{GetDispatchInfo, Pays};
	use sp_runtime::Weight;

	new_test_ext().execute_with(|| {
		// A 4-player, single-round game. ALICE reports `Person` on her 3 co-players, so the
		// submitted report carries `e = 3` co-player entries. Pre-dispatch, `report` is
		// charged for the worst case of `e + 1 = 4` early enactments (every co-player plus
		// the reporter). But after ALICE's lone report nobody's attendance is decidable: each
		// co-player has a single `Person` vote with votes still outstanding, and ALICE has
		// received no votes at all. Zero enactments fire, so the whole `n` (enactment) axis is
		// refunded, while the `e` axis (known exactly up front) is charged in full.
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 50,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		assert_ok!(Game::new_game(&schedule));
		for acc in [ALICE, BOB, CHARLIE, DAVE] {
			assert_ok!(sign_up_with_lite_invite(acc));
		}
		advance_to_reporting_phase(&schedule);

		let alice = AccountOrPerson::Account(ALICE);
		let full_report = build_report_with_opinion(&alice, |_| Report::Person);
		let e = full_report.iter().map(|round| round.len() as u32).sum::<u32>();
		assert_eq!(e, 3, "ALICE has 3 co-players in a single full group of 4");

		// Pre-condition: no player has been early-enacted yet.
		assert_eq!(
			Players::<Test>::iter()
				.filter(|(_, p)| p.early_attendance_enactment.is_some())
				.count(),
			0,
		);

		let upfront_weight = crate::Call::<Test>::report { full_report: full_report.clone() }
			.get_dispatch_info()
			.call_weight;
		// Mirror the `report` weight annotation's pre-dispatch bound: `report(e, e + 1)`.
		assert_eq!(upfront_weight, <MockWeightInfo as WeightInfo>::report(e, e + 1));
		assert_eq!(upfront_weight, Weight::from_parts((e + 1) as u64, e as u64));

		let post_info =
			Game::report(RuntimeOrigin::signed(ALICE), full_report).expect("report should succeed");
		assert_eq!(post_info.pays_fee, Pays::No);

		// ALICE's lone report leaves every attendance undecided, so nothing is enacted.
		let actual_enacted = Players::<Test>::iter()
			.filter(|(_, p)| p.early_attendance_enactment.is_some())
			.count() as u32;
		assert_eq!(actual_enacted, 0, "no attendance is decidable after a single report");

		// Post-dispatch actual weight: the `n` axis drops to the real enactment count, the
		// `e` axis is unchanged.
		let actual_weight = post_info.actual_weight.expect("post-dispatch weight must be set");
		assert_eq!(actual_weight, <MockWeightInfo as WeightInfo>::report(e, actual_enacted));
		assert_eq!(actual_weight, Weight::from_parts(0, e as u64));

		// The enactment axis is fully refunded; the co-player-entry axis is not.
		let refund = upfront_weight.saturating_sub(actual_weight);
		assert_eq!(refund, Weight::from_parts((e + 1) as u64, 0));
	});
}

#[test]
fn max_received_votes_counts_one_vote_per_co_member_per_round() {
	new_test_ext().execute_with(|| {
		let group_size: u32 = <Test as Config>::MaxGroupSize::get();
		let rounds: u32 = <Test as Config>::MaxRounds::get();

		// Independently reconstruct the model the bound encodes: each round a player is
		// voted on by every co-member of their group, all but themselves.
		let expected: u32 = (0..rounds).map(|_| group_size - 1).sum();
		assert_eq!(Game::max_received_votes(), expected);

		// Guard against the earlier `MaxGroupSize * MaxRounds - 1` formula, which drops
		// only one self-vote for the whole game instead of one per round and so over-counts
		// by `MaxRounds - 1`.
		assert!(rounds > 1, "mock must run multi-round games for this guard to bite");
		assert_ne!(Game::max_received_votes(), group_size * rounds - 1);

		// The bound is exactly what `integrity_test` multiplies against the vote weight to
		// keep the worst-case `u8` `yes_person`/`no_not_person` tally from overflowing.
		let max_vote_weight = PeopleVoteWeight::get().max(CandidateVoteWeight::get());
		assert!(
			Game::max_received_votes() as u64 * max_vote_weight as u64 <= u8::MAX as u64,
			"worst-case vote tally must fit in u8",
		);
	});
}

// `offboard` charges `max(account, person)` up front and refunds the branch actually
// taken. An archived account offboards via the cheaper `offboard_account` path.
#[test]
fn offboard_refunds_account_branch() {
	use frame_support::dispatch::GetDispatchInfo;

	new_test_ext().execute_with(|| {
		let alice = AccountOrPerson::Account(ALICE);
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 25,
			rounds: 2,
			max_group_size: 2,
			..Default::default()
		};
		run_game_scenario(schedule, std::slice::from_ref(&alice), |_player| None);
		assert!(ArchivedPlayers::<Test>::contains_key(&alice), "player should be archived");

		let charged = crate::Call::<Test>::offboard {}.get_dispatch_info().call_weight;
		assert_eq!(
			charged,
			<MockWeightInfo as WeightInfo>::offboard_account()
				.max(<MockWeightInfo as WeightInfo>::offboard_person())
		);

		let post = Game::offboard(RuntimeOrigin::signed(ALICE)).expect("offboard should succeed");
		let actual = post.actual_weight.expect("post-dispatch weight must be set");
		assert_eq!(actual, <MockWeightInfo as WeightInfo>::offboard_account());
		assert!(
			actual.all_lt(charged),
			"account path {actual:?} must be refunded below the worst-case charge {charged:?}",
		);
	});
}

mod cancel_game {
	use super::*;
	use sp_runtime::DispatchError;

	#[test]
	fn manager_origin_transitions_running_game_to_cancelling() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: Default::default(),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			assert_ok!(sign_up_with_lite_invite(ALICE));
			let game = crate::Game::<Test>::get().expect("game exists");
			assert!(matches!(game.state, GameState::Registration { .. }));

			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));

			// Game stays in storage with state flipped to `Cancelling`. The
			// per-player cleanup runs on subsequent blocks via `advance_cancelling` steps.
			let game = crate::Game::<Test>::get().expect("game still in storage");
			assert!(matches!(game.state, GameState::Cancelling { .. }));
			let player = AccountOrPerson::<AccountId32>::Account(ALICE);
			let info = crate::Players::<Test>::get(&player).expect("player record retained");
			assert!(info.is_registered(), "cleanup happens later, not during the extrinsic");
			// `GameCancelled` is emitted up-front, when the game is flipped to `Cancelling`.
			System::assert_has_event(
				crate::Event::<Test>::GameCancelled {
					game_index: game.index,
					reason: CancelReason::Manager,
				}
				.into(),
			);
		});
	}

	#[test]
	fn process_cancelling_drains_residue_and_kills_game() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = crate::GameIndex::<Test>::get();
			assert_ok!(sign_up_with_lite_invite(ALICE));
			assert_ok!(sign_up_with_lite_invite(BOB));

			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));

			// `advance_process` runs one step to completion (multiple iterations
			// if needed), driving `process_cancelling` until Game is killed.
			advance_process();

			assert!(crate::Game::<Test>::get().is_none(), "cleanup must remove Game");
			assert!(
				crate::GameHistory::<Test>::get(game_index).is_none(),
				"cleanup must remove the GameHistory entry"
			);
			let alice = AccountOrPerson::<AccountId32>::Account(ALICE);
			let bob = AccountOrPerson::<AccountId32>::Account(BOB);
			for who in [&alice, &bob] {
				assert_eq!(
					crate::Players::<Test>::get(who).unwrap().registration,
					PlayerRegistration::NotRegistered
				);
			}
			System::assert_has_event(
				crate::Event::<Test>::GameCancelled { game_index, reason: CancelReason::Manager }
					.into(),
			);
		});
	}

	#[test]
	fn cancel_blocks_auto_start_of_next_scheduled_game_until_cleanup_done() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let current = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: Default::default(),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&current));
			assert_ok!(sign_up_with_lite_invite(ALICE));
			assert_ok!(sign_up_with_lite_invite(BOB));

			let next = GameSchedule::<u32, u128> {
				game_play_time: minimal_next_game_play_time(&current),
				rounds: 2,
				max_group_size: 3,
				airdrops: Default::default(),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![next.clone()]));
			assert_eq!(GameSchedules::<Test>::get().len(), 1);

			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));

			// Right after cancellation, the current game is still present in
			// storage and the successor is still queued.
			let game = crate::Game::<Test>::get().expect("cancelling game still in storage");
			assert!(matches!(game.state, GameState::Cancelling { .. }));
			assert_eq!(
				game.game_date, current.game_play_time,
				"queued successor must not start yet"
			);
			assert_eq!(GameSchedules::<Test>::get().len(), 1, "successor must remain queued");

			// With full weight, one step can finish the cancellation cleanup and
			// remove the current game.
			advance_process();
			assert!(crate::Game::<Test>::get().is_none(), "cleanup must remove current game");
			assert_eq!(GameSchedules::<Test>::get().len(), 1, "successor should still be queued");

			// Once the current game is fully gone, the next step may start the
			// queued successor.
			advance_process();
			let game = crate::Game::<Test>::get().expect("queued successor should start");
			assert_eq!(game.game_date, next.game_play_time);
			assert_eq!(GameSchedules::<Test>::get().len(), 0);
		});
	}

	#[test]
	fn signed_origin_is_rejected() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));

			assert_noop!(Game::cancel_game(RuntimeOrigin::signed(ALICE)), DispatchError::BadOrigin,);

			// Game state untouched.
			let game = crate::Game::<Test>::get().expect("game still in storage");
			assert!(matches!(game.state, GameState::Registration { .. }));
		});
	}

	#[test]
	fn errors_when_no_game_exists() {
		new_test_ext().execute_with(|| {
			assert!(crate::Game::<Test>::get().is_none());

			assert_noop!(Game::cancel_game(RuntimeOrigin::root()), crate::Error::<Test>::NoGame,);
		});
	}

	fn force_game_state(state: GameState<AccountId32>) {
		crate::Game::<Test>::mutate(|maybe_game| {
			let game = maybe_game.as_mut().expect("game in storage");
			game.state = state;
		});
	}

	fn setup_one_player_game() {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 2,
			max_group_size: 3,
			airdrops: Default::default(),
			tenure_claim_window: 0,
		};
		assert_ok!(Game::new_game(&schedule));
		assert_ok!(sign_up_with_lite_invite(ALICE));
	}

	#[test]
	fn cancel_when_game_is_in_shuffle() {
		new_test_ext().execute_with(|| {
			setup_one_player_game();
			force_game_state(GameState::Shuffle {
				step: ShuffleStep::Step1Insert { last_iteration: None },
			});

			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));

			let game = crate::Game::<Test>::get().expect("game still in storage");
			assert!(matches!(game.state, GameState::Cancelling { .. }));
		});
	}

	#[test]
	fn process_cancelling_drains_residual_shuffle_entries() {
		new_test_ext().execute_with(|| {
			setup_one_player_game();
			let game = crate::Game::<Test>::get().expect("game exists");
			let rounds = game.rounds;

			// Seed `ShuffleRecognized` / `ShuffleNotRecognized` to simulate
			// cancellation landing mid-shuffle.
			for round in 0..rounds {
				let hash = sp_io::hashing::blake2_256(&[round, 1]);
				let aop = AccountOrPerson::<AccountId32>::Account(ALICE);
				crate::ShuffleRecognized::<Test>::insert(round, hash, &aop);
				let hash = sp_io::hashing::blake2_256(&[round, 2]);
				crate::ShuffleNotRecognized::<Test>::insert(round, hash, &aop);
			}

			force_game_state(GameState::Shuffle {
				step: ShuffleStep::Step1Insert { last_iteration: None },
			});
			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));

			advance_process();

			assert!(crate::Game::<Test>::get().is_none(), "game should be killed");
			for round in 0..rounds {
				assert_eq!(
					crate::ShuffleRecognized::<Test>::iter_prefix(round).count(),
					0,
					"recognized entries for round {round} must be drained",
				);
				assert_eq!(
					crate::ShuffleNotRecognized::<Test>::iter_prefix(round).count(),
					0,
					"not-recognized entries for round {round} must be drained",
				);
			}
		});
	}

	#[test]
	fn rejects_when_game_is_in_reporting() {
		new_test_ext().execute_with(|| {
			setup_one_player_game();
			force_game_state(GameState::Reporting { player_count: 1 });

			assert_noop!(
				Game::cancel_game(RuntimeOrigin::root()),
				crate::Error::<Test>::InvalidGameState,
			);

			assert!(crate::Game::<Test>::get().is_some());
		});
	}

	#[test]
	fn rejects_when_game_is_in_player_process() {
		new_test_ext().execute_with(|| {
			setup_one_player_game();
			force_game_state(GameState::PlayerProcess {
				step: PlayerProcessStep::Step1ProcessPlayers {
					last_iteration: None,
					player_count: 1,
				},
			});

			assert_noop!(
				Game::cancel_game(RuntimeOrigin::root()),
				crate::Error::<Test>::InvalidGameState,
			);

			assert!(crate::Game::<Test>::get().is_some());
		});
	}

	#[test]
	fn rejects_when_game_is_already_cancelling() {
		new_test_ext().execute_with(|| {
			setup_one_player_game();
			force_game_state(GameState::Cancelling {
				step: CancellingStep::Step2DrainPlayers { last_iteration: None },
			});

			// Re-issuing cancel_game on an already-Cancelling game is a no-op
			// at best and confusing at worst; reject it.
			assert_noop!(
				Game::cancel_game(RuntimeOrigin::root()),
				crate::Error::<Test>::InvalidGameState,
			);

			let game = crate::Game::<Test>::get().expect("game still in storage");
			assert!(matches!(game.state, GameState::Cancelling { .. }));
		});
	}
}

mod set_game_phases {
	use super::*;
	use crate::{Game as GameStorage, PhaseDurationValues};
	use sp_runtime::DispatchError;

	fn distinct_phases() -> PhaseDurationValues {
		PhaseDurationValues {
			registration: 7,
			shuffle: 11,
			post_shuffle_margin: 13,
			reporting: 17,
			player_process: 19,
		}
	}

	fn put_game_in_state(state: GameState<AccountId32>) {
		GameStorage::<Test>::put(GameInfo {
			index: 1,
			registration_ends: 0,
			shuffle_deadline: 0,
			game_date: 0,
			report_ends: 0,
			state,
			max_group_size: 3,
			rounds: 1,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		});
	}

	#[test]
	fn manager_origin_sets_phases_and_emits_event() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			assert!(StoredPhaseDurations::<Test>::get().is_none());

			let phases = distinct_phases();
			assert_ok!(Game::set_game_phases(RuntimeOrigin::root(), phases.clone()));

			assert_eq!(StoredPhaseDurations::<Test>::get(), Some(phases.clone()));
			System::assert_last_event(Event::<Test>::GamePhasesSet { phases }.into());
		});
	}

	#[test]
	fn signed_origin_is_rejected() {
		new_test_ext().execute_with(|| {
			assert_noop!(
				Game::set_game_phases(RuntimeOrigin::signed(ALICE), distinct_phases()),
				DispatchError::BadOrigin,
			);
			assert!(StoredPhaseDurations::<Test>::get().is_none());
		});
	}

	#[test]
	fn shuffle_below_the_floor_is_rejected() {
		new_test_ext().execute_with(|| {
			let minimum = <<Test as Config>::MinStepPhaseDuration as Get<u32>>::get();
			assert!(minimum > 0, "the mock must enforce a floor for this test to mean anything");

			// One second below the floor: the offchain worker could not complete the shuffle
			// before its deadline, so every game would be cancelled.
			let too_short = PhaseDurationValues { shuffle: minimum - 1, ..distinct_phases() };
			assert_noop!(
				Game::set_game_phases(RuntimeOrigin::root(), too_short),
				Error::<Test>::PhaseTooShort,
			);
			assert!(StoredPhaseDurations::<Test>::get().is_none());

			// Exactly the floor is accepted.
			let shortest = PhaseDurationValues { shuffle: minimum, ..distinct_phases() };
			assert_ok!(Game::set_game_phases(RuntimeOrigin::root(), shortest.clone()));
			assert_eq!(StoredPhaseDurations::<Test>::get(), Some(shortest));
		});
	}

	#[test]
	fn player_process_below_the_floor_is_rejected() {
		new_test_ext().execute_with(|| {
			let minimum = <<Test as Config>::MinStepPhaseDuration as Get<u32>>::get();
			assert!(minimum > 0, "the mock must enforce a floor for this test to mean anything");

			// One second below the floor: `end_reporting` and the processing steps could not
			// land before the next game's registration is due to start.
			let too_short =
				PhaseDurationValues { player_process: minimum - 1, ..distinct_phases() };
			assert_noop!(
				Game::set_game_phases(RuntimeOrigin::root(), too_short),
				Error::<Test>::PhaseTooShort,
			);
			assert!(StoredPhaseDurations::<Test>::get().is_none());

			// Exactly the floor is accepted.
			let shortest = PhaseDurationValues { player_process: minimum, ..distinct_phases() };
			assert_ok!(Game::set_game_phases(RuntimeOrigin::root(), shortest.clone()));
			assert_eq!(StoredPhaseDurations::<Test>::get(), Some(shortest));
		});
	}

	#[test]
	fn override_propagates_to_game_scheduling() {
		new_test_ext().execute_with(|| {
			// Pick durations that are clearly distinguishable from the
			// chain-default `GamePhaseDurations` so the assertion below
			// would fail if `configured_phases()` ignored the override. Both derived times
			// differ from the ones the default produces (997 and 1_002).
			let phases = PhaseDurationValues {
				registration: 1,
				shuffle: 3,
				post_shuffle_margin: 2,
				reporting: 1,
				player_process: 3,
			};
			assert_ok!(Game::set_game_phases(RuntimeOrigin::root(), phases));

			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 1_000,
				rounds: 2,
				max_group_size: 3,
				..Default::default()
			};
			assert_ok!(Game::new_game(&schedule));

			let game = GameStorage::<Test>::get().expect("game exists");
			// With our overrides:
			//   registration_ends = game_play_time - shuffle - post_shuffle_margin = 995
			//   report_ends       = game_play_time + reporting                     = 1001
			assert_eq!(game.registration_ends, 995);
			assert_eq!(game.report_ends, 1_001);
		});
	}

	#[test]
	fn registration_phase_allows_override() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			put_game_in_state(GameState::Registration { next_player_index: 0 });

			let phases = distinct_phases();
			assert_ok!(Game::set_game_phases(RuntimeOrigin::root(), phases.clone()));
			assert_eq!(StoredPhaseDurations::<Test>::get(), Some(phases.clone()));
			System::assert_last_event(Event::<Test>::GamePhasesSet { phases }.into());
		});
	}

	#[test]
	fn shuffle_phase_rejects_override() {
		new_test_ext().execute_with(|| {
			put_game_in_state(GameState::Shuffle {
				step: ShuffleStep::Step1Insert { last_iteration: None },
			});
			assert_noop!(
				Game::set_game_phases(RuntimeOrigin::root(), distinct_phases()),
				Error::<Test>::InvalidGameState,
			);
		});
	}

	#[test]
	fn reporting_phase_rejects_override() {
		new_test_ext().execute_with(|| {
			put_game_in_state(GameState::Reporting { player_count: 0 });
			assert_noop!(
				Game::set_game_phases(RuntimeOrigin::root(), distinct_phases()),
				Error::<Test>::InvalidGameState,
			);
		});
	}

	#[test]
	fn player_process_phase_rejects_override() {
		new_test_ext().execute_with(|| {
			put_game_in_state(GameState::PlayerProcess {
				step: PlayerProcessStep::Step2ClearIndices,
			});
			assert_noop!(
				Game::set_game_phases(RuntimeOrigin::root(), distinct_phases()),
				Error::<Test>::InvalidGameState,
			);
		});
	}

	#[test]
	fn cancelling_phase_rejects_override() {
		new_test_ext().execute_with(|| {
			put_game_in_state(GameState::Cancelling {
				step: CancellingStep::Step2DrainPlayers { last_iteration: None },
			});
			assert_noop!(
				Game::set_game_phases(RuntimeOrigin::root(), distinct_phases()),
				Error::<Test>::InvalidGameState,
			);
		});
	}
}

mod airdrop {
	use super::*;
	use crate::Game as GameStorage;
	use codec::{Decode, Encode, MaxEncodedLen};
	use frame_support::traits::fungibles::{Inspect, Mutate, MutateHold};
	use indiv_pallet_airdrop::{
		types::{ActiveEvent, EventInfo, RegistrationEntry, Status},
		BigEndianU256, Events as AirdropEvents, Registrations as AirdropRegistrations,
		SupportedAssets as AirdropSupportedAssets, Winners as AirdropWinners,
	};
	use indiv_pallet_score::{AttendanceHistory, Participant, Recognition, Streak};
	use mock::AssetsWithHolder;
	use sp_core::sr25519::vrf::VrfSignature;

	fn dummy_vrf() -> VrfSignature {
		let bytes = vec![0u8; VrfSignature::max_encoded_len()];
		VrfSignature::decode(&mut &bytes[..]).expect("zero bytes decode to a VrfSignature")
	}

	/// The account variant with `n` dummy entries; the VRF signatures do not verify.
	fn account_proofs(
		n: u32,
	) -> crate::AirdropVrfs<<verifiable::mock::Mock as verifiable::GenerateVerifiable>::Proof> {
		crate::AirdropVrfs::Account(
			(0..n)
				.map(|_| dummy_vrf())
				.collect::<Vec<_>>()
				.try_into()
				.expect("n is bounded by MAX_GAME_AIRDROPS"),
		)
	}

	/// The alias variant with `n` default entries; the mock member service accepts any proof.
	fn alias_proofs(
		n: u32,
	) -> crate::AirdropVrfs<<verifiable::mock::Mock as verifiable::GenerateVerifiable>::Proof> {
		crate::AirdropVrfs::Alias {
			proofs: (0..n)
				.map(|_| Default::default())
				.collect::<Vec<_>>()
				.try_into()
				.expect("n is bounded by MAX_GAME_AIRDROPS"),
			ring_index: 0,
			revision: 0,
		}
	}

	fn force_recognition(player: AccountOrPerson<AccountId32>, recognition: Recognition) {
		force_participant(player, recognition, None);
	}

	fn force_participant(
		player: AccountOrPerson<AccountId32>,
		recognition: Recognition,
		last_attended_game: Option<u32>,
	) {
		let reached = matches!(
			recognition,
			Recognition::Recognized { .. } | Recognition::ExternallyRecognized
		);
		indiv_pallet_score::Participants::<Test>::insert(
			player,
			Participant {
				score: 0,
				streak: Streak::Attended(0),
				attendance_history: AttendanceHistory::default(),
				credit: 0,
				cashed_out: false,
				reached_personhood: reached,
				has_ever_reached_personhood: false,
				recognition,
				last_attended_game,
				attended_games_while_recognized: 0,
			},
		);
	}

	/// Make `account` a newly recognized player. The player is active so that it signs up with
	/// `sign_up_with_account`.
	fn force_newly_recognized(account: AccountId32) {
		let who = AccountOrPerson::Account(account);
		force_recognition(who.clone(), Recognition::Recognized { id: 0, newly_recognized: true });
		Players::<Test>::insert(
			who,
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
	}

	/// Disable the airdrop's prize asset so the next `T::Airdrop::schedule` call
	/// returns an error. The game pallet should swallow this error and still
	/// create the game.
	fn break_airdrop_schedule() {
		AirdropSupportedAssets::<Test>::remove(TEST_AIRDROP_ASSET_ID);
	}

	/// Mutate the status of an existing airdrop event in place.
	fn set_event_status(event_id: indiv_pallet_airdrop::types::EventId, status: Status) {
		AirdropEvents::<Test>::mutate(event_id, |maybe_event| {
			let event = maybe_event.as_mut().expect("event exists");
			event.status = status;
		});
	}

	/// Flip the airdrop events at indices `0..n` of `game_index` into `Status::Registering` so
	/// participation calls land.
	fn open_airdrop_events(game_index: GameIdx, n: u8) {
		for airdrop_index in 0..n {
			set_event_status(
				Game::airdrop_event_id(game_index, airdrop_index),
				Status::Registering { total_participants: 0 },
			);
		}
	}

	/// Register ALICE's sr25519 keypair and build a VRF signature bound to the event id of
	/// `game_index`'s airdrop at `airdrop_index`. Returns the public key and the signature.
	fn alice_event_vrf(
		game_index: GameIdx,
		airdrop_index: u8,
	) -> (sp_core::sr25519::Public, VrfSignature) {
		use sp_core::{crypto::VrfSecret, sr25519, Pair as _};
		let pair = sr25519::Pair::from_seed(b"alice_vrf_seed_____padding______");
		register_account_pubkey(ALICE, pair.public());
		let event_id = Game::airdrop_event_id(game_index, airdrop_index);
		let signature = pair.vrf_sign(
			&indiv_pallet_airdrop::vrf::transcript_for_event(&event_id, &pair.public())
				.into_sign_data(),
		);
		(pair.public(), signature)
	}

	/// The account variant with one entry per airdrop index `0..n`, each bound to its own event
	/// id.
	fn alice_airdrop_vrfs(
		game_index: GameIdx,
		n: u8,
	) -> crate::AirdropVrfs<<verifiable::mock::Mock as verifiable::GenerateVerifiable>::Proof> {
		crate::AirdropVrfs::Account(
			(0..n)
				.map(|airdrop_index| {
					let (_public, signature) = alice_event_vrf(game_index, airdrop_index);
					signature
				})
				.collect::<Vec<_>>()
				.try_into()
				.expect("n is bounded by MAX_GAME_AIRDROPS"),
		)
	}

	/// The slot ALICE's VRF resolves to for `game_index`'s airdrop at `airdrop_index`.
	fn alice_event_slot(game_index: GameIdx, airdrop_index: u8) -> BigEndianU256 {
		let (public, signature) = alice_event_vrf(game_index, airdrop_index);
		let event_id = Game::airdrop_event_id(game_index, airdrop_index);
		let entropy =
			indiv_pallet_airdrop::vrf::verify_and_extract_entropy(&public, &event_id, &signature)
				.expect("signature verifies");
		BigEndianU256::from(entropy)
	}

	/// Move the airdrop event at index 0 for `game_index` directly into `Status::Claiming` and
	/// stage a winning entry for `registrant` so a `claim_airdrop` call lands.
	fn stage_claim_for(game_index: GameIdx, registrant: RegistrationEntry<AccountId32>) {
		stage_claim_for_index(game_index, 0, registrant);
	}

	/// Move the airdrop event at `airdrop_index` for `game_index` directly into
	/// `Status::Claiming` and stage a winning entry for `registrant` so a `claim_airdrop` call
	/// lands.
	fn stage_claim_for_index(
		game_index: GameIdx,
		airdrop_index: u8,
		registrant: RegistrationEntry<AccountId32>,
	) {
		let event_id = Game::airdrop_event_id(game_index, airdrop_index);
		let info = EventInfo {
			product_name: Game::product_name(),
			prize: test_airdrop_prize(),
			registration_starts: 0,
			draw_time: 0,
			end_time: u64::MAX,
		};
		AirdropEvents::<Test>::insert(
			event_id,
			ActiveEvent {
				id: event_id,
				info,
				status: Status::Claiming {
					total_participants: 1,
					effective_winners: 1,
					claimed: 0,
				},
				source: None,
			},
		);
		AirdropWinners::<Test>::insert(event_id, &registrant, BigEndianU256::from([0u8; 32]));
		// Hold the prize amount on the pot so `do_claim`'s `release` succeeds.
		let pot = indiv_pallet_airdrop::Pallet::<Test>::airdrop_pot_id();
		let amount = test_airdrop_prize().asset_amount;
		<AssetsWithHolder as Mutate<AccountId32>>::mint_into(TEST_AIRDROP_ASSET_ID, &pot, amount)
			.expect("mint prize into pot");
		<AssetsWithHolder as MutateHold<AccountId32>>::hold(
			TEST_AIRDROP_ASSET_ID,
			&indiv_pallet_airdrop::HoldReason::Airdrop.into(),
			&pot,
			amount,
		)
		.expect("hold prize on pot");
	}

	#[test]
	fn new_game_schedules_airdrop_with_correct_timing_and_event_id() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			let now = <Test as crate::Config>::UnixTime::now().as_secs();
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			let event_id = Game::airdrop_event_id(game_index, 0);
			let event = AirdropEvents::<Test>::get(event_id).expect("event scheduled");
			assert_eq!(event.info.registration_starts, now);
			assert_eq!(event.info.draw_time, GameTimes::<Test>::game_play_time(&schedule) as u64);
			// end_time = draw_time + the schedule entry's `claim_window`.
			let game = GameStorage::<Test>::get().expect("game exists");
			assert_ne!(game.airdrops_scheduled, 0);
			assert_eq!(event.info.end_time, 10 + TEST_AIRDROP_CLAIM_WINDOW);
			// The schedule call carried the schedule's airdrop prize.
			assert_eq!(event.info.prize, test_airdrop_prize());
			assert_eq!(&event.info.product_name[..], b"dim2");
		});
	}

	#[test]
	fn airdrop_registration_opens_at_now_not_game_registration_start() {
		// The airdrop registration must open immediately when the game registration starts.
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 100,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			// `now` is set strictly before the game's registration phase starts, so the two
			// timestamps are distinct and the test can tell them apart.
			let now = 10;
			MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(now));
			// This is actually the latest time the game can start.
			let game_registration_start = GameTimes::<Test>::registration_start(&schedule);
			assert!(now < game_registration_start as u64);

			// The game is queued and the automation starts it. The `start_game` step picks up the
			// schedule and calls `new_game` itself.
			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![schedule.clone()]));
			advance_process();
			assert!(crate::Game::<Test>::get().is_some(), "automation started the game");
			assert!(GameSchedules::<Test>::get().is_empty(), "schedule consumed by automation");

			let game_index = GameIndex::<Test>::get();
			let event = AirdropEvents::<Test>::get(Game::airdrop_event_id(game_index, 0))
				.expect("event scheduled");
			// Airdrop registration opens at `now`.
			assert_eq!(event.info.registration_starts, now);
			// The draw still happens at game play time.
			assert_eq!(event.info.draw_time, schedule.game_play_time as u64);
		});
	}

	#[test]
	fn schedule_failure_does_not_fail_new_game() {
		new_test_ext().execute_with(|| {
			break_airdrop_schedule();
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			assert!(crate::Game::<Test>::exists());
			let game = GameStorage::<Test>::get().expect("game exists");
			// Scheduling was attempted but failed, so the event isn't in airdrop storage and
			// `airdrops_scheduled` is empty.
			assert_eq!(game.airdrops_scheduled, 0);
			assert!(AirdropEvents::<Test>::get(Game::airdrop_event_id(game.index, 0)).is_none());
		});
	}

	#[test]
	fn sign_up_with_empty_proof_when_schedule_failed_succeeds() {
		// If `new_game` fails to schedule the airdrop, `airdrops_scheduled` is 0. The check is
		// count-based, so a `Some` carrying zero VRFs matches and the sign-up succeeds (no
		// participate dispatch); the player is recorded in `Players` as usual.
		new_test_ext().execute_with(|| {
			break_airdrop_schedule();
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let event_id = Game::airdrop_event_id(GameIndex::<Test>::get(), 0);
			assert_ok!(sign_up_with_lite_invite_for_airdrops(ALICE, Some(account_proofs(0))));
			assert!(Players::<Test>::get(AccountOrPerson::Account(ALICE)).is_some());
			// No participate happened: nothing in `Registrations` for this event.
			assert!(AirdropRegistrations::<Test>::iter_prefix(event_id).next().is_none());
		});
	}

	#[test]
	fn sign_up_with_proof_when_schedule_failed_is_rejected() {
		// When scheduling failed (`airdrops_scheduled` is 0) a sign-up carrying airdrop VRFs is
		// rejected: the supplied VRF count does not match the scheduled count.
		new_test_ext().execute_with(|| {
			break_airdrop_schedule();
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			assert_noop!(
				sign_up_with_lite_invite_for_airdrops(ALICE, Some(account_proofs(1))),
				Error::<Test>::InvalidAirdropVrfCount
			);
		});
	}

	#[test]
	fn sign_up_with_account_proof_dispatches_participate_with_account() {
		use sp_core::{crypto::VrfSecret, sr25519, Pair as _};

		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let event_id = Game::airdrop_event_id(GameIndex::<Test>::get(), 0);

			// `participate_with_account` only accepts events in `Status::Registering`. The
			// game scheduled the event in `Scheduled`; flip it so the call lands.
			set_event_status(event_id, Status::Registering { total_participants: 0 });

			// Build a real sr25519 VRF signature for ALICE, bound to the event's own id.
			// Register the keypair's pubkey for ALICE so `AccountIdToPublic` resolves to the
			// pair we sign with.
			let pair = sr25519::Pair::from_seed(b"alice_vrf_seed_____padding______");
			register_account_pubkey(ALICE, pair.public());
			let signature = pair.vrf_sign(
				&indiv_pallet_airdrop::vrf::transcript_for_event(&event_id, &pair.public())
					.into_sign_data(),
			);

			assert_ok!(sign_up_with_lite_invite_for_airdrops(
				ALICE,
				Some(crate::AirdropVrfs::Account(vec![signature.clone()].try_into().unwrap()))
			));

			// The participate dispatch landed: a `Registrations` slot was inserted for ALICE
			// under the entropy that `do_participate_with_account` derived from the VRF.
			let entropy = indiv_pallet_airdrop::vrf::verify_and_extract_entropy(
				&pair.public(),
				&event_id,
				&signature,
			)
			.expect("signature verifies");
			let slot = indiv_pallet_airdrop::BigEndianU256::from(entropy);
			assert_eq!(
				AirdropRegistrations::<Test>::get(event_id, slot),
				Some(indiv_pallet_airdrop::types::RegistrationEntry::Account { account_id: ALICE }),
			);
		});
	}

	#[test]
	fn sign_up_with_alias_proof_dispatches_participate_with_alias() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let event_id = Game::airdrop_event_id(GameIndex::<Test>::get(), 0);
			set_event_status(event_id, Status::Registering { total_participants: 0 });

			let alias: Alias = [0xAA; 32];
			let stmt_account = id_to_account(0xA11A5);
			assert_ok!(Game::sign_up_with_alias(
				runtime_origin_for_alias(&alias),
				DEFAULT_IDENTIFIER_KEY,
				stmt_account.clone(),
				StatementSignature(stmt_account),
				Some(alias_proofs(1)),
			));

			// `MockAirdropMemberService::verify_membership` returns the blake2 of the
			// encoded participant_origin as the alias; look up that slot.
			let entry = RegistrationEntry::<AccountId32>::Alias { alias };
			let slot_alias: indiv_support::traits::Alias =
				sp_io::hashing::blake2_256(&entry.encode());
			let slot = BigEndianU256::from(slot_alias);
			assert_eq!(AirdropRegistrations::<Test>::get(event_id, slot), Some(entry));
		});
	}

	#[test]
	fn sign_up_rejects_alias_variant_for_non_recognized_player() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			assert_noop!(
				sign_up_with_lite_invite_for_airdrops(ALICE, Some(alias_proofs(1))),
				Error::<Test>::InvalidAirdropVrfVariantForRecognition,
			);
		});
	}

	#[test]
	fn sign_up_accepts_both_variants_for_newly_recognized_player() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			open_airdrop_events(game_index, 1);
			let event_id = Game::airdrop_event_id(game_index, 0);
			force_newly_recognized(ALICE);
			force_newly_recognized(BOB);

			assert_ok!(Game::sign_up_with_account(
				RuntimeOrigin::signed(ALICE),
				DEFAULT_IDENTIFIER_KEY,
				Some(alice_airdrop_vrfs(game_index, 1)),
			));
			assert_ok!(Game::sign_up_with_account(
				RuntimeOrigin::signed(BOB),
				DEFAULT_IDENTIFIER_KEY,
				Some(alias_proofs(1)),
			));
			let entries =
				AirdropRegistrations::<Test>::iter_prefix_values(event_id).collect::<Vec<_>>();
			assert_eq!(entries.len(), 2);
			for account_id in [ALICE, BOB] {
				assert!(entries.contains(&RegistrationEntry::Account { account_id }));
			}
		});
	}

	#[test]
	fn sign_up_rejects_account_variant_for_recognized_player() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			// Pre-recognized account player: in `Participants` as `Recognized { .. }` and in
			// `ArchivedPlayers` so the sign-up's onboard step is skipped.
			force_recognition(
				AccountOrPerson::Account(ALICE),
				Recognition::Recognized { id: 0, newly_recognized: false },
			);
			ArchivedPlayers::<Test>::insert(
				AccountOrPerson::Account(ALICE),
				ArchivedPlayer::Unkickable { first_game: 0 },
			);
			assert_noop!(
				sign_up_with_lite_invite_for_airdrops(ALICE, Some(account_proofs(1))),
				Error::<Test>::InvalidAirdropVrfVariantForRecognition,
			);
		});
	}

	// The airdrop entry is optional, also when the game schedules an airdrop.
	#[test]
	fn lite_invite_accepts_no_airdrop_with_a_scheduled_event() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));

			assert_ok!(sign_up_with_lite_invite(ALICE));

			assert!(Players::<Test>::contains_key(AccountOrPerson::Account(ALICE)));
			assert_eq!(AirdropRegistrations::<Test>::iter().count(), 0);
		});
	}

	#[test]
	fn sign_up_participate_failure_rolls_back() {
		// If the airdrop pallet rejects the participation, the whole sign-up must roll
		// back — no `Players` row should land. ALICE's sr25519 public key is registered so
		// `do_participate_with_account` reaches `verify_and_extract_entropy`, which then
		// rejects the dummy VRF signature with `InvalidVrfProof`.
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let event_id = Game::airdrop_event_id(GameIndex::<Test>::get(), 0);
			register_account_pubkey(ALICE, sp_core::sr25519::Public::from([1u8; 32]));
			assert_noop!(
				sign_up_with_lite_invite_for_airdrops(ALICE, Some(account_proofs(1))),
				indiv_pallet_airdrop::Error::<Test>::InvalidVrfProof,
			);
			assert!(Players::<Test>::get(AccountOrPerson::Account(ALICE)).is_none());
			// And the rejected proof left no registration behind in the airdrop pallet.
			assert!(AirdropRegistrations::<Test>::iter_prefix(event_id).next().is_none());
		});
	}

	#[test]
	fn claim_rejects_when_never_attended() {
		new_test_ext().execute_with(|| {
			force_participant(
				AccountOrPerson::Account(ALICE),
				Recognition::Recognized { id: 0, newly_recognized: false },
				None,
			);
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 1, 0, id_to_account(99)),
				Error::<Test>::NotEligibleForAirdrop,
			);
		});
	}

	#[test]
	fn claim_rejects_when_game_index_does_not_match_last_attended() {
		// Eligibility is `last_attended_game == Some(game_index)`. ALICE attended game 5;
		// claims for the previous (game 4) and the next (game 6) must both be rejected.
		new_test_ext().execute_with(|| {
			force_participant(
				AccountOrPerson::Account(ALICE),
				Recognition::Recognized { id: 0, newly_recognized: false },
				Some(5),
			);

			// Previous game.
			stage_claim_for(4, RegistrationEntry::Account { account_id: ALICE });
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 4, 0, id_to_account(99)),
				Error::<Test>::NotEligibleForAirdrop,
			);

			// Next game.
			stage_claim_for(6, RegistrationEntry::Account { account_id: ALICE });
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 6, 0, id_to_account(99)),
				Error::<Test>::NotEligibleForAirdrop,
			);

			// Sanity: claiming game 5 — the actual `last_attended_game` — succeeds.
			stage_claim_for(5, RegistrationEntry::Account { account_id: ALICE });
			assert_ok!(Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 5, 0, id_to_account(99)));
		});
	}

	#[test]
	fn claim_rejects_when_not_recognized() {
		new_test_ext().execute_with(|| {
			// Player attended game 1 but never reached recognition or personhood
			force_participant(AccountOrPerson::Account(ALICE), Recognition::NotRecognized, Some(1));
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 1, 0, id_to_account(99)),
				Error::<Test>::NotEligibleForAirdrop,
			);
		});
	}

	#[test]
	fn claim_succeeds_after_attended_account_vrf_signup() {
		// Account-based player who was NOT recognized at game start: they entered the
		// airdrop draw using the Account VRF variant of `sign_up_with_account_lite_invite`. They
		// later attended (so `last_attended_game == Some(game_index)`) and registered for
		// personhood (recognition flipped to `Recognized`); from this point they're eligible to
		// claim.
		use sp_core::{crypto::VrfSecret, sr25519, Pair as _};

		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			let event_id = Game::airdrop_event_id(game_index, 0);
			set_event_status(event_id, Status::Registering { total_participants: 0 });

			// Sign up with the Account VRF (player is `NotRecognized` at signup), bound to the
			// event's own id.
			let pair = sr25519::Pair::from_seed(b"alice_vrf_seed_____padding______");
			register_account_pubkey(ALICE, pair.public());
			let signature = pair.vrf_sign(
				&indiv_pallet_airdrop::vrf::transcript_for_event(&event_id, &pair.public())
					.into_sign_data(),
			);
			assert_ok!(sign_up_with_lite_invite_for_airdrops(
				ALICE,
				Some(crate::AirdropVrfs::Account(vec![signature].try_into().unwrap()))
			));

			// Player attended the game, then later acquired recognition via
			// `score::register`. We model both directly on the participant record.
			let who = AccountOrPerson::Account(ALICE);
			assert_ok!(indiv_pallet_score::Pallet::<Test>::set_attendance(&who, true, game_index));
			indiv_pallet_score::Participants::<Test>::mutate(&who, |maybe| {
				maybe.as_mut().unwrap().recognition =
					Recognition::Recognized { id: 0, newly_recognized: false };
			});

			// Stage the event as `Claiming` with ALICE as the sole winner, then claim.
			stage_claim_for(game_index, RegistrationEntry::Account { account_id: ALICE });
			assert_ok!(Game::claim_airdrop(
				RuntimeOrigin::signed(ALICE),
				game_index,
				0,
				id_to_account(99),
			));
			assert!(!AirdropWinners::<Test>::contains_key(
				event_id,
				RegistrationEntry::<AccountId32>::Account { account_id: ALICE },
			));
		});
	}

	#[test]
	fn claim_succeeds_after_attended_alias_vrf_signup() {
		// Account-based player who WAS already recognized at game start: they entered the
		// airdrop draw using the Alias VRF variant of `sign_up_with_account_lite_invite`. They
		// attended (so `last_attended_game == Some(game_index)`) and their recognition stayed
		// `Recognized`.
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			let event_id = Game::airdrop_event_id(game_index, 0);
			set_event_status(event_id, Status::Registering { total_participants: 0 });

			// Pre-recognized account player: in `Participants` as `Recognized { .. }` and in
			// `ArchivedPlayers` so the sign-up's onboard step is skipped.
			force_participant(
				AccountOrPerson::Account(ALICE),
				Recognition::Recognized { id: 0, newly_recognized: false },
				None,
			);
			ArchivedPlayers::<Test>::insert(
				AccountOrPerson::Account(ALICE),
				ArchivedPlayer::Unkickable { first_game: 0 },
			);

			// Sign up with the Alias VRF (only valid because the player is recognized).
			assert_ok!(sign_up_with_lite_invite_for_airdrops(ALICE, Some(alias_proofs(1))));

			// Player attended the game; recognition remains `Recognized`.
			assert_ok!(indiv_pallet_score::Pallet::<Test>::set_attendance(
				&AccountOrPerson::Account(ALICE),
				true,
				game_index,
			));

			stage_claim_for(game_index, RegistrationEntry::Account { account_id: ALICE });
			assert_ok!(Game::claim_airdrop(
				RuntimeOrigin::signed(ALICE),
				game_index,
				0,
				id_to_account(99),
			));
			assert!(!AirdropWinners::<Test>::contains_key(
				event_id,
				RegistrationEntry::<AccountId32>::Account { account_id: ALICE },
			));
		});
	}

	#[test]
	fn claim_succeeds_when_last_attended_externally_recognized() {
		new_test_ext().execute_with(|| {
			force_participant(
				AccountOrPerson::Account(ALICE),
				Recognition::ExternallyRecognized,
				Some(1),
			);
			stage_claim_for(1, RegistrationEntry::Account { account_id: ALICE });
			assert_ok!(Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 1, 0, id_to_account(99),));
			assert!(!AirdropWinners::<Test>::contains_key(
				Game::airdrop_event_id(1, 0),
				RegistrationEntry::<AccountId32>::Account { account_id: ALICE },
			));
		});
	}

	#[test]
	fn claim_forwards_account_registrant() {
		new_test_ext().execute_with(|| {
			force_participant(
				AccountOrPerson::Account(ALICE),
				Recognition::Recognized { id: 0, newly_recognized: false },
				Some(7),
			);
			stage_claim_for(7, RegistrationEntry::Account { account_id: ALICE });
			let beneficiary = id_to_account(123);
			let prize_amount = test_airdrop_prize().asset_amount;
			assert_ok!(Game::claim_airdrop(
				RuntimeOrigin::signed(ALICE),
				7,
				0,
				beneficiary.clone(),
			));
			// Account-registrant entry consumed.
			assert!(!AirdropWinners::<Test>::contains_key(
				Game::airdrop_event_id(7, 0),
				RegistrationEntry::<AccountId32>::Account { account_id: ALICE },
			));
			// Prize was paid to the beneficiary.
			assert_eq!(
				<Assets as Inspect<AccountId32>>::balance(TEST_AIRDROP_ASSET_ID, &beneficiary),
				prize_amount,
			);
		});
	}

	#[test]
	fn claim_person_origin_forwards_alias_registrant() {
		new_test_ext().execute_with(|| {
			let alias: Alias = [0xCC; 32];
			force_participant(
				AccountOrPerson::Person(alias),
				Recognition::ExternallyRecognized,
				Some(9),
			);
			stage_claim_for(9, RegistrationEntry::Alias { alias });
			let beneficiary = id_to_account(123);
			let prize_amount = test_airdrop_prize().asset_amount;
			assert_ok!(Game::claim_airdrop(
				runtime_origin_for_alias(&alias),
				9,
				0,
				beneficiary.clone(),
			));
			// Alias-registrant entry consumed.
			assert!(!AirdropWinners::<Test>::contains_key(
				Game::airdrop_event_id(9, 0),
				RegistrationEntry::<AccountId32>::Alias { alias },
			));
			assert_eq!(
				<Assets as Inspect<AccountId32>>::balance(TEST_AIRDROP_ASSET_ID, &beneficiary),
				prize_amount,
			);
		});
	}

	#[test]
	fn claim_succeeds_when_reached_personhood_without_register() {
		// Full game-flow test: ALICE plays games until she reaches personhood (her score
		// climbs over the personhood threshold). She never calls `score::register`, so
		// her `recognition` stays `NotRecognized` even though `reached_personhood` is
		// true. She must still be allowed to claim — the eligibility check is
		// `(recognized() || reached_personhood) && last_attended_game == Some(game_index)`.
		new_test_ext().execute_with(|| {
			let alice = AccountOrPerson::Account(ALICE);

			let mut schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 1,
				max_group_size: 2,
				..Default::default()
			};
			run_game_scenario(schedule.clone(), slice::from_ref(&alice), |_| {
				Some(vec![Default::default()].try_into().unwrap())
			});
			schedule.game_play_time += 10;
			while !Score::reached_personhood(&alice) {
				run_game_scenario(schedule.clone(), slice::from_ref(&alice), |_| {
					Some(vec![Default::default()].try_into().unwrap())
				});
				schedule.game_play_time += 10;
			}

			// ALICE reached personhood through play, attended her last game, but never
			// registered with the score pallet — so she is still `NotRecognized`.
			let last_game_index = GameIndex::<Test>::get();
			let p = indiv_pallet_score::Participants::<Test>::get(&alice).unwrap();
			assert!(p.reached_personhood);
			assert_eq!(p.last_attended_game, Some(last_game_index));
			assert!(matches!(p.recognition, Recognition::NotRecognized));

			// Stage an airdrop event in `Claiming` with ALICE as the pre-registered
			// winner, then claim — without ever having called `score::register`. The claim
			// must target the same game index ALICE last attended.
			let event_id = Game::airdrop_event_id(last_game_index, 0);
			stage_claim_for(last_game_index, RegistrationEntry::Account { account_id: ALICE });
			assert_ok!(Game::claim_airdrop(
				RuntimeOrigin::signed(ALICE),
				last_game_index,
				0,
				id_to_account(99),
			));
			assert!(!AirdropWinners::<Test>::contains_key(
				event_id,
				RegistrationEntry::<AccountId32>::Account { account_id: ALICE },
			));
		});
	}

	#[test]
	fn claim_rejected_for_cancelled_game() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 2,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			let event_id = Game::airdrop_event_id(game_index, 0);

			// Open airdrop registration and register ALICE as a participant while the
			// game is still in its Registration phase.
			MOCK_UNIX_TIME.with(|t| {
				*t.borrow_mut() =
					Duration::from_secs(GameTimes::<Test>::registration_start(&schedule) as u64)
			});
			assert_ok!(indiv_pallet_airdrop::Pallet::<Test>::start_registration_authorized(
				frame_system::RawOrigin::Authorized.into(),
				event_id,
				0,
			));

			let pair = sr25519::Pair::from_seed(b"alice_vrf_seed_____padding______");
			register_account_pubkey(ALICE, pair.public());
			let signature = pair.vrf_sign(
				&indiv_pallet_airdrop::vrf::transcript_for_event(&event_id, &pair.public())
					.into_sign_data(),
			);
			assert_ok!(sign_up_with_lite_invite_for_airdrops(
				ALICE,
				Some(crate::AirdropVrfs::Account(vec![signature].try_into().unwrap()))
			));

			// The game is still in Registration and the airdrop has one participant.
			assert!(matches!(
				GameStorage::<Test>::get().expect("game remains running").state,
				GameState::Registration { .. },
			));
			assert!(matches!(
				AirdropEvents::<Test>::get(event_id).expect("event registering").status,
				Status::Registering { total_participants: 1 },
			));

			// Make ALICE eligible to claim, so the rejection below is specifically due to
			// the cancelled (no-longer-claiming) airdrop rather than claim ineligibility.
			let alice = AccountOrPerson::Account(ALICE);
			indiv_pallet_score::PersonhoodThreshold::<Test>::put(1);
			assert_ok!(indiv_pallet_score::Pallet::<Test>::set_attendance(
				&alice, true, game_index
			));

			MOCK_UNIX_TIME.with(|t| {
				*t.borrow_mut() =
					Duration::from_secs(GameTimes::<Test>::game_play_time(&schedule) as u64)
			});
			assert_ok!(indiv_pallet_airdrop::Pallet::<Test>::close_registration_authorized(
				frame_system::RawOrigin::Authorized.into(),
				event_id,
				0,
			));
			// The draw waits for randomness produced after the close; advance the mock
			// source before capturing the entropy.
			advance_airdrop_randomness();
			assert_ok!(indiv_pallet_airdrop::Pallet::<Test>::capture_entropy_authorized(
				frame_system::RawOrigin::Authorized.into(),
				event_id,
				0,
			));
			assert_ok!(indiv_pallet_airdrop::Pallet::<Test>::draw_winners_authorized(
				frame_system::RawOrigin::Authorized.into(),
				event_id,
				0,
			));
			assert_ok!(indiv_pallet_airdrop::Pallet::<Test>::close_drawing_authorized(
				frame_system::RawOrigin::Authorized.into(),
				event_id,
				0,
			));
			assert!(matches!(
				AirdropEvents::<Test>::get(event_id).expect("event is claimable").status,
				Status::Claiming { total_participants: 1, effective_winners: 1, claimed: 0 },
			));
			assert!(AirdropWinners::<Test>::contains_key(
				event_id,
				RegistrationEntry::<AccountId32>::Account { account_id: ALICE },
			));
			assert_ok!(frame_support::storage::with_transaction(|| {
				frame_support::storage::TransactionOutcome::Rollback(Game::claim_airdrop(
					RuntimeOrigin::signed(ALICE),
					game_index,
					0,
					id_to_account(98),
				))
			}));

			// Cancelling the game cancels its airdrop.
			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));

			// The event was already `Claiming` with one winner drawn, so cancellation moves it to
			// `ClearingRegistrations` preserving the drawn winner count.
			assert!(matches!(
				AirdropEvents::<Test>::get(event_id)
					.expect("event is clearing after cancel")
					.status,
				Status::ClearingRegistrations {
					total_participants: 1,
					effective_winners: 1,
					claimed: 0,
					cleaned_registrations: 0,
				},
			));
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), game_index, 0, id_to_account(99)),
				indiv_pallet_airdrop::Error::<Test>::NotClaiming,
			);
		});
	}

	#[test]
	fn cancel_game_cancels_the_scheduled_airdrop() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let event_id = Game::airdrop_event_id(GameIndex::<Test>::get(), 0);
			// The airdrop event is scheduled but not yet started.
			assert!(matches!(
				AirdropEvents::<Test>::get(event_id).expect("event scheduled").status,
				Status::Scheduled,
			));
			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));
			// Cancelling a not-yet-started event drops it and releases its prize allocation.
			assert!(AirdropEvents::<Test>::get(event_id).is_none());
		});
	}

	#[test]
	fn new_game_schedules_the_airdrop_at_its_draw_offset() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let draw_offset = 86_400;
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: vec![GameAirdrop {
					draw_offset,
					claim_window: TEST_AIRDROP_CLAIM_WINDOW as u32,
					prize: test_airdrop_prize(),
				}]
				.try_into()
				.expect("one airdrop is within MAX_GAME_AIRDROPS"),
				tenure_claim_window: 0,
			};
			let now = <Test as crate::Config>::UnixTime::now().as_secs();
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			let game = GameStorage::<Test>::get().expect("game exists");
			assert_eq!(game.airdrops_scheduled, 1);

			let event_id = Game::airdrop_event_id(game_index, 0);
			let event = AirdropEvents::<Test>::get(event_id).expect("event scheduled");
			// Registration opens immediately, the draw happens at the airdrop's offset and the
			// claim window runs from the draw.
			let draw_time = 10 + draw_offset as u64;
			assert_eq!(event.info.registration_starts, now);
			assert_eq!(event.info.draw_time, draw_time);
			assert_eq!(event.info.end_time, draw_time + TEST_AIRDROP_CLAIM_WINDOW);
			assert_eq!(event.info.prize, test_airdrop_prize());
			System::assert_has_event(
				crate::Event::<Test>::AirdropScheduled { game_index, airdrop_index: 0, event_id }
					.into(),
			);
		});
	}

	#[test]
	fn new_game_with_empty_airdrops_schedules_no_event() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: Default::default(),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game = GameStorage::<Test>::get().expect("game exists");
			assert_eq!(game.airdrops_scheduled, 0);
			assert_eq!(indiv_pallet_airdrop::Events::<Test>::iter().count(), 0);
			// Neither success nor failure events: no scheduling was attempted.
			for record in System::events() {
				assert!(!matches!(
					record.event,
					RuntimeEvent::Game(
						crate::Event::<Test>::AirdropScheduled { .. } |
							crate::Event::<Test>::AirdropScheduleFailed { .. }
					),
				));
			}
		});
	}

	/// Occupy the event id of the airdrop of the upcoming game so its scheduling fails with
	/// `DuplicateEventId`, and return that foreign event's id.
	fn occupy_next_game_airdrop_event() -> indiv_pallet_airdrop::types::EventId {
		let next_game_index = GameIndex::<Test>::get() + 1;
		let occupied = Game::airdrop_event_id(next_game_index, 0);
		AirdropEvents::<Test>::insert(
			occupied,
			ActiveEvent {
				id: occupied,
				info: EventInfo {
					product_name: Game::product_name(),
					prize: test_airdrop_prize(),
					registration_starts: 0,
					draw_time: 1,
					end_time: 2,
				},
				status: Status::Scheduled,
				source: None,
			},
		);
		occupied
	}

	#[test]
	fn schedule_failure_emits_airdrop_schedule_failed() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let occupied = occupy_next_game_airdrop_event();

			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();

			// The game exists without its airdrop and reports the failure.
			let game = GameStorage::<Test>::get().expect("game exists");
			assert_eq!(game.airdrops_scheduled, 0);
			System::assert_has_event(
				crate::Event::<Test>::AirdropScheduleFailed {
					game_index,
					airdrop_index: 0,
					error: indiv_pallet_airdrop::Error::<Test>::DuplicateEventId.into(),
				}
				.into(),
			);

			// A sign-up registers into no event; the foreign event occupying the airdrop's id is
			// never touched.
			assert_ok!(sign_up_with_lite_invite_for_airdrops(ALICE, Some(account_proofs(0))));
			assert!(AirdropRegistrations::<Test>::iter_prefix(occupied).next().is_none());
		});
	}

	// An airdrop takes no withdrawal, so the entry of the first sign-up stays in the draw.
	#[test]
	fn an_unregistered_player_keeps_their_airdrop_entry() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			let event_id = Game::airdrop_event_id(game_index, 0);
			open_airdrop_events(game_index, 1);
			assert_ok!(sign_up_with_lite_invite_for_airdrops(
				ALICE,
				Some(alice_airdrop_vrfs(game_index, 1))
			));
			let slot = alice_event_slot(game_index, 0);

			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));
			assert!(AirdropRegistrations::<Test>::contains_key(event_id, slot));
		});
	}

	#[test]
	fn cancellation_only_touches_scheduled_airdrops() {
		new_test_ext().execute_with(|| {
			// The airdrop's id is occupied by a foreign event, so the game schedules no airdrop.
			let occupied = occupy_next_game_airdrop_event();
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));

			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));

			// The foreign event occupying the airdrop's id must not be cancelled with the game.
			assert!(matches!(
				AirdropEvents::<Test>::get(occupied).expect("foreign event untouched").status,
				Status::Scheduled,
			));
		});
	}

	#[test]
	fn shuffle_deadline_cancellation_cancels_the_airdrop() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();

			// Force the game into the shuffle phase and move time past the shuffle deadline.
			let deadline = GameStorage::<Test>::get().expect("game exists").shuffle_deadline;
			GameStorage::<Test>::mutate(|maybe_game| {
				maybe_game.as_mut().expect("game exists").state =
					GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } };
			});
			MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(deadline as u64 + 1));
			advance_process();

			assert!(matches!(
				GameStorage::<Test>::get().expect("game cancelling").state,
				GameState::Cancelling { .. },
			));
			assert!(AirdropEvents::<Test>::get(Game::airdrop_event_id(game_index, 0)).is_none());
		});
	}

	#[test]
	fn sign_up_fails_when_the_scheduled_event_is_not_accepting() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();

			// The event stays `Scheduled`, so it rejects the registration and the whole sign-up
			// fails.
			assert_noop!(
				sign_up_with_lite_invite_for_airdrops(
					ALICE,
					Some(alice_airdrop_vrfs(game_index, 1))
				),
				indiv_pallet_airdrop::Error::<Test>::NotAcceptingRegistrations,
			);
			assert!(Players::<Test>::get(AccountOrPerson::Account(ALICE)).is_none());
		});
	}

	#[test]
	fn sign_up_rejects_vrf_bound_to_another_event() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			open_airdrop_events(game_index, 1);

			// Entries are bound to their event: a VRF bound to the event id of airdrop index 1 must
			// be rejected when it is verified against the event of index 0.
			let (_public, signature_1) = alice_event_vrf(game_index, 1);
			let misbound = crate::AirdropVrfs::Account(vec![signature_1].try_into().unwrap());
			assert_noop!(
				sign_up_with_lite_invite_for_airdrops(ALICE, Some(misbound)),
				indiv_pallet_airdrop::Error::<Test>::InvalidVrfProof,
			);
		});
	}

	#[test]
	fn sign_up_rejects_vrf_count_mismatch() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			open_airdrop_events(game_index, 1);

			// No entry for one scheduled event: rejected before any verification.
			assert_noop!(
				sign_up_with_lite_invite_for_airdrops(ALICE, Some(account_proofs(0))),
				Error::<Test>::InvalidAirdropVrfCount,
			);
		});
	}

	#[test]
	fn sign_up_rejects_vrf_from_previous_game() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10,
				rounds: 2,
				max_group_size: 3,
				airdrops: test_airdrops(1),
				tenure_claim_window: 0,
			};
			// Game 1: ALICE prepares a VRF for its airdrop event but never signs up; the game
			// is cancelled and cleaned up.
			assert_ok!(Game::new_game(&schedule));
			let first_game_index = GameIndex::<Test>::get();
			let (_public, stale_signature) = alice_event_vrf(first_game_index, 0);
			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));
			advance_process();
			assert!(GameStorage::<Test>::get().is_none());

			// Game 2: the event id embeds the game index, so game 1's VRF is a replay and must
			// be rejected.
			assert_ok!(Game::new_game(&schedule));
			let game_index = GameIndex::<Test>::get();
			assert_ne!(game_index, first_game_index);
			open_airdrop_events(game_index, 1);
			assert_noop!(
				sign_up_with_lite_invite_for_airdrops(
					ALICE,
					Some(crate::AirdropVrfs::Account(vec![stale_signature].try_into().unwrap()))
				),
				indiv_pallet_airdrop::Error::<Test>::InvalidVrfProof,
			);

			// A VRF bound to the current game's event goes through.
			assert_ok!(sign_up_with_lite_invite_for_airdrops(
				ALICE,
				Some(alice_airdrop_vrfs(game_index, 1))
			));
		});
	}

	#[test]
	fn claim_airdrop_selects_event_by_index() {
		new_test_ext().execute_with(|| {
			let alice_entry = RegistrationEntry::<AccountId32>::Account { account_id: ALICE };
			force_participant(
				AccountOrPerson::Account(ALICE),
				Recognition::Recognized { id: 0, newly_recognized: false },
				Some(5),
			);

			// Index 0: claimable with a winning entry for ALICE.
			stage_claim_for_index(5, 0, alice_entry.clone());
			// Index 1: claimable, but ALICE is not among the winners.
			stage_claim_for_index(5, 1, alice_entry.clone());
			AirdropWinners::<Test>::remove(Game::airdrop_event_id(5, 1), &alice_entry);
			// Index 2: drawn later, still registering — claims are not open yet.
			stage_claim_for_index(5, 2, alice_entry.clone());
			set_event_status(
				Game::airdrop_event_id(5, 2),
				Status::Registering { total_participants: 1 },
			);

			// Index 3 was never scheduled.
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 5, 3, id_to_account(99)),
				indiv_pallet_airdrop::Error::<Test>::UnknownEvent,
			);
			// Winning the day-0 draw grants nothing for day 1.
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 5, 1, id_to_account(99)),
				indiv_pallet_airdrop::Error::<Test>::NoSuchWinner,
			);
			// Day 2 has not drawn yet.
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 5, 2, id_to_account(99)),
				indiv_pallet_airdrop::Error::<Test>::NotClaiming,
			);
			// The index ALICE actually won pays out.
			assert_ok!(Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 5, 0, id_to_account(99)));
		});
	}

	#[test]
	fn claim_each_won_airdrop_separately() {
		new_test_ext().execute_with(|| {
			let alice_entry = RegistrationEntry::<AccountId32>::Account { account_id: ALICE };
			force_participant(
				AccountOrPerson::Account(ALICE),
				Recognition::Recognized { id: 0, newly_recognized: false },
				Some(5),
			);
			stage_claim_for_index(5, 0, alice_entry.clone());
			stage_claim_for_index(5, 1, alice_entry.clone());

			let beneficiary = id_to_account(123);
			let prize_amount = test_airdrop_prize().asset_amount;
			assert_ok!(Game::claim_airdrop(
				RuntimeOrigin::signed(ALICE),
				5,
				0,
				beneficiary.clone()
			));
			assert_ok!(Game::claim_airdrop(
				RuntimeOrigin::signed(ALICE),
				5,
				1,
				beneficiary.clone()
			));
			assert_eq!(
				<Assets as Inspect<AccountId32>>::balance(TEST_AIRDROP_ASSET_ID, &beneficiary),
				2 * prize_amount,
			);
			// Both winning entries are consumed; a second claim on either index fails.
			assert_noop!(
				Game::claim_airdrop(RuntimeOrigin::signed(ALICE), 5, 0, beneficiary),
				indiv_pallet_airdrop::Error::<Test>::NoSuchWinner,
			);
		});
	}

	// The sign-up calls charge their exact weight up front from the call arguments: the
	// supplied variant picks the branch (account entries only verify for players that are not
	// recognized, alias entries only for recognized ones) and the entry count scales it. No
	// airdrops means the branch is unknown, so the worst case of both at zero entries is charged.
	#[test]
	fn sign_up_calls_charge_by_airdrop_variant_and_count() {
		use frame_support::dispatch::GetDispatchInfo;

		let charged = |call: crate::Call<Test>| call.get_dispatch_info().call_weight;

		assert_eq!(
			charged(Call::sign_up_with_account {
				identifier_key: DEFAULT_IDENTIFIER_KEY,
				airdrops: Some(account_proofs(1)),
			}),
			<MockWeightInfo as WeightInfo>::sign_up_with_account_not_recognized(1),
		);
		assert_eq!(
			charged(Call::sign_up_with_account {
				identifier_key: DEFAULT_IDENTIFIER_KEY,
				airdrops: Some(alias_proofs(1)),
			}),
			<MockWeightInfo as WeightInfo>::sign_up_with_account_recognized(1),
		);
		assert_eq!(
			charged(Call::sign_up_with_account {
				identifier_key: DEFAULT_IDENTIFIER_KEY,
				airdrops: None,
			}),
			<MockWeightInfo as WeightInfo>::sign_up_with_account_not_recognized(0)
				.max(<MockWeightInfo as WeightInfo>::sign_up_with_account_recognized(0)),
		);

		assert_eq!(
			charged(Call::sign_up_with_account_lite_invite {
				account: ALICE,
				identifier_key: DEFAULT_IDENTIFIER_KEY,
				airdrops: Some(account_proofs(1)),
			}),
			<MockWeightInfo as WeightInfo>::sign_up_with_account_lite_invite(1),
		);
		assert_eq!(
			charged(Call::sign_up_with_account_lite_invite {
				account: ALICE,
				identifier_key: DEFAULT_IDENTIFIER_KEY,
				airdrops: None,
			}),
			<MockWeightInfo as WeightInfo>::sign_up_with_account_lite_invite(0),
		);

		let stmt_account = id_to_account(0xA11A5);
		assert_eq!(
			charged(Call::sign_up_with_alias {
				identifier_key: DEFAULT_IDENTIFIER_KEY,
				statement_account: stmt_account.clone(),
				sig: StatementSignature(stmt_account),
				airdrops: Some(alias_proofs(1)),
			}),
			<MockWeightInfo as WeightInfo>::sign_up_with_alias(1),
		);
	}

	#[test]
	fn airdrop_id_derivation_matches_layout() {
		// The event id layout: 27-byte base, the airdrop index and the game index BE encoded.
		let event_id = Game::airdrop_event_id(7, 3);
		let mut expected = [0u8; 32];
		expected[0..27].copy_from_slice(b"pop:game:airdrop:          ");
		expected[27] = 3;
		expected[28..32].copy_from_slice(&7u32.to_be_bytes());
		assert_eq!(event_id, expected);

		// Sibling events differ only in the airdrop index byte; other games differ in the game
		// index bytes.
		assert_eq!(Game::airdrop_event_id(7, 4)[27], 4);
		assert_eq!(Game::airdrop_event_id(7, 4)[28..32], event_id[28..32]);
		assert_ne!(Game::airdrop_event_id(8, 3)[28..32], event_id[28..32]);
	}
}

/// Directly drives `shuffle_step_retrieve` in a tight loop within one block. Covers three
/// invariants the cache-resume optimization must preserve:
///   1. every seeded player from both `ShuffleRecognized` and `ShuffleNotRecognized` is consumed
///      exactly once across all rounds;
///   2. the recognized → not-recognized phase transition does not skip any not-recognized entries
///      (regression guard for the per-phase cache reset);
///   3. `PlayerToIndex` / `IndexToPlayer` end up consistent: each player's per-round index points
///      back at that player, and indices are assigned densely from 0.
#[test]
fn shuffle_step_retrieve_resumes_and_drains_both_phases() {
	new_test_ext().execute_with(|| {
		const ROUNDS: u8 = 3;
		const RECOGNIZED: u32 = 7;
		const NOT_RECOGNIZED: u32 = 5;
		let total = RECOGNIZED + NOT_RECOGNIZED;

		// Seed both maps for every round. Hashes are arbitrary but unique per
		// (round, player) so iteration order is well-defined under `Identity`.
		let mut expected: Vec<AccountOrPerson<AccountId32>> = Vec::new();
		for i in 0..RECOGNIZED {
			let player = AccountOrPerson::Account(id_to_account(i as u64));
			expected.push(player.clone());
			for round in 0..ROUNDS {
				let mut hash = [0u8; 32];
				hash[0] = round;
				hash[1..5].copy_from_slice(&i.to_be_bytes());
				crate::ShuffleRecognized::<Test>::insert(round, hash, &player);
			}
		}
		for i in 0..NOT_RECOGNIZED {
			let player = AccountOrPerson::Person(id_to_alias((RECOGNIZED + i) as u64));
			expected.push(player.clone());
			for round in 0..ROUNDS {
				let mut hash = [0xFFu8; 32];
				hash[0] = round;
				hash[1..5].copy_from_slice(&i.to_be_bytes());
				crate::ShuffleNotRecognized::<Test>::insert(round, hash, &player);
			}
		}

		// Drive the function to completion in this single block.
		let mut next_player_index: u32 = 0;
		let mut phase = ShuffleRetrievePhase::Recognized;
		let mut resume_cursors: Vec<Option<[u8; 32]>> = vec![None; usize::from(ROUNDS)];
		let mut transition_seen = false;
		loop {
			let was_recognized = matches!(phase, ShuffleRetrievePhase::Recognized);
			let res = crate::Pallet::<Test>::shuffle_step_retrieve(
				&mut next_player_index,
				&mut phase,
				&mut resume_cursors,
				ROUNDS,
			);
			if was_recognized && matches!(phase, ShuffleRetrievePhase::NotRecognized { .. }) {
				transition_seen = true;
				// On transition the cache must be reset so the not-recognized phase starts
				// from the prefix root rather than after a stale recognized key.
				assert!(
					resume_cursors.iter().all(|k| k.is_none()),
					"cache must be reset on recognized → not-recognized transition",
				);
			}
			if res == crate::StepResult::Finished {
				break;
			}
		}

		assert!(transition_seen, "test must exercise the phase transition");

		// `recognized_count` must capture exactly the number of recognized players. This is the
		// boundary `shuffle_step_compute_weights` relies on to derive vote weights arithmetically.
		let ShuffleRetrievePhase::NotRecognized { recognized_count } = phase else {
			panic!("retrieve must finish in the not-recognized phase");
		};
		assert_eq!(
			recognized_count, RECOGNIZED,
			"recognized_count must equal the number of recognized players",
		);

		// Index band invariant: in every round, indices `[0, recognized_count)` map to recognized
		// players and `[recognized_count, total)` to not-recognized ones. The first `RECOGNIZED`
		// entries of `expected` are the recognized players (seeded into `ShuffleRecognized`).
		let recognized_players = &expected[..RECOGNIZED as usize];
		for round in 0..ROUNDS {
			for idx in 0..total {
				let player = IndexToPlayer::<Test>::get((round, idx)).unwrap();
				assert_eq!(
					recognized_players.contains(&player),
					idx < recognized_count,
					"round {round} idx {idx}: recognized/not-recognized band mismatch",
				);
			}
		}

		// Both source maps must be fully drained.
		for round in 0..ROUNDS {
			assert_eq!(
				crate::ShuffleRecognized::<Test>::iter_prefix(round).count(),
				0,
				"ShuffleRecognized round {round} not fully drained",
			);
			assert_eq!(
				crate::ShuffleNotRecognized::<Test>::iter_prefix(round).count(),
				0,
				"ShuffleNotRecognized round {round} not fully drained",
			);
		}

		// Every seeded player must have an entry in `PlayerToIndex` with the right shape.
		for player in &expected {
			let indices =
				PlayerToIndex::<Test>::get(player).expect("seeded player must have indices");
			assert_eq!(indices.len(), usize::from(ROUNDS));
		}

		// `IndexToPlayer` must contain exactly `total` entries per round and round-trip
		// through `PlayerToIndex`.
		for round in 0..ROUNDS {
			for idx in 0..total {
				let player = IndexToPlayer::<Test>::get((round, idx)).unwrap_or_else(|| {
					panic!("missing IndexToPlayer entry for round {round} idx {idx}")
				});
				let player_indices =
					PlayerToIndex::<Test>::get(&player).expect("player must have indices");
				assert_eq!(
					player_indices[usize::from(round)],
					idx,
					"IndexToPlayer/PlayerToIndex disagree for round {round}",
				);
			}
			assert_eq!(
				IndexToPlayer::<Test>::iter().filter(|((r, _), _)| *r == round).count(),
				total as usize,
				"unexpected entry count in IndexToPlayer for round {round}",
			);
		}
	});
}

/// The mock configuration passes all integrity checks, including the block-fit assertion for
/// `report`. The test restores the default `MinGroupSize`, which `new_test_ext` lowers.
#[test]
fn integrity_test_passes() {
	new_test_ext().execute_with(|| {
		MinGroupSize::set(&2);
		<crate::Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

#[test]
#[should_panic(expected = "MinGroupSize must be non-zero")]
fn integrity_test_rejects_zero_min_group_size() {
	new_test_ext().execute_with(|| {
		MinGroupSize::set(&0);
		<crate::Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

/// The mock is not a testnet, so it rejects single-player groups.
#[test]
#[should_panic(expected = "MinGroupSize must be at least 2 outside a testnet")]
fn integrity_test_rejects_min_group_size_of_one() {
	new_test_ext().execute_with(|| {
		MinGroupSize::set(&1);
		<crate::Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

/// When `MinGroupSize` equals `MaxGroupSize`, no `max_group_size` is valid.
#[test]
#[should_panic(expected = "MinGroupSize must be less than MaxGroupSize")]
fn integrity_test_rejects_min_group_size_at_max() {
	new_test_ext().execute_with(|| {
		MinGroupSize::set(&<Test as Config>::MaxGroupSize::get());
		<crate::Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

/// A runtime shipping a shuffle below the floor fails at construction, rather than cancelling
/// every game it ever runs.
#[test]
#[should_panic(expected = "must be at least `MinStepPhaseDuration`")]
fn integrity_test_rejects_a_shuffle_below_the_floor() {
	new_test_ext().execute_with(|| {
		MockShuffleDuration::set(
			&(<<Test as Config>::MinStepPhaseDuration as Get<u32>>::get() - 1),
		);
		<crate::Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

/// A runtime shipping a player process below the floor fails at construction.
#[test]
#[should_panic(expected = "must be at least `MinStepPhaseDuration`")]
fn integrity_test_rejects_a_player_process_below_the_floor() {
	new_test_ext().execute_with(|| {
		MockPlayerProcessDuration::set(
			&(<<Test as Config>::MinStepPhaseDuration as Get<u32>>::get() - 1),
		);
		<crate::Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

/// A lite person invites themselves, i.e. the account they bound to their alias in the score
/// context, to play the game.
mod sign_up_with_account_lite_invite {
	use super::*;
	use frame_support::dispatch::{DispatchResultWithPostInfo, Pays};
	use sp_runtime::DispatchError;
	use sp_statement_store::{get_allowance, StatementAllowance};

	/// The lite person's alias in the score context.
	const LITE_ALIAS: Alias = [7u8; 32];
	/// The account the lite person plays with, e.g. a product key.
	const PRODUCT_KEY: AccountId32 = AccountId32::new(*b"product_key_____________________");

	fn game_schedule(game_play_time: u32) -> GameSchedule<u32, u128> {
		GameSchedule::<u32, u128> {
			game_play_time,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		}
	}

	/// Start a game and return its index. Its registration phase is open, as
	/// `sign_up_with_account_lite_invite` requires.
	fn start_game(game_play_time: u32) -> u32 {
		assert_ok!(Game::new_game(&game_schedule(game_play_time)));
		crate::Game::<Test>::get().expect("a game is ongoing").index
	}

	/// A lite invite of `account` by the lite person of `LITE_ALIAS`.
	fn lite_invite(account: AccountId32) -> DispatchResultWithPostInfo {
		Game::sign_up_with_account_lite_invite(
			runtime_origin_for_lite_alias(&LITE_ALIAS),
			account,
			DEFAULT_IDENTIFIER_KEY,
			None,
		)
	}

	/// A lite person signs their designated account up for free: it is registered for the ongoing
	/// game with an invited credibility, the statement allowance is granted once, and the account
	/// goes on to attend the game.
	#[test]
	fn lite_person_signs_up_and_plays() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let player = AccountOrPerson::Account(PRODUCT_KEY);

			assert_eq!(get_allowance(PRODUCT_KEY), StatementAllowance::default());

			run_game_scenario_with_phase(
				game_schedule(10),
				|| {
					let game_index = crate::Game::<Test>::get().expect("a game is ongoing").index;
					let post_info =
						lite_invite(PRODUCT_KEY).expect("the lite alias can lite invite");

					assert_eq!(post_info.pays_fee, Pays::No);
					assert_eq!(LiteInvites::<Test>::get(LITE_ALIAS), Some(PRODUCT_KEY));
					System::assert_has_event(
						Event::<Test>::LiteInvited { player: PRODUCT_KEY }.into(),
					);
					let player_info =
						Players::<Test>::get(&player).expect("the account is a player");
					assert!(player_info.is_registered());
					assert!(matches!(player_info.credibility, PlayerCredibility::Invited));
					assert_eq!(player_info.first_game, game_index);
					assert!(indiv_pallet_score::Participants::<Test>::contains_key(&player));
					assert_eq!(get_allowance(PRODUCT_KEY), PlayerStatementLimit::get());
				},
				|| {
					assert_ok!(Game::report(
						RuntimeOrigin::signed(PRODUCT_KEY),
						vec![BoundedVec::new()].try_into().unwrap()
					));
				},
			);

			assert_eq!(get_allowance(PRODUCT_KEY), PlayerStatementLimit::get());
			assert!(!ArchivedPlayers::<Test>::contains_key(&player));
			let score = indiv_pallet_score::Participants::<Test>::get(&player)
				.expect("the account is a participant")
				.score;
			assert!(score > 0, "the account attended the game it played for free");
		});
	}

	/// The call needs a game whose registration is still open, as any sign-up does: with no game,
	/// past the registration deadline, or past the registration phase, nothing is created.
	#[test]
	fn lite_invite_needs_an_open_registration_phase() {
		new_test_ext().execute_with(|| {
			// No game at all.
			let error = lite_invite(PRODUCT_KEY).expect_err("no game is ongoing");
			assert_eq!(error.error, Error::<Test>::NoGame.into());
			assert_eq!(error.post_info.pays_fee, Pays::Yes);

			// A game whose registration deadline has passed. BOB plays it so it is not cancelled
			// for lack of players.
			let schedule = game_schedule(10);
			assert_ok!(Game::new_game(&schedule));
			assert_ok!(sign_up_with_lite_invite(BOB));
			let registration_ends = GameTimes::<Test>::registration_end(&schedule);
			MOCK_UNIX_TIME
				.with(|t| *t.borrow_mut() = Duration::from_secs((registration_ends + 1) as u64));
			assert_noop!(lite_invite(PRODUCT_KEY), Error::<Test>::NoRegistration);

			// A game past its registration phase.
			advance_process(); // registration to shuffle
			advance_process(); // shuffle to report
			assert_noop!(lite_invite(PRODUCT_KEY), Error::<Test>::NoRegistration);
			assert!(!Players::<Test>::contains_key(AccountOrPerson::Account(PRODUCT_KEY)));
			assert!(!LiteInvites::<Test>::contains_key(LITE_ALIAS));
		});
	}

	/// A game that left its registration state accepts no lite invite, also before the
	/// registration deadline.
	#[test]
	fn lite_invite_needs_the_registration_state() {
		new_test_ext().execute_with(|| {
			start_game(10);
			// The game steps leave the registration state only after the deadline, so the test
			// sets the state.
			crate::Game::<Test>::mutate(|game| {
				game.as_mut().expect("a game is ongoing").state =
					GameState::Reporting { player_count: 0 };
			});

			assert_noop!(lite_invite(PRODUCT_KEY), Error::<Test>::NoRegistration);
		});
	}

	/// The score pallet onboards an account once. An account that is a score participant
	/// without being a player is therefore not signed up.
	#[test]
	fn already_onboarded_account_cannot_be_invited() {
		new_test_ext().execute_with(|| {
			start_game(10);
			assert_ok!(indiv_pallet_score::Pallet::<Test>::onboard_for_recognition(&PRODUCT_KEY));

			assert_noop!(
				lite_invite(PRODUCT_KEY),
				indiv_pallet_score::Error::<Test>::AlreadyParticipating
			);
		});
	}

	/// An archived account is signed up again for free, as a fresh invited player of the new game,
	/// and its statement allowance is granted again.
	#[test]
	fn archived_account_is_signed_up_again() {
		new_test_ext().execute_with(|| {
			let player = AccountOrPerson::Account(PRODUCT_KEY);
			let mut first_game = 0;

			// The account plays its first game but doesn't report, so it is absent, its score
			// stays zero and it gets archived.
			run_game_scenario_with_phase(
				game_schedule(10),
				|| {
					assert_ok!(lite_invite(PRODUCT_KEY));
					first_game = Players::<Test>::get(&player).expect("player").first_game;
				},
				|| {},
			);
			assert!(ArchivedPlayers::<Test>::contains_key(&player));
			assert!(!Players::<Test>::contains_key(&player));
			assert_eq!(get_allowance(PRODUCT_KEY), StatementAllowance::default());

			// The lite person signs the same account up for the next game, which becomes the game
			// it is eligible from, as for any account signing up with an invite.
			let next_game = start_game(30);
			assert_ne!(next_game, first_game);
			assert_ok!(lite_invite(PRODUCT_KEY));
			assert!(!ArchivedPlayers::<Test>::contains_key(&player));
			let player_info = Players::<Test>::get(&player).expect("the account is a player again");
			assert!(player_info.is_registered());
			assert!(matches!(player_info.credibility, PlayerCredibility::Invited));
			assert_eq!(player_info.first_game, next_game);
			assert_eq!(get_allowance(PRODUCT_KEY), PlayerStatementLimit::get());
		});
	}

	/// An account that unregisters stays a player and cannot sign up again for the game, with a
	/// lite invite or with `sign_up_with_account`.
	#[test]
	fn lite_invited_account_that_unregisters_cannot_sign_up_again() {
		new_test_ext().execute_with(|| {
			start_game(10);
			assert_ok!(lite_invite(PRODUCT_KEY));
			assert_ok!(Game::unregister(RuntimeOrigin::signed(PRODUCT_KEY)));

			let error = lite_invite(PRODUCT_KEY).expect_err("the account is still a player");
			assert_eq!(error.error, Error::<Test>::UseInviteButAlreadyPlaying.into());

			assert_noop!(
				Game::sign_up_with_account(
					RuntimeOrigin::signed(PRODUCT_KEY),
					DEFAULT_IDENTIFIER_KEY,
					None,
				),
				Error::<Test>::UnregisteredFromGame
			);
			assert_eq!(get_allowance(PRODUCT_KEY), PlayerStatementLimit::get());
		});
	}

	/// A live player must use `sign_up_with_account`: a lite invite while already playing is
	/// rejected, and pays a fee.
	#[test]
	fn lite_invite_of_a_playing_account_fails() {
		new_test_ext().execute_with(|| {
			start_game(10);
			assert_ok!(lite_invite(PRODUCT_KEY));

			let error = lite_invite(PRODUCT_KEY).expect_err("the account is already a player");
			assert_eq!(error.error, Error::<Test>::UseInviteButAlreadyPlaying.into());
			assert_eq!(error.post_info.pays_fee, Pays::Yes);
		});
	}

	/// An account that attended a game stays an active player. A lite invite for the next game is
	/// rejected, even though the account has not signed up for that game yet.
	#[test]
	fn lite_invite_of_an_active_player_fails_in_the_next_game() {
		new_test_ext().execute_with(|| {
			run_game_scenario_with_phase(
				game_schedule(10),
				|| {
					assert_ok!(lite_invite(PRODUCT_KEY));
				},
				|| {
					assert_ok!(Game::report(
						RuntimeOrigin::signed(PRODUCT_KEY),
						vec![BoundedVec::new()].try_into().unwrap()
					));
				},
			);

			start_game(25);
			let player_info = Players::<Test>::get(AccountOrPerson::Account(PRODUCT_KEY))
				.expect("the account is an active player");
			assert_eq!(player_info.registration, PlayerRegistration::NotRegistered);
			assert_noop!(lite_invite(PRODUCT_KEY), Error::<Test>::UseInviteButAlreadyPlaying);
		});
	}

	/// A lite person invites one account ever: another account bound to the same alias is rejected,
	/// even once the first one stopped playing.
	#[test]
	fn another_account_is_never_invitable() {
		new_test_ext().execute_with(|| {
			let first_player = AccountOrPerson::Account(PRODUCT_KEY);
			start_game(10);
			assert_ok!(lite_invite(PRODUCT_KEY));

			// The lite person names another account, but their alias is already recorded with the
			// first one.
			let error = lite_invite(BOB).expect_err("another account was invited");
			assert_eq!(error.error, Error::<Test>::AnotherAccountInvited.into());
			assert_eq!(error.post_info.pays_fee, Pays::Yes);

			// The first account leaves the game, which is only possible once it is not registered
			// for a game, so the game is cancelled first for lack of other players.
			MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(100));
			for _ in 0..6 {
				advance_process();
			}
			assert_ok!(Game::offboard(RuntimeOrigin::signed(PRODUCT_KEY)));
			assert!(!Players::<Test>::contains_key(&first_player));

			// The new account is still not invitable, and the recorded one is unchanged.
			start_game(200);
			assert_noop!(lite_invite(BOB), Error::<Test>::AnotherAccountInvited);
			assert_eq!(LiteInvites::<Test>::get(LITE_ALIAS), Some(PRODUCT_KEY));
		});
	}

	/// An account already used as the statement account of a person cannot be signed up, as
	/// statement accounts and players must not overlap.
	#[test]
	fn statement_account_cannot_be_invited() {
		new_test_ext().execute_with(|| {
			StmtAccountToAlias::<Test>::insert(PRODUCT_KEY, [1u8; 32]);
			start_game(10);

			assert_noop!(lite_invite(PRODUCT_KEY), Error::<Test>::StatementAccountAlreadyInUse);
		});
	}

	/// Only a lite alias in the score context can lite invite: a signed origin, a person's alias
	/// and a lite alias in another context are all rejected.
	#[test]
	fn only_a_lite_alias_in_the_score_context_can_lite_invite() {
		new_test_ext().execute_with(|| {
			start_game(10);
			let invite = |origin| {
				Game::sign_up_with_account_lite_invite(
					origin,
					PRODUCT_KEY,
					DEFAULT_IDENTIFIER_KEY,
					None,
				)
			};

			// A signed origin is not a lite alias.
			assert_noop!(invite(RuntimeOrigin::signed(PRODUCT_KEY)), DispatchError::BadOrigin);

			// A personal alias, i.e. a full person, is not a lite alias either. They sign up with
			// `sign_up_with_alias`.
			assert_noop!(invite(runtime_origin_for_alias(&LITE_ALIAS)), DispatchError::BadOrigin);

			// A lite alias in another context than the score context is not accepted.
			assert_noop!(
				invite(runtime_origin_for_lite_alias_in_context(
					&LITE_ALIAS,
					&lite_people_auth_context()
				)),
				DispatchError::BadOrigin
			);

			assert!(LiteInvites::<Test>::iter().next().is_none());
			assert!(Players::<Test>::iter().next().is_none());
		});
	}
}

mod game_steps {
	use super::*;
	use frame_support::{
		dispatch::GetDispatchInfo,
		storage::{with_transaction, TransactionOutcome},
		traits::Authorize,
		weights::WeightMeter,
	};
	use indiv_support::{
		traits::{RingMembersState, RingMutationMode},
		tx_priority,
		weight_budget::OcwWeightBudget,
	};
	use sp_runtime::{
		traits::Dispatchable,
		transaction_validity::{TransactionSource, TransactionValidityError},
		DispatchError, Weight,
	};

	/// Game 1 in the given state, with a group of three and one round.
	fn put_game(state: GameState<AccountId32>, shuffle_deadline: u32) {
		GameIndex::<Test>::put(1);
		crate::Game::<Test>::put(GameInfo {
			index: 1,
			registration_ends: 100,
			shuffle_deadline,
			game_date: 150,
			report_ends: 300,
			state,
			max_group_size: 3,
			rounds: 1,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		});
	}

	fn set_time(secs: u64) {
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(secs));
	}

	fn not_due() -> TransactionValidityError {
		InvalidTransaction::Custom(AuthorizeInvalidity::NotDue as u8).into()
	}

	fn wrong_game() -> TransactionValidityError {
		InvalidTransaction::Custom(AuthorizeInvalidity::WrongGame as u8).into()
	}

	fn not_local() -> TransactionValidityError {
		InvalidTransaction::Custom(AuthorizeInvalidity::TransactionNotLocal as u8).into()
	}

	/// A game with one signed-up player, then forced into `state`. Returns the game index.
	fn one_player_game(max_group_size: u32, state: GameState<AccountId32>) -> GameIdx {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 1000,
			rounds: 1,
			max_group_size,
			airdrops: Default::default(),
			tenure_claim_window: 0,
		};
		assert_ok!(Game::new_game(&schedule));
		assert_ok!(sign_up_with_lite_invite(ALICE));
		crate::Game::<Test>::mutate(|game| game.as_mut().expect("game in storage").state = state);
		GameIndex::<Test>::get()
	}

	/// Dispatches the step `call` with the authorized origin and checks its post-dispatch info.
	/// `expected` is charged and is below the declared weight. No fee is paid.
	fn assert_step_charges(call: Call<Test>, expected: Weight) {
		let declared = call.get_dispatch_info().call_weight;
		let post = RuntimeCall::from(call)
			.dispatch(frame_system::RawOrigin::Authorized.into())
			.expect("the step runs");
		assert_eq!(post.actual_weight, Some(expected));
		assert!(expected.all_lt(declared), "{expected:?} must be below {declared:?}");
		assert_eq!(post.pays_fee, Pays::No);
	}

	/// Dispatches the metered step `call` and checks its refund. `inner` is the step function
	/// the call wraps. The charge must equal what `inner` meters on the same state plus the
	/// call's base.
	fn assert_metered_step_refunds(call: Call<Test>, inner: impl FnOnce(&mut WeightMeter)) {
		assert_eq!(
			call.get_dispatch_info().call_weight,
			OcwWeightBudget::from_normal_max::<Test>().weight()
		);
		// The inner step runs on a rolled-back copy of the state. The call below therefore sees
		// the same state.
		let mut meter = WeightMeter::new();
		let _ = with_transaction(|| -> TransactionOutcome<Result<(), DispatchError>> {
			inner(&mut meter);
			TransactionOutcome::Rollback(Ok(()))
		});
		let inner_cost = meter.consumed();
		assert!(!inner_cost.is_zero(), "the inner step must meter its work");
		assert_step_charges(call, inner_cost.saturating_add(MockWeightInfo::game_step_base()));
	}

	#[test]
	fn the_offchain_worker_submits_the_due_step_and_nothing_when_idle() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			clear_pool();

			// No game and no schedule: nothing is due.
			<Game as OffchainWorker<u64>>::offchain_worker(1);
			assert!(submitted_calls().is_empty());

			// A schedule makes `start_game` due.
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 100,
				rounds: 1,
				max_group_size: 3,
				..Default::default()
			};
			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![schedule]));
			<Game as OffchainWorker<u64>>::offchain_worker(1);
			assert_eq!(
				submitted_calls(),
				vec![RuntimeCall::Game(Call::start_game { discriminator: 1 })]
			);

			// The submitted step is valid and opens the game.
			dispatch_next_step();
			assert_eq!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Registration { next_player_index: 0 }
			);
		});
	}

	#[test]
	fn the_offchain_worker_waits_for_the_score_session_until_the_shuffle_deadline() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			clear_pool();

			indiv_pallet_members::RingsState::<Test>::insert(
				PEOPLE_MEMBER_IDENTIFIER,
				RingMembersState { mode: RingMutationMode::Mutating(u8::MAX) },
			);
			assert!(!indiv_pallet_score::Pallet::<Test>::can_start_attendance_report_session());
			put_game(
				GameState::Shuffle { step: ShuffleStep::Step4AwaitSession { player_count: 0 } },
				200,
			);
			set_time(150);

			// The step stays due on chain. Only its submission is skipped.
			<Game as OffchainWorker<u64>>::offchain_worker(1);
			assert!(submitted_calls().is_empty());
			assert_eq!(Game::next_step(), Some(NextStep::AdvanceShuffle));

			// Past the shuffle deadline the step is submitted. It cancels the game.
			set_time(201);
			<Game as OffchainWorker<u64>>::offchain_worker(1);
			assert_eq!(
				submitted_calls(),
				vec![RuntimeCall::Game(Call::advance_shuffle { game_index: 1, discriminator: 1 })]
			);
			dispatch_next_step();
			assert!(matches!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Cancelling { .. }
			));
		});
	}

	#[test]
	fn step_is_valid_only_when_due_for_the_current_game() {
		new_test_ext().execute_with(|| {
			put_game(GameState::Registration { next_player_index: 0 }, 200);
			let authorize = |call: Call<Test>| {
				call.authorize(TransactionSource::Local).expect("the call is authorized")
			};
			let end_registration = |game_index, discriminator| Call::<Test>::end_registration {
				game_index,
				discriminator,
			};

			// The registration deadline has not passed.
			assert_eq!(authorize(end_registration(1, 0)), Err(not_due()));

			set_time(100);
			// Another game, older or newer.
			assert_eq!(authorize(end_registration(0, 0)), Err(wrong_game()));
			assert_eq!(authorize(end_registration(2, 0)), Err(wrong_game()));
			// Another step of the current game.
			assert_eq!(
				authorize(Call::<Test>::advance_shuffle { game_index: 1, discriminator: 0 }),
				Err(not_due())
			);

			// The due step is valid from a local source.
			let (validity, refund) = authorize(end_registration(1, 0)).expect("the step is due");
			assert_eq!(refund, Weight::zero());
			assert_eq!(
				validity.provides,
				vec![("indiv-pallet-game", (NextStep::EndRegistration as u8, 1u32)).encode()]
			);
			assert_eq!(validity.priority, tx_priority::PROTOCOL_LIVENESS);
			assert!(!validity.propagate);
			// The discriminator does not change the tag.
			assert_eq!(authorize(end_registration(1, 7)).unwrap().0.provides, validity.provides);

			// A `start_game` step is tagged with the index the new game takes.
			crate::Game::<Test>::kill();
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 1000,
				rounds: 1,
				max_group_size: 3,
				..Default::default()
			};
			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![schedule]));
			let (validity, _) =
				authorize(Call::<Test>::start_game { discriminator: 0 }).expect("the step is due");
			assert_eq!(
				validity.provides,
				vec![("indiv-pallet-game", (NextStep::StartGame as u8, 2u32)).encode()]
			);
		});
	}

	#[test]
	fn step_from_an_external_source_rejected() {
		new_test_ext().execute_with(|| {
			// Game 1 in registration and its deadline has passed, so `end_registration` is due.
			put_game(GameState::Registration { next_player_index: 0 }, 200);
			set_time(100);
			let end_registration =
				Call::<Test>::end_registration { game_index: 1, discriminator: 0 };

			// The due step is rejected from an external source.
			assert_eq!(
				end_registration.authorize(TransactionSource::External),
				Some(Err(not_local()))
			);

			// Local and in-block sources are accepted.
			for source in [TransactionSource::Local, TransactionSource::InBlock] {
				assert!(end_registration.authorize(source).unwrap().is_ok());
			}
		});
	}

	#[test]
	fn start_game_is_not_due_with_a_game_or_without_a_schedule() {
		new_test_ext().execute_with(|| {
			let start_game = Call::<Test>::start_game { discriminator: 0 };
			// Nothing scheduled.
			assert_eq!(start_game.authorize(TransactionSource::Local), Some(Err(not_due())));

			// A schedule, but a game is ongoing.
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 1000,
				rounds: 1,
				max_group_size: 3,
				..Default::default()
			};
			assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![schedule]));
			put_game(GameState::Registration { next_player_index: 0 }, 200);
			assert_eq!(start_game.authorize(TransactionSource::Local), Some(Err(not_due())));
		});
	}

	#[test]
	fn end_reporting_is_due_early_once_no_attendance_is_pending() {
		new_test_ext().execute_with(|| {
			let end_reporting = Call::<Test>::end_reporting { game_index: 1, discriminator: 0 };
			// Before `report_ends`, with one attendance still pending.
			put_game(GameState::Reporting { player_count: 1 }, 200);
			crate::Game::<Test>::mutate(|game| game.as_mut().unwrap().pending_attendance = 1);
			set_time(200);
			assert_eq!(end_reporting.authorize(TransactionSource::Local), Some(Err(not_due())));

			// No attendance pending, but the game has not started.
			crate::Game::<Test>::mutate(|game| game.as_mut().unwrap().pending_attendance = 0);
			set_time(149);
			assert_eq!(Game::next_step(), None);
			assert_eq!(end_reporting.authorize(TransactionSource::Local), Some(Err(not_due())));

			// The game has started.
			set_time(150);
			assert_eq!(Game::next_step(), Some(NextStep::EndReporting));
			assert!(end_reporting.authorize(TransactionSource::Local).unwrap().is_ok());
		});
	}

	#[test]
	fn the_offchain_worker_submits_the_shuffle_once_the_session_is_available() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			clear_pool();
			assert!(indiv_pallet_score::Pallet::<Test>::can_start_attendance_report_session());
			put_game(
				GameState::Shuffle { step: ShuffleStep::Step4AwaitSession { player_count: 1 } },
				200,
			);
			set_time(150);

			<Game as OffchainWorker<u64>>::offchain_worker(1);
			assert_eq!(
				submitted_calls(),
				vec![RuntimeCall::Game(Call::advance_shuffle { game_index: 1, discriminator: 1 })]
			);
		});
	}

	#[test]
	fn the_offchain_worker_waits_for_credit_buffer_space() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			clear_pool();
			// One player, whose worst case with a group of three and one round is two attestation
			// credits plus one credit per tenure threshold.
			let game_index = one_player_game(
				3,
				GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers {
						last_iteration: None,
						player_count: 1,
					},
				},
			);
			let max_credits = 2 + MaxTenureThresholds::get();
			// The buffer is one credit short of the worst case.
			MockCreditCapacity::set(&(max_credits - 1));

			// The step stays due on chain. Only its submission is skipped.
			<Game as OffchainWorker<u64>>::offchain_worker(1);
			assert!(submitted_calls().is_empty());
			assert_eq!(Game::next_step(), Some(NextStep::ProcessPlayers));

			// Submitted by someone else, the step makes no progress and charges its base cost.
			assert_step_charges(
				Call::<Test>::process_players { game_index, discriminator: 0 },
				MockWeightInfo::player_process_step1()
					.saturating_add(MockWeightInfo::game_step_base()),
			);
			assert!(matches!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers { last_iteration: None, .. },
				}
			));

			// A committed tree frees the buffer and the step is submitted.
			MockCreditCapacity::set(&max_credits);
			<Game as OffchainWorker<u64>>::offchain_worker(1);
			assert_eq!(
				submitted_calls(),
				vec![RuntimeCall::Game(Call::process_players { game_index, discriminator: 1 })]
			);
		});
	}

	#[test]
	fn advance_shuffle_refunds_the_unused_budget() {
		new_test_ext().execute_with(|| {
			let game_index = one_player_game(
				2,
				GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } },
			);
			assert_metered_step_refunds(
				Call::<Test>::advance_shuffle { game_index, discriminator: 0 },
				|meter| Game::shuffles(meter, crate::Game::<Test>::get().unwrap()),
			);
			assert!(
				!matches!(
					crate::Game::<Test>::get().unwrap().state,
					GameState::Shuffle { step: ShuffleStep::Step1Insert { .. } }
				),
				"the shuffle made progress"
			);
		});
	}

	#[test]
	fn process_players_refunds_the_unused_budget() {
		new_test_ext().execute_with(|| {
			// Step 1 with one player, whose attendance the step settles.
			let game_index = one_player_game(
				3,
				GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers {
						last_iteration: None,
						player_count: 1,
					},
				},
			);
			assert_ok!(indiv_pallet_score::Pallet::<Test>::start_attendance_report_session());
			assert_metered_step_refunds(
				Call::<Test>::process_players { game_index, discriminator: 0 },
				Game::player_process_step1,
			);
			assert_eq!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices }
			);

			// Step 2 on the same game, which removes it.
			assert_metered_step_refunds(
				Call::<Test>::process_players { game_index, discriminator: 0 },
				Game::player_process_step2,
			);
			assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
		});
	}

	/// The refund of step 2 leaves the charge for the chunks that the call clears.
	#[test]
	fn process_players_charges_the_step2_chunks_it_clears() {
		// 250 entries need 3 chunks.
		committed_ext(|| put_step2_game(250, 30)).execute_with(|| {
			assert_step_charges(
				Call::<Test>::process_players { game_index: 0, discriminator: 0 },
				MockWeightInfo::game_step_base().saturating_add(step2_weight(3)),
			);
			assert_eq!(IndexToPlayer::<Test>::iter().count(), 0);
			assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
		});
	}

	/// The refund of the shuffle drain leaves the charge for the chunks that the call clears.
	#[test]
	fn advance_cancelling_charges_the_shuffle_chunks_it_clears() {
		// 250 entries need 3 chunks.
		committed_ext(|| put_cancelling_game(250, 30)).execute_with(|| {
			assert_step_charges(
				Call::<Test>::advance_cancelling { game_index: 0, discriminator: 0 },
				MockWeightInfo::game_step_base()
					.saturating_add(shuffle_drain_weight(3))
					.saturating_add(last_player_drain_weight()),
			);
			assert_eq!(crate::ShuffleRecognized::<Test>::iter().count(), 0);
			assert!(crate::Game::<Test>::get().is_none(), "the game is removed");
		});
	}

	#[test]
	fn advance_cancelling_refunds_the_unused_budget() {
		new_test_ext().execute_with(|| {
			put_game(GameState::Cancelling { step: CancellingStep::Step1DrainShuffle }, 200);
			let player = AccountOrPerson::<AccountId32>::Account(ALICE);
			crate::ShuffleRecognized::<Test>::insert(0, [1u8; 32], &player);
			crate::ShuffleNotRecognized::<Test>::insert(0, [2u8; 32], &player);

			assert_metered_step_refunds(
				Call::<Test>::advance_cancelling { game_index: 1, discriminator: 0 },
				Game::process_cancelling,
			);
			assert!(crate::Game::<Test>::get().is_none(), "the drained game is removed");
		});
	}

	#[test]
	fn end_registration_charges_the_branch_taken() {
		new_test_ext().execute_with(|| {
			// Shuffle branch: a group of two needs one player.
			let game_index = one_player_game(2, GameState::Registration { next_player_index: 1 });
			let game = crate::Game::<Test>::get().unwrap();
			set_time(game.registration_ends.into());
			assert_step_charges(
				Call::<Test>::end_registration { game_index, discriminator: 0 },
				MockWeightInfo::end_registration_shuffle(),
			);
			assert_eq!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } }
			);

			// Cancel branch: nobody signed up for a game without an airdrop. The declared weight
			// covers one airdrop, so this charge is below it.
			crate::Game::<Test>::kill();
			Players::<Test>::remove(AccountOrPerson::<AccountId32>::Account(ALICE));
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 2000,
				rounds: 1,
				max_group_size: 2,
				airdrops: Default::default(),
				tenure_claim_window: 0,
			};
			assert_ok!(Game::new_game(&schedule));
			let game = crate::Game::<Test>::get().unwrap();
			assert_eq!(game.airdrops_scheduled, 0);
			set_time(game.registration_ends.into());
			assert_step_charges(
				Call::<Test>::end_registration { game_index: game.index, discriminator: 0 },
				MockWeightInfo::end_registration_cancel(0),
			);
			assert!(matches!(
				crate::Game::<Test>::get().unwrap().state,
				GameState::Cancelling { .. }
			));
		});
	}
}

#[test]
fn signing_context_constant_is_the_context_the_pallet_verifies() {
	// The mock's network suffix is `paseo`.
	let expected = indiv_support::context::build_product_context(
		crate::PRODUCT_NAME,
		b"paseo",
		indiv_support::context::SIGNING,
	);

	// The published constant is the game's signing context.
	assert_eq!(crate::Pallet::<Test>::signing_context(), expected);
	// Signed bytes are that context followed by the message.
	assert_eq!(
		crate::Pallet::<Test>::account_signing_payload(b"msg"),
		[&expected[..], b"msg"].concat()
	);
}

/// Every remaining event and error keeps its encoded index.
mod kept_indices {
	use super::*;

	// The events checked are the ones next to each removed event, and the last one.
	#[test]
	fn events_keep_their_indices() {
		let index = |event: Event<Test>| event.encode()[0];
		let alice = AccountOrPerson::Account(ALICE);

		assert_eq!(index(Event::KickedOut { player: alice.clone() }), 6);
		assert_eq!(index(Event::LiteInvited { player: ALICE }), 10);
		assert_eq!(index(Event::StmtUsageRemoved { who: [0; 32] }), 13);
		assert_eq!(
			index(Event::AirdropScheduled { game_index: 0, airdrop_index: 0, event_id: [0; 32] }),
			17
		);
		assert_eq!(index(Event::Unregistered { who: alice }), 23);
	}

	// The errors checked are the ones next to each removed error, and the last ones.
	#[test]
	fn errors_keep_their_indices() {
		let index = |error: Error<Test>| error.encode();

		assert_eq!(index(Error::NoArchivedPlayer), vec![12]);
		assert_eq!(index(Error::NotAccountPlayer), vec![16]);
		assert_eq!(index(Error::InvalidState), vec![27]);
		assert_eq!(index(Error::InvalidAirdropVrfVariantForAccount), vec![29]);
		assert_eq!(index(Error::UnregisteredFromGame), vec![40]);
		assert_eq!(index(Error::NotActivePlayer), vec![41]);
	}
}

mod migration_v3 {
	use super::*;
	use crate::migration::v3::{v2, Cursor, MigrateV2ToV3};
	use deposit::{DepositStorage, MockConsideration};
	use frame_support::{
		migrations::{SteppedMigration, SteppedMigrationError},
		storage::unhashed,
		traits::{Consideration, GetStorageVersion, StorageVersion},
		weights::WeightMeter,
	};

	type Migration = MigrateV2ToV3<Test, MockConsideration, u64>;

	const PERSON: Alias = [9u8; 32];
	const AVAILABLE_INVITES: u8 = 3;
	const PENDING_INVITES: u8 = 4;

	fn v2_player(
		first_game: GameIdx,
		credibility: v2::PlayerCredibility<MockConsideration>,
	) -> v2::Player<MockConsideration> {
		v2::Player {
			first_game,
			registration: PlayerRegistration::Registered,
			sent_report: true,
			early_attendance_enactment: Some(EarlyAttendanceEnactment {
				attendance: true,
				disposition: PlayerDisposition::Keep,
			}),
			yes_person: 2,
			no_not_person: 1,
			expected_max_vote_weight: 300,
			vote_weight: 3,
			credibility,
		}
	}

	/// The player that `v2_player(first_game, _)` is in version 3 when it has no play deposit left.
	fn invited_player(first_game: GameIdx) -> Player {
		v2_player(first_game, v2::PlayerCredibility::Invited).into_v3().0
	}

	/// A key of the storage `name` of version 2.
	fn v2_key(name: &[u8], suffix: u8) -> Vec<u8> {
		[&v2::storage_prefix_of::<Test>(name)[..], &[suffix; 48][..]].concat()
	}

	fn v2_keys() -> Vec<Vec<u8>> {
		(0..AVAILABLE_INVITES)
			.map(|suffix| v2_key(v2::AVAILABLE_INVITES, suffix))
			.chain((0..PENDING_INVITES).map(|suffix| v2_key(v2::PENDING_INVITES, suffix)))
			.chain([v2::storage_prefix_of::<Test>(v2::PLAY_DEPOSIT_AMOUNT).to_vec()])
			.collect()
	}

	fn raw_player(who: &AccountOrPerson<AccountId32>) -> Vec<u8> {
		unhashed::get_raw(&Players::<Test>::hashed_key_for(who)).expect("the player is stored")
	}

	/// Stores the state of version 2: ALICE and BOB with a play deposit, CHARLIE with an invite,
	/// a recognized person, the invites and the play deposit amount.
	fn seed_v2() {
		StorageVersion::new(2).put::<Game>();
		for (first_game, account) in [ALICE, BOB].into_iter().enumerate() {
			let deposit = MockConsideration::new(&account, 2).expect("the mock takes a deposit");
			v2::Players::<Test, MockConsideration>::insert(
				AccountOrPerson::Account(account),
				v2_player(first_game as GameIdx, v2::PlayerCredibility::Deposit(deposit)),
			);
		}
		v2::Players::<Test, MockConsideration>::insert(
			AccountOrPerson::Account(CHARLIE),
			v2_player(7, v2::PlayerCredibility::Invited),
		);
		v2::Players::<Test, MockConsideration>::insert(
			AccountOrPerson::Person(PERSON),
			v2_player(8, v2::PlayerCredibility::Recognized),
		);
		for key in v2_keys() {
			unhashed::put(&key, &5u32);
		}
	}

	/// Runs the migration to its end with a meter of `limit` in every block.
	///
	/// Returns the number of blocks.
	fn run_migration(limit: Weight) -> u32 {
		let mut cursor = None;
		let mut blocks = 0;
		loop {
			blocks += 1;
			let mut meter = WeightMeter::with_limit(limit);
			cursor = Migration::step(cursor, &mut meter).expect("a block fits one step");
			if cursor.is_none() {
				return blocks;
			}
		}
	}

	fn assert_migrated() {
		for (first_game, account) in [ALICE, BOB].into_iter().enumerate() {
			let player = Players::<Test>::get(AccountOrPerson::Account(account))
				.expect("a player without a deposit decodes");
			assert_eq!(player.encode(), invited_player(first_game as GameIdx).encode());
		}
		let deposits = DepositStorage::<Test>::get();
		assert!(deposits.active.is_empty());
		assert!(deposits.burned.is_empty());
		// The migration visits the players in the order of their hashed keys.
		let mut dropped = deposits.dropped.into_inner();
		dropped.sort_by_key(|deposit| deposit.0);
		assert_eq!(dropped, vec![MockConsideration(0), MockConsideration(1)]);
		for key in v2_keys() {
			assert!(!unhashed::exists(&key));
		}
		assert_eq!(Game::on_chain_storage_version(), StorageVersion::new(3));
	}

	#[test]
	fn migration_releases_the_deposits_and_removes_the_invites() {
		new_test_ext().execute_with(|| {
			seed_v2();
			let charlie = AccountOrPerson::Account(CHARLIE);
			let person = AccountOrPerson::Person(PERSON);
			let unchanged = [raw_player(&charlie), raw_player(&person)];
			#[cfg(feature = "try-runtime")]
			let state = Migration::pre_upgrade().expect("pre-upgrade passes");

			assert_eq!(run_migration(Weight::MAX), 1);

			#[cfg(feature = "try-runtime")]
			assert_ok!(Migration::post_upgrade(state));
			assert_migrated();
			// The migration does not write a player without a deposit.
			assert_eq!([raw_player(&charlie), raw_player(&person)], unchanged);
			assert!(matches!(
				Players::<Test>::get(&person).expect("the person decodes").credibility,
				PlayerCredibility::Recognized
			));
			assert_eq!(Players::<Test>::iter().count(), 4);

			// A second run changes nothing.
			let state_root = sp_io::storage::root(sp_runtime::StateVersion::V1);
			assert_eq!(run_migration(Weight::MAX), 1);
			assert_eq!(sp_io::storage::root(sp_runtime::StateVersion::V1), state_root);
		});
	}

	#[test]
	fn migration_completes_over_several_blocks() {
		new_test_ext().execute_with(|| {
			seed_v2();
			let player_step = MockWeightInfo::migrate_v3_player_step();
			let invite_step = MockWeightInfo::migrate_v3_invite_step();
			assert!(player_step.all_lt(invite_step.saturating_mul(3)));
			assert!(invite_step.saturating_mul(2).all_lte(player_step));

			// One block fits one player step.
			let mut meter = WeightMeter::with_limit(player_step);
			let cursor = Migration::step(None, &mut meter).expect("a block fits one step");
			let Some(Cursor::Players(Some(first))) = cursor.clone() else {
				panic!("the first block migrates one player: {cursor:?}");
			};
			assert_eq!(meter.consumed(), player_step);
			let had_deposit = [ALICE, BOB].map(AccountOrPerson::Account).contains(&first);
			assert_eq!(DepositStorage::<Test>::get().dropped.len(), usize::from(had_deposit));
			assert_eq!(Game::on_chain_storage_version(), StorageVersion::new(2));

			// 4 players take 4 blocks and the search for a 5th player takes one. One block then
			// fits two invite steps. The 7 invite keys and the search that ends each of the two
			// maps are 9 invite steps, which take 5 blocks.
			let mut blocks = 1;
			let mut cursor = cursor;
			while cursor.is_some() {
				blocks += 1;
				let mut meter = WeightMeter::with_limit(player_step);
				cursor = Migration::step(cursor, &mut meter).expect("a block fits one step");
			}
			assert_eq!(blocks, 10);
			assert_migrated();
		});
	}

	#[test]
	fn migration_needs_the_weight_of_one_step() {
		new_test_ext().execute_with(|| {
			seed_v2();
			let player_step = MockWeightInfo::migrate_v3_player_step();
			let invite_step = MockWeightInfo::migrate_v3_invite_step();

			let mut meter =
				WeightMeter::with_limit(player_step.saturating_sub(Weight::from_parts(1, 0)));
			assert_eq!(
				Migration::step(None, &mut meter),
				Err(SteppedMigrationError::InsufficientWeight { required: player_step })
			);
			let mut meter =
				WeightMeter::with_limit(invite_step.saturating_sub(Weight::from_parts(0, 1)));
			assert_eq!(
				Migration::step(Some(Cursor::PendingInvites), &mut meter),
				Err(SteppedMigrationError::InsufficientWeight { required: invite_step })
			);
			assert_eq!(DepositStorage::<Test>::get().active.len(), 2);
		});
	}

	#[test]
	fn migration_runs_only_from_version_two() {
		new_test_ext().execute_with(|| {
			seed_v2();
			StorageVersion::new(3).put::<Game>();

			assert_eq!(run_migration(Weight::MAX), 1);

			assert_eq!(DepositStorage::<Test>::get().active.len(), 2);
			for key in v2_keys() {
				assert!(unhashed::exists(&key));
			}
		});
	}

	#[test]
	fn migration_removes_the_available_invites_before_the_pending_invites() {
		new_test_ext().execute_with(|| {
			seed_v2();
			let invite_step = MockWeightInfo::migrate_v3_invite_step();
			let remaining = |name: &[u8], count: u8| {
				(0..count).filter(|suffix| unhashed::exists(&v2_key(name, *suffix))).count()
			};

			// One block removes the 3 available invites and finds no 4th one.
			let mut meter = WeightMeter::with_limit(invite_step.saturating_mul(4));
			assert_eq!(
				Migration::step(Some(Cursor::AvailableInvites), &mut meter),
				Ok(Some(Cursor::PendingInvites))
			);
			assert_eq!(remaining(v2::AVAILABLE_INVITES, AVAILABLE_INVITES), 0);
			assert_eq!(remaining(v2::PENDING_INVITES, PENDING_INVITES), 4);

			// A step that removes pending invites does not search the available invites.
			unhashed::put(&v2_key(v2::AVAILABLE_INVITES, 0), &5u32);
			let mut meter = WeightMeter::with_limit(invite_step.saturating_mul(5));
			assert_eq!(Migration::step(Some(Cursor::PendingInvites), &mut meter), Ok(None));
			assert_eq!(remaining(v2::AVAILABLE_INVITES, AVAILABLE_INVITES), 1);
			assert_eq!(remaining(v2::PENDING_INVITES, PENDING_INVITES), 0);
		});
	}

	#[cfg(feature = "try-runtime")]
	#[test]
	fn pre_upgrade_refuses_a_play_deposit_that_the_migration_cannot_release() {
		new_test_ext().execute_with(|| {
			seed_v2();

			assert_ok!(Migration::pre_upgrade());
			// The check releases no deposit.
			let deposits = DepositStorage::<Test>::get();
			assert_eq!(deposits.active.len(), 2);
			assert!(deposits.dropped.is_empty());

			// The runtime does not know this deposit.
			v2::Players::<Test, MockConsideration>::insert(
				AccountOrPerson::Account(DAVE),
				v2_player(4, v2::PlayerCredibility::Deposit(MockConsideration(77))),
			);
			assert!(Migration::pre_upgrade().is_err());
		});
	}

	#[cfg(feature = "try-runtime")]
	#[test]
	fn pre_upgrade_refuses_a_person_with_a_play_deposit() {
		new_test_ext().execute_with(|| {
			seed_v2();
			let deposit = MockConsideration::new(&DAVE, 2).expect("the mock takes a deposit");
			v2::Players::<Test, MockConsideration>::insert(
				AccountOrPerson::Person(PERSON),
				v2_player(5, v2::PlayerCredibility::Deposit(deposit)),
			);

			assert!(Migration::pre_upgrade().is_err());
		});
	}

	// The migration cannot release a deposit that the runtime does not know. The player must
	// decode in version 3 nevertheless.
	#[test]
	fn migration_migrates_a_player_whose_deposit_is_not_released() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(2).put::<Game>();
			let alice = AccountOrPerson::Account(ALICE);
			v2::Players::<Test, MockConsideration>::insert(
				&alice,
				v2_player(4, v2::PlayerCredibility::Deposit(MockConsideration(77))),
			);
			// A person never had a deposit in version 2.
			let person = AccountOrPerson::Person(PERSON);
			let deposit = MockConsideration::new(&BOB, 2).expect("the mock takes a deposit");
			v2::Players::<Test, MockConsideration>::insert(
				&person,
				v2_player(5, v2::PlayerCredibility::Deposit(deposit)),
			);

			run_migration(Weight::MAX);

			let player = Players::<Test>::get(&alice).expect("the player decodes");
			assert_eq!(player.encode(), invited_player(4).encode());
			let player = Players::<Test>::get(&person).expect("the person decodes");
			assert_eq!(player.encode(), invited_player(5).encode());
			assert_eq!(DepositStorage::<Test>::get().active.len(), 1);
			assert_eq!(Game::on_chain_storage_version(), StorageVersion::new(3));
		});
	}
}

mod migration_v1 {
	use super::*;
	use crate::migration::{v0, MigrateV0ToV1, MIGRATED_TENURE_CLAIM_WINDOW};
	use frame_support::traits::{GetStorageVersion, OnRuntimeUpgrade, StorageVersion};

	fn v0_schedule(game_play_time: u32) -> v0::GameSchedule<u32, u128> {
		v0::GameSchedule {
			game_play_time,
			rounds: 2,
			max_group_size: 4,
			airdrops: test_airdrops(1),
		}
	}

	#[test]
	fn migration_adds_the_tenure_claim_window() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(0).put::<crate::Pallet<Test>>();
			v0::GameSchedules::<Test>::put(BoundedVec::truncate_from(vec![
				v0_schedule(10_000),
				v0_schedule(20_000),
			]));
			v0::Game::<Test>::put(v0::GameInfo {
				index: 3,
				registration_ends: 4_000,
				shuffle_deadline: 4_500,
				game_date: 5_000,
				report_ends: 6_000,
				state: GameState::Registration { next_player_index: 2 },
				max_group_size: 4,
				rounds: 2,
				pending_attendance: 0,
				airdrops_scheduled: 1,
			});

			#[cfg(feature = "try-runtime")]
			let state = MigrateV0ToV1::<Test>::pre_upgrade().expect("pre-upgrade passes");
			MigrateV0ToV1::<Test>::on_runtime_upgrade();
			#[cfg(feature = "try-runtime")]
			assert_ok!(MigrateV0ToV1::<Test>::post_upgrade(state));

			let schedules = GameSchedules::<Test>::get();
			assert_eq!(
				schedules.iter().map(|schedule| schedule.game_play_time).collect::<Vec<_>>(),
				vec![10_000, 20_000]
			);
			assert!(schedules.iter().all(|schedule| {
				schedule.tenure_claim_window == MIGRATED_TENURE_CLAIM_WINDOW &&
					schedule.rounds == 2 &&
					schedule.max_group_size == 4 &&
					schedule.airdrops == test_airdrops(1)
			}));
			let game = crate::Game::<Test>::get().expect("the game survives");
			assert_eq!(game.index, 3);
			assert_eq!(game.game_date, 5_000);
			assert!(matches!(game.state, GameState::Registration { next_player_index: 2 }));
			assert_eq!(game.airdrops_scheduled, 1);
			assert_eq!(game.tenure_claim_opens, 5_000 - MIGRATED_TENURE_CLAIM_WINDOW);
			assert_eq!(crate::Pallet::<Test>::on_chain_storage_version(), 1);
		});
	}

	#[test]
	fn migration_without_a_game_leaves_none() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(0).put::<crate::Pallet<Test>>();

			MigrateV0ToV1::<Test>::on_runtime_upgrade();

			assert!(crate::Game::<Test>::get().is_none());
			assert!(GameSchedules::<Test>::get().is_empty());
			assert_eq!(crate::Pallet::<Test>::on_chain_storage_version(), 1);
		});
	}

	#[test]
	fn migration_removes_a_game_that_does_not_decode() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(0).put::<crate::Pallet<Test>>();
			frame_support::storage::unhashed::put_raw(
				&crate::Game::<Test>::hashed_key(),
				&[0xff, 0xff],
			);

			MigrateV0ToV1::<Test>::on_runtime_upgrade();

			assert!(!crate::Game::<Test>::exists());
		});
	}

	#[test]
	fn migration_rerun_is_a_no_op() {
		new_test_ext().execute_with(|| {
			let schedule = GameSchedule::<u32, u128> {
				game_play_time: 10_000,
				rounds: 1,
				max_group_size: 3,
				tenure_claim_window: 60,
				..Default::default()
			};
			GameSchedules::<Test>::put(BoundedVec::truncate_from(vec![schedule.clone()]));

			MigrateV0ToV1::<Test>::on_runtime_upgrade();

			assert_eq!(GameSchedules::<Test>::get().into_inner(), vec![schedule]);
		});
	}
}

#[test]
fn metadata_lists_every_extra_constant() {
	new_test_ext().execute_with(|| {
		let names = crate::Pallet::<Test>::pallet_constants_metadata()
			.into_iter()
			.map(|constant| constant.name)
			.collect::<Vec<_>>();

		// FRAME keeps only the last `extra_constants` block, so a second block drops these.
		for name in [
			"proof_of_ownership_msg_base",
			"max_enactments",
			"max_received_votes",
			"airdrop_event_id_base",
			"product_name",
			"SigningContext",
		] {
			assert!(names.contains(&name), "{name} is missing from the metadata");
		}
	});
}

mod unregister {
	use super::*;
	use codec::Decode;
	use frame_support::dispatch::GetDispatchInfo;
	use indiv_pallet_score::Recognition;
	use sp_runtime::traits::Dispatchable;

	fn schedule() -> GameSchedule<u32, u128> {
		GameSchedule { game_play_time: 20, rounds: 1, max_group_size: 2, ..Default::default() }
	}

	/// The report of a player that is alone in their group.
	fn report_alone(_: &AccountOrPerson<AccountId32>) -> Option<FullReport<Test>> {
		Some(vec![BoundedVec::default()].try_into().unwrap())
	}

	fn recognition(who: &AccountId32) -> Recognition {
		indiv_pallet_score::Participants::<Test>::get(AccountOrPerson::Account(who.clone()))
			.expect("the account is a participant")
			.recognition
	}

	fn set_time(secs: u64) {
		MOCK_UNIX_TIME.with(|time| *time.borrow_mut() = Duration::from_secs(secs));
	}

	fn sign_up(who: &AccountId32) {
		assert_ok!(sign_up_account(who.clone()));
	}

	fn is_registered(who: &AccountId32) -> bool {
		Players::<Test>::get(AccountOrPerson::Account(who.clone()))
			.is_some_and(|player| player.is_registered())
	}

	fn registration(who: &AccountId32) -> PlayerRegistration {
		Players::<Test>::get(AccountOrPerson::Account(who.clone()))
			.expect("the account is a player")
			.registration
	}

	/// The number of registered players the game in registration counts.
	fn registered_count() -> u32 {
		match crate::Game::<Test>::get().expect("game exists").state {
			GameState::Registration { next_player_index } => next_player_index,
			state => panic!("the game is not in registration: {state:?}"),
		}
	}

	#[test]
	fn a_registered_player_unregisters() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			assert_ok!(Game::new_game(&schedule()));
			sign_up(&ALICE);
			sign_up(&BOB);
			assert_eq!(registered_count(), 2);
			let alice = AccountOrPerson::Account(ALICE);
			TenureClaims::<Test>::insert(&alice, 1);

			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));

			assert_eq!(registration(&ALICE), PlayerRegistration::Unregistered);
			assert_eq!(registration(&BOB), PlayerRegistration::Registered);
			assert_eq!(registered_count(), 1);
			// ALICE keeps her tenure claim.
			assert_eq!(TenureClaims::<Test>::get(&alice), Some(1));
			System::assert_has_event(Event::<Test>::Unregistered { who: alice.clone() }.into());

			// ALICE stays a player, onboarded in the score pallet.
			assert!(Players::<Test>::contains_key(&alice));
			assert!(indiv_pallet_score::Participants::<Test>::contains_key(&alice));
		});
	}

	#[test]
	fn a_registered_alias_player_unregisters() {
		new_test_ext().execute_with(|| {
			assert_ok!(Game::new_game(&schedule()));
			let alias: Alias = [42u8; 32];
			let stmt_account = id_to_account(999);
			assert_ok!(Game::sign_up_with_alias(
				runtime_origin_for_alias(&alias),
				DEFAULT_IDENTIFIER_KEY,
				stmt_account.clone(),
				StatementSignature(stmt_account.clone()),
				None,
			));
			assert_eq!(registered_count(), 1);

			assert_ok!(Game::unregister(runtime_origin_for_alias(&alias)));

			let player = Players::<Test>::get(AccountOrPerson::Person(alias))
				.expect("the alias stays a player");
			assert_eq!(player.registration, PlayerRegistration::Unregistered);
			assert_eq!(registered_count(), 0);
			// The statement account stays bound to the alias.
			assert_eq!(AliasToStmtAccount::<Test>::get(alias), Some(stmt_account.clone()));

			// The alias cannot sign up again, with the same statement account or with another.
			for account in [stmt_account, id_to_account(998)] {
				assert_noop!(
					Game::sign_up_with_alias(
						runtime_origin_for_alias(&alias),
						DEFAULT_IDENTIFIER_KEY,
						account.clone(),
						StatementSignature(account),
						None,
					),
					Error::<Test>::UnregisteredFromGame
				);
			}
		});
	}

	// An invited account holds no funds. It reaches the call as a participant.
	#[test]
	fn a_participant_origin_unregisters() {
		new_test_ext().execute_with(|| {
			assert_ok!(Game::new_game(&schedule()));
			assert_ok!(sign_up_with_lite_invite(NOT_FUNDED_ACCOUNT));
			assert!(is_registered(&NOT_FUNDED_ACCOUNT));

			assert_ok!(exec_participant_tx(NOT_FUNDED_ACCOUNT, 0, Call::unregister {}));
			assert_eq!(registration(&NOT_FUNDED_ACCOUNT), PlayerRegistration::Unregistered);
			assert_eq!(registered_count(), 0);
		});
	}

	#[test]
	fn a_player_that_is_not_registered_cannot_unregister() {
		new_test_ext().execute_with(|| {
			// BOB plays a game, so he is a player that the next game does not register.
			let finished = GameSchedule { game_play_time: 10, ..schedule() };
			run_game_scenario(finished, &[AccountOrPerson::Account(BOB)], |_| {
				Some(vec![BoundedVec::<Report, _>::default()].try_into().unwrap())
			});
			assert!(Players::<Test>::contains_key(AccountOrPerson::Account(BOB)));

			assert_ok!(Game::new_game(&GameSchedule { game_play_time: 50, ..schedule() }));
			sign_up(&ALICE);

			// BOB did not sign up for this game, and CHARLIE is not a player.
			assert_noop!(
				Game::unregister(RuntimeOrigin::signed(BOB)),
				Error::<Test>::NotRegistered
			);
			assert_noop!(
				Game::unregister(RuntimeOrigin::signed(CHARLIE)),
				Error::<Test>::NotRegistered
			);
			assert_eq!(registered_count(), 1);

			// A player unregisters once.
			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));
			assert_noop!(
				Game::unregister(RuntimeOrigin::signed(ALICE)),
				Error::<Test>::NotRegistered
			);
			assert_eq!(registered_count(), 0);
		});
	}

	#[test]
	fn an_origin_that_is_no_account_and_no_person_cannot_unregister() {
		new_test_ext().execute_with(|| {
			assert_ok!(Game::new_game(&schedule()));
			sign_up(&ALICE);

			for origin in [RuntimeOrigin::root(), RuntimeOrigin::none()] {
				assert_noop!(
					Game::unregister(origin),
					indiv_pallet_score::Error::<Test>::BadOriginNotPersonNotSignedNotAccountParticipant
				);
			}
			assert_eq!(registered_count(), 1);
		});
	}

	#[test]
	fn unregister_closes_when_the_sign_ups_close() {
		new_test_ext().execute_with(|| {
			assert_noop!(Game::unregister(RuntimeOrigin::signed(ALICE)), Error::<Test>::NoGame);

			assert_ok!(Game::new_game(&schedule()));
			sign_up(&ALICE);
			sign_up(&BOB);
			let registration_ends = u64::from(GameTimes::<Test>::registration_end(&schedule()));

			set_time(registration_ends - 1);
			assert_ok!(Game::unregister(RuntimeOrigin::signed(BOB)));

			// The deadline passed. The game stays in registration until the `end_registration`
			// step runs, and takes no unregister meanwhile.
			set_time(registration_ends);
			assert_eq!(registered_count(), 1);
			assert_noop!(
				Game::unregister(RuntimeOrigin::signed(ALICE)),
				Error::<Test>::NoRegistration
			);

			advance_process();
			assert!(matches!(
				crate::Game::<Test>::get().expect("game exists").state,
				GameState::Shuffle { .. }
			));
			assert_noop!(
				Game::unregister(RuntimeOrigin::signed(ALICE)),
				Error::<Test>::NoRegistration
			);
			assert!(is_registered(&ALICE));
		});
	}

	// The clock is before the registration deadline, so only the game state refuses the call.
	#[test]
	fn a_cancelling_game_takes_no_unregister() {
		new_test_ext().execute_with(|| {
			assert_ok!(Game::new_game(&schedule()));
			sign_up(&ALICE);
			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));

			assert_noop!(
				Game::unregister(RuntimeOrigin::signed(ALICE)),
				Error::<Test>::NoRegistration
			);
		});
	}

	#[test]
	fn an_unregistered_player_is_left_out_of_the_shuffle_and_counted_absent() {
		new_test_ext().execute_with(|| {
			let alice = AccountOrPerson::Account(ALICE);
			let bob = AccountOrPerson::Account(BOB);
			let charlie = AccountOrPerson::Account(CHARLIE);

			run_game_scenario_with_phase(
				schedule(),
				|| {
					for who in [ALICE, BOB, CHARLIE] {
						sign_up(&who);
					}
					assert_ok!(Game::unregister(RuntimeOrigin::signed(CHARLIE)));
				},
				|| {
					// The shuffle gives an index to the two registered players only.
					let game = crate::Game::<Test>::get().expect("game exists");
					assert_eq!(game.state, GameState::Reporting { player_count: 2 });
					assert_eq!(game.pending_attendance, 2);
					assert!(!PlayerToIndex::<Test>::contains_key(&charlie));

					for who in [&alice, &bob] {
						assert_ok!(Game::report(
							RuntimeOrigin::signed(who.account().expect("an account").clone()),
							build_report_with_opinion(who, |_| Report::Person),
						));
					}
				},
			);

			for who in [&alice, &bob] {
				let score = indiv_pallet_score::Participants::<Test>::get(who).unwrap();
				assert_eq!(score.streak.attendance(), 1);
			}

			// CHARLIE is absent. A new account has a score of zero then, so the game archives it.
			let score = indiv_pallet_score::Participants::<Test>::get(&charlie).unwrap();
			assert_eq!(score.streak.absence(), 1);
			assert!(ArchivedPlayers::<Test>::contains_key(&charlie));
		});
	}

	// One player is enough for this game, so the game is cancelled only if the call lowers the
	// player count.
	#[test]
	fn a_game_left_with_too_few_players_is_cancelled() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			assert_ok!(Game::new_game(&schedule()));
			let game_index = GameIndex::<Test>::get();
			sign_up(&ALICE);
			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));

			set_time(u64::from(GameTimes::<Test>::registration_end(&schedule())) + 1);
			advance_process();

			System::assert_has_event(
				Event::GameCancelled { game_index, reason: CancelReason::TooFewPlayers }.into(),
			);
		});
	}

	#[test]
	fn an_unregistered_player_cannot_sign_up_again() {
		new_test_ext().execute_with(|| {
			assert_ok!(Game::new_game(&schedule()));
			sign_up(&ALICE);
			sign_up(&BOB);
			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));

			assert_noop!(
				Game::sign_up_with_account(
					RuntimeOrigin::signed(ALICE),
					DEFAULT_IDENTIFIER_KEY,
					None
				),
				Error::<Test>::UnregisteredFromGame
			);
			assert_eq!(registration(&ALICE), PlayerRegistration::Unregistered);
			assert_eq!(registered_count(), 1);
		});
	}

	#[test]
	fn an_unregistered_player_cannot_offboard_before_the_game_ends() {
		new_test_ext().execute_with(|| {
			assert_ok!(Game::new_game(&schedule()));
			sign_up(&ALICE);
			assert_noop!(
				Game::offboard(RuntimeOrigin::signed(ALICE)),
				Error::<Test>::CannotOffboardWhileRegisteredForGame
			);

			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));
			assert_noop!(
				Game::offboard(RuntimeOrigin::signed(ALICE)),
				Error::<Test>::UnregisteredFromGame
			);
		});
	}

	#[test]
	fn a_cancelled_game_lets_an_unregistered_player_offboard() {
		new_test_ext().execute_with(|| {
			assert_ok!(Game::new_game(&schedule()));
			sign_up(&ALICE);
			sign_up(&BOB);
			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));

			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));
			advance_process();
			assert!(crate::Game::<Test>::get().is_none(), "the cancelled game is removed");

			// The cancellation resets every player, so ALICE is free to leave.
			assert_eq!(registration(&ALICE), PlayerRegistration::NotRegistered);
			assert_ok!(Game::offboard(RuntimeOrigin::signed(ALICE)));
			assert!(!Players::<Test>::contains_key(AccountOrPerson::Account(ALICE)));
		});
	}

	#[test]
	fn a_played_game_resets_a_kept_player_that_unregistered() {
		new_test_ext().execute_with(|| {
			let alice = AccountOrPerson::Account(ALICE);
			let bob = AccountOrPerson::Account(BOB);
			// BOB plays two games, so his score outlasts one absence and the game keeps him.
			for game_play_time in [10, 50] {
				let played = GameSchedule { game_play_time, ..schedule() };
				run_game_scenario(played, slice::from_ref(&bob), |_| {
					Some(vec![BoundedVec::<Report, _>::default()].try_into().unwrap())
				});
			}

			run_game_scenario_with_phase(
				GameSchedule { game_play_time: 100, ..schedule() },
				|| {
					sign_up(&ALICE);
					sign_up(&BOB);
					assert_ok!(Game::unregister(RuntimeOrigin::signed(BOB)));
				},
				|| {
					assert_ok!(Game::report(
						RuntimeOrigin::signed(ALICE),
						build_report_with_opinion(&alice, |_| Report::Person),
					));
				},
			);
			assert!(crate::Game::<Test>::get().is_none(), "the played game is removed");

			// BOB is absent and stays a player. He signs up for the next game.
			assert_eq!(registration(&BOB), PlayerRegistration::NotRegistered);
			assert_ok!(Game::new_game(&GameSchedule { game_play_time: 150, ..schedule() }));
			sign_up(&BOB);
			assert_eq!(registration(&BOB), PlayerRegistration::Registered);
		});
	}

	// An unregister is an absence, so it counts against the absence grace like a missed game.
	#[test]
	fn a_recognized_person_that_unregisters_past_the_absence_grace_is_suspended() {
		new_test_ext().execute_with(|| {
			assert_ok!(Members::create_collection(
				0,
				PEOPLE_MEMBER_IDENTIFIER,
				1,
				RingMode::Flexible,
				RingExponent::R2e9,
				None
			));
			let alice = AccountOrPerson::Account(ALICE);
			let bob = AccountOrPerson::Account(BOB);
			let mut game = GameSchedule { game_play_time: 10, ..schedule() };

			// The mock has 100,000 active members, so the personhood threshold is 21. ALICE reaches
			// it with six games attended in a row, then registers as a person.
			for _ in 0..6 {
				run_game_scenario(game.clone(), slice::from_ref(&alice), report_alone);
				game.game_play_time = minimal_next_game_play_time(&game);
			}
			assert!(Score::reached_personhood(&alice));
			let (key, secret) = mock_key(1234);
			let message = [&b"pop register using"[..], &ALICE.encode()[..]].concat();
			let proof = Mock::sign(&secret, &message[..]).unwrap();
			assert_ok!(Score::register(RuntimeOrigin::signed(ALICE), Some((key, proof))));
			assert!(matches!(recognition(&ALICE), Recognition::Recognized { .. }));

			// The default grace of that population allows one miss in six games. The last six
			// games of ALICE have no miss.
			assert_eq!(indiv_pallet_score::AbsenceGraceRatio::<Test>::get(), (1, 6));

			// ALICE signs up for the next two games and unregisters from both. BOB plays them, so
			// the games are not cancelled.
			for unregisters in 1..=2 {
				run_game_scenario_with_phase(
					game.clone(),
					|| {
						sign_up(&ALICE);
						sign_up(&BOB);
						assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));
					},
					|| {
						assert_ok!(Game::report(
							RuntimeOrigin::signed(BOB),
							build_report_with_opinion(&bob, |_| Report::Person)
						));
					},
				);
				game.game_play_time = minimal_next_game_play_time(&game);

				// The grace allows the first miss. The second miss suspends ALICE.
				let suspended = unregisters == 2;
				assert_eq!(matches!(recognition(&ALICE), Recognition::Suspended(_)), suspended);
				assert_eq!(Score::reached_personhood(&alice), !suspended);
				let ring_position =
					indiv_pallet_members::Members::<Test>::get(PEOPLE_MEMBER_IDENTIFIER, key);
				assert_eq!(ring_position == Some(RingPosition::Suspended), suspended);
			}
		});
	}

	/// A player as stored before [`PlayerRegistration`], with a flag for the registration.
	#[derive(Encode)]
	struct PlayerWithFlag {
		first_game: GameIdx,
		registered: bool,
		sent_report: bool,
		early_attendance_enactment: Option<EarlyAttendanceEnactment>,
		yes_person: u8,
		no_not_person: u8,
		expected_max_vote_weight: u16,
		vote_weight: u8,
		credibility: PlayerCredibility,
	}

	// No migration translates `Players`, so a player stored with the flag must decode unchanged.
	#[test]
	fn a_player_stored_with_the_registered_flag_decodes_unchanged() {
		for (registered, registration) in
			[(false, PlayerRegistration::NotRegistered), (true, PlayerRegistration::Registered)]
		{
			let stored = PlayerWithFlag {
				first_game: 7,
				registered,
				sent_report: true,
				early_attendance_enactment: None,
				yes_person: 2,
				no_not_person: 1,
				expected_max_vote_weight: 300,
				vote_weight: 3,
				credibility: PlayerCredibility::Invited,
			}
			.encode();

			let player = Player::decode(&mut &stored[..]).expect("the stored player decodes");
			assert_eq!(player.registration, registration);
			assert_eq!(player.encode(), stored);
		}
	}

	#[test]
	fn unregister_pays_its_fee() {
		new_test_ext().execute_with(|| {
			assert_ok!(Game::new_game(&schedule()));
			sign_up(&ALICE);

			let call = crate::Call::<Test>::unregister {};
			let info = call.get_dispatch_info();
			assert_eq!(info.pays_fee, Pays::Yes);
			assert_eq!(info.call_weight, <MockWeightInfo as WeightInfo>::unregister());

			let post = RuntimeCall::from(call)
				.dispatch(RuntimeOrigin::signed(ALICE))
				.expect("ALICE is registered");
			assert_eq!(post.pays_fee, Pays::Yes);
			assert_eq!(post.actual_weight, None);
		});
	}
}
