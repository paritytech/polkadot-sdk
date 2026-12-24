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

//! Tests for the NFT claim credits: awarding, the per-block Merkle trees, the proofs a claimant
//! builds and the delivery of the trees to the claims chain.
//!
//! The mock runs the game as well, since that is what awards a credit, so these are the tests of
//! the pair: what a report and an attendance backfill leave behind, and what happens to it
//! afterwards.

use crate::{mock::*, *};
use frame_support::{
	assert_noop, assert_ok,
	dispatch::PostDispatchInfo,
	traits::{Hooks, OffchainWorker},
	BoundedVec,
};
use indiv_pallet_game::{
	EarlyAttendanceEnactment, FullReport, Game as GameStore, GameInfo, GameSchedule, GameState,
	GameTimes, GroupsSetting, IndexToPlayer, PlayerProcessStep, PlayerToIndex, Players, Report,
	WeightInfo as GameWeightInfo,
};
use indiv_pallet_score::AccountOrPerson;
use sp_core::{bounded_vec, H256};
use sp_runtime::{traits::Dispatchable, AccountId32};
use std::time::Duration;

const ALICE: AccountId32 = AccountId32::new(*b"10______________________________");
const BOB: AccountId32 = AccountId32::new(*b"20______________________________");
const CHARLIE: AccountId32 = AccountId32::new(*b"30______________________________");
const DAVE: AccountId32 = AccountId32::new(*b"40______________________________");
const EVE: AccountId32 = AccountId32::new(*b"50______________________________");

fn build_report_with_opinion(
	reporter: &AccountOrPerson<AccountId32>,
	opinion: impl Fn(&AccountOrPerson<AccountId32>) -> Report,
) -> FullReport<Test> {
	let reporter_indices = PlayerToIndex::<Test>::get(reporter).expect("reporter has indices");
	let game = GameStore::<Test>::get().expect("game exists");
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

/// Schedule `schedule`, sign `accounts` up for it and advance to the reporting phase.
fn start_game_in_reporting_phase(schedule: &GameSchedule<u32, u128>, accounts: &[AccountId32]) {
	start_scheduled_game(schedule);
	for acc in accounts {
		assert_ok!(sign_up_account(acc.clone()));
	}
	advance_to_reporting_phase(schedule);
}

/// Advance a registered game to its reporting phase at the start of the game.
fn advance_to_reporting_phase(schedule: &GameSchedule<u32, u128>) {
	let reg_end = GameTimes::<Test>::registration_end(schedule);
	MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs((reg_end + 1) as u64));
	advance_process(); // registration -> shuffle
	advance_process(); // shuffle -> reporting (steps 1-4)
	assert!(matches!(GameStore::<Test>::get().unwrap().state, GameState::Reporting { .. }));
	// Reports are accepted from the start of the game.
	let game_play_time = GameTimes::<Test>::game_play_time(schedule);
	MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(game_play_time.into()));
}

/// Take a scheduled game up to its registration phase, which is where a player can sign up.
///
/// The game is scheduled and then reached through the `start_game` step, the way a live chain does
/// it. It is not started directly, as `new_game` is the game pallet's own.
fn start_scheduled_game(schedule: &GameSchedule<u32, u128>) {
	assert_ok!(Game::schedule_games(RuntimeOrigin::root(), vec![schedule.clone()]));
	// The clock stays where it is. `new_game` sets a game up *before* its registration starts. The
	// `start_game` step takes the first schedule in the next block.
	advance_process();
	assert!(
		matches!(
			GameStore::<Test>::get().map(|game| game.state),
			Some(GameState::Registration { .. })
		),
		"the scheduled game did not open registration"
	);
}

/// The total number of leaves committed across all blocks' trees.
fn committed_leaf_count() -> u32 {
	NftClaimCreditRoots::<Test>::iter().map(|(_, tree)| tree.leaf_count).sum()
}

/// The credits awarded to `claimant` so far, from the `NftClaimCreditAwarded` events of every
/// block the test has run, which outlive the game's own credit state.
fn awarded_credits(claimant: &AccountOrPerson<AccountId32>) -> Vec<NftClaimCredit> {
	recorded_events()
		.into_iter()
		.filter_map(|event| match event {
			RuntimeEvent::NftCredits(Event::<Test>::NftClaimCreditAwarded {
				claimant: awarded_to,
				credit,
				..
			}) if awarded_to == *claimant => Some(credit),
			_ => None,
		})
		.collect::<Vec<_>>()
}

/// The total number of credits awarded so far, over every claimant.
fn awarded_credit_count() -> usize {
	recorded_events()
		.into_iter()
		.filter(|event| {
			matches!(event, RuntimeEvent::NftCredits(Event::<Test>::NftClaimCreditAwarded { .. }))
		})
		.count()
}

#[test]
fn nft_claim_credit_spec() {
	let calculated = NftCredits::compute_nft_claim_credit(
		32,
		5,
		&AccountOrPerson::Account([1u8; 32].into()),
		&AccountOrPerson::Person([2u8; 32]),
	);
	let expected = (b"polkadot-pop-game", 32u32, 5u8, 0u8, [1u8; 32], 1u8, [2u8; 32])
		.using_encoded(sp_io::hashing::blake2_256);

	assert_eq!(calculated, expected);
	assert_eq!(
		calculated,
		[
			135, 205, 206, 159, 168, 238, 124, 124, 43, 173, 199, 120, 3, 56, 148, 117, 67, 126,
			78, 190, 126, 15, 187, 177, 224, 186, 115, 113, 73, 121, 224, 196
		]
	);

	let calculated = NftCredits::compute_nft_claim_credit(
		35,
		9,
		&AccountOrPerson::Person([3u8; 32]),
		&AccountOrPerson::Account([4u8; 32].into()),
	);
	let expected = (b"polkadot-pop-game", 35u32, 9u8, 1u8, [3u8; 32], 0u8, [4u8; 32])
		.using_encoded(sp_io::hashing::blake2_256);

	assert_eq!(calculated, expected);
	assert_eq!(
		calculated,
		[
			86, 240, 179, 9, 73, 32, 219, 236, 202, 127, 104, 185, 169, 196, 74, 74, 168, 221, 30,
			78, 35, 75, 128, 151, 175, 250, 203, 174, 199, 71, 243, 194
		]
	);
}

#[test]
fn tenure_credit_spec() {
	let calculated =
		NftCredits::compute_tenure_credit(32, 0, &AccountOrPerson::Account([1u8; 32].into()));
	let expected = (b"polkadot-pop-tenure", 32u32, 0u32, 0u8, [1u8; 32])
		.using_encoded(sp_io::hashing::blake2_256);

	assert_eq!(calculated, expected);
	assert_eq!(
		calculated,
		[
			255, 13, 217, 141, 172, 246, 84, 208, 236, 29, 227, 96, 146, 143, 14, 71, 2, 203, 176,
			213, 140, 4, 151, 198, 63, 193, 73, 3, 23, 222, 246, 79
		]
	);

	let calculated = NftCredits::compute_tenure_credit(35, 2, &AccountOrPerson::Person([3u8; 32]));
	let expected = (b"polkadot-pop-tenure", 35u32, 2u32, 1u8, [3u8; 32])
		.using_encoded(sp_io::hashing::blake2_256);

	assert_eq!(calculated, expected);
	assert_eq!(
		calculated,
		[
			241, 155, 168, 115, 201, 224, 243, 79, 254, 16, 202, 214, 233, 200, 19, 98, 4, 130,
			129, 2, 42, 47, 223, 38, 181, 87, 206, 167, 52, 66, 225, 53
		]
	);
}

#[test]
fn credit_block_index_keys_the_root_the_credit_lands_in() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		start_scheduled_game(&schedule);
		assert_ok!(sign_up_with_lite_invite(ALICE));
		assert_ok!(sign_up_with_lite_invite(BOB));
		advance_to_reporting_phase(&schedule);

		// Pin a deterministic timestamp inside the reporting window, so that the root the
		// credit's block keys can be told apart from the block number itself.
		let report_open = schedule.game_play_time;
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(report_open as u64));

		let tree_block = System::block_number();
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), report.clone()));
		assert_ok!(Game::report(RuntimeOrigin::signed(BOB), report));

		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let credit_for_alice = NftCredits::compute_nft_claim_credit(1, 0, &bob, &alice);
		assert!(awarded_credits(&alice).contains(&credit_for_alice));

		// The indexed block is what a wallet redeems with: it keys the root committing to the
		// credit's leaf, which carries the game index and the award timestamp.
		assert_eq!(NftClaimCreditBlocks::<Test>::get(&alice).to_vec(), vec![tree_block]);
		advance_process();
		let credit_root = NftClaimCreditRoots::<Test>::get(tree_block).expect("the block awarded");
		assert_eq!(credit_root.game_index, 1);
		assert_eq!(credit_root.timestamp, report_open);
	});
}

#[test]
fn notperson_credit_backfilled_when_attendee_attends() {
	// Four-player group, single round. BOB votes NotPerson on ALICE; CHARLIE/DAVE
	// vote Person on her. ALICE ends up Attended (2 yes, 1 no, no remaining). A
	// `NotPerson` vote awards nothing during reporting, but once ALICE is finalised
	// as attended `award_attendance_credits` backfills one credit per group co-member —
	// BOB's included — as awarded credits.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 50,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		start_scheduled_game(&schedule);
		for acc in [ALICE, BOB, CHARLIE, DAVE] {
			assert_ok!(sign_up_with_lite_invite(acc));
		}
		advance_to_reporting_phase(&schedule);

		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let charlie = AccountOrPerson::Account(CHARLIE);
		let dave = AccountOrPerson::Account(DAVE);

		assert_ok!(Game::report(
			RuntimeOrigin::signed(ALICE),
			build_report_with_opinion(&alice, |_| Report::Person),
		));
		assert_ok!(Game::report(
			RuntimeOrigin::signed(BOB),
			build_report_with_opinion(&bob, |target| if target == &alice {
				Report::NotPerson
			} else {
				Report::Person
			},),
		));
		assert_ok!(Game::report(
			RuntimeOrigin::signed(CHARLIE),
			build_report_with_opinion(&charlie, |_| Report::Person),
		));

		// After ALICE/BOB/CHARLIE: ALICE has yes=1 (CHARLIE), no=1 (BOB), remaining=1
		// → still Pending. BOB's NotPerson vote awarded nothing.
		let credit_from_bob = NftCredits::compute_nft_claim_credit(1, 0, &bob, &alice);
		assert_eq!(Players::<Test>::get(&alice).unwrap().early_attendance_enactment, None);
		assert!(!awarded_credits(&alice).contains(&credit_from_bob));

		// DAVE's Person vote tips ALICE to Attended (2 yes, 1 no, no remaining), so she
		// is early-enacted — but credit materialisation is deferred to player processing,
		// so BOB's credit is still not awarded.
		assert_ok!(Game::report(
			RuntimeOrigin::signed(DAVE),
			build_report_with_opinion(&dave, |_| Report::Person),
		));
		assert!(matches!(
			Players::<Test>::get(&alice).unwrap().early_attendance_enactment,
			Some(EarlyAttendanceEnactment { attendance: true, .. })
		));
		assert!(!awarded_credits(&alice).contains(&credit_from_bob));

		MOCK_UNIX_TIME.with(|v| {
			*v.borrow_mut() =
				Duration::from_secs(GameTimes::<Test>::reporting_end(&schedule) as u64 + 1)
		});
		advance_process(); // report -> player_process step1
		advance_process(); // run step1 (backfills ALICE's co-member credits)

		// ALICE attended, so she earns a credit from every co-member regardless of how
		// they voted — BOB's NotPerson credit is now awarded too.
		assert!(awarded_credits(&alice).contains(&credit_from_bob));
	});
}

#[test]
fn notperson_credit_absent_when_attestee_does_not_attend() {
	// BOB and CHARLIE both vote NotPerson on ALICE; ALICE never reports and is
	// enacted as not attended. `NotPerson` votes never award during reporting, and a
	// non-attendee gets no attendance backfill, so ALICE ends up with no credits.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 50,
			rounds: 1,
			max_group_size: 3,
			..Default::default()
		};
		start_scheduled_game(&schedule);
		for acc in [ALICE, BOB, CHARLIE] {
			assert_ok!(sign_up_with_lite_invite(acc));
		}
		advance_to_reporting_phase(&schedule);

		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let charlie = AccountOrPerson::Account(CHARLIE);

		let opinion = |target: &AccountOrPerson<AccountId32>| {
			if target == &alice {
				Report::NotPerson
			} else {
				Report::Person
			}
		};
		assert_ok!(Game::report(
			RuntimeOrigin::signed(BOB),
			build_report_with_opinion(&bob, opinion),
		));
		assert_ok!(Game::report(
			RuntimeOrigin::signed(CHARLIE),
			build_report_with_opinion(&charlie, opinion),
		));

		assert!(matches!(
			Players::<Test>::get(&alice).unwrap().early_attendance_enactment,
			Some(EarlyAttendanceEnactment { attendance: false, .. })
		));
		// NotPerson votes award nothing during reporting.
		assert!(awarded_credits(&alice).is_empty());

		MOCK_UNIX_TIME.with(|v| {
			*v.borrow_mut() =
				Duration::from_secs(GameTimes::<Test>::reporting_end(&schedule) as u64 + 1)
		});
		advance_process(); // report -> player_process step1
		advance_process(); // run step1 (no backfill for a non-attendee)

		// ALICE did not attend, so no credits are ever awarded to her.
		assert!(awarded_credits(&alice).is_empty());
	});
}

#[test]
fn notperson_credit_backfilled_when_attendee_already_attended() {
	// Four-player group, single round. ALICE/BOB/CHARLIE all report all-Person — at
	// that point ALICE is yes=2, no=0, remaining=1 → Attended early. DAVE then
	// reports NotPerson on ALICE: the vote awards nothing, but because ALICE attended
	// she earns a credit from every co-member (DAVE included), backfilled by
	// `award_attendance_credits` when she is processed.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 50,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		start_scheduled_game(&schedule);
		for acc in [ALICE, BOB, CHARLIE, DAVE] {
			assert_ok!(sign_up_with_lite_invite(acc));
		}
		advance_to_reporting_phase(&schedule);

		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let charlie = AccountOrPerson::Account(CHARLIE);
		let dave = AccountOrPerson::Account(DAVE);

		assert_ok!(Game::report(
			RuntimeOrigin::signed(ALICE),
			build_report_with_opinion(&alice, |_| Report::Person),
		));
		assert_ok!(Game::report(
			RuntimeOrigin::signed(BOB),
			build_report_with_opinion(&bob, |_| Report::Person),
		));
		assert_ok!(Game::report(
			RuntimeOrigin::signed(CHARLIE),
			build_report_with_opinion(&charlie, |_| Report::Person),
		));
		assert!(matches!(
			Players::<Test>::get(&alice).unwrap().early_attendance_enactment,
			Some(EarlyAttendanceEnactment { attendance: true, .. })
		));

		// DAVE reports NotPerson on the already-attended ALICE. The vote awards nothing,
		// and materialisation is deferred, so DAVE's credit is not present yet.
		assert_ok!(Game::report(
			RuntimeOrigin::signed(DAVE),
			build_report_with_opinion(&dave, |target| if target == &alice {
				Report::NotPerson
			} else {
				Report::Person
			},),
		));
		let credit_from_dave = NftCredits::compute_nft_claim_credit(1, 0, &dave, &alice);
		assert!(!awarded_credits(&alice).contains(&credit_from_dave));

		MOCK_UNIX_TIME.with(|v| {
			*v.borrow_mut() =
				Duration::from_secs(GameTimes::<Test>::reporting_end(&schedule) as u64 + 1)
		});
		advance_process(); // report -> player_process step1
		advance_process(); // run step1 (backfills ALICE's co-member credits)

		// ALICE attended, so the credit from DAVE is backfilled from group membership.
		assert!(awarded_credits(&alice).contains(&credit_from_dave));
	});
}

/// Every award the tree of `block` holds, in leaf order. Reads a whole tree's worth of chunks, so
/// it also sees awards the buffer's own count leaves out.
fn awards_of(block: BlockNumberFor<Test>) -> Vec<NftClaimCreditAward<AccountId32>> {
	NftCredits::block_awards(block, AWARDS_PER_TREE)
}

/// The leaf a credit awarded to `claimant` by `attester` in round 0 of game 1 contributes.
fn credit_leaf(
	attester: &AccountOrPerson<AccountId32>,
	claimant: &AccountOrPerson<AccountId32>,
) -> NftClaimCreditLeaf {
	let credit = NftCredits::compute_nft_claim_credit(1, 0, attester, claimant);
	NftCredits::compute_nft_claim_credit_leaf(claimant, &credit)
}

#[test]
fn awarded_credits_are_committed_to_the_awarding_block_root() {
	// Two players reporting `Person` on each other award one credit each. Both leaves are
	// buffered in the block the reports land in and committed as that block's tree by the
	// next block's `on_initialize`.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB]);

		let report_open = schedule.game_play_time;
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(report_open as u64));

		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();

		let tree_block = System::block_number();
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), report.clone()));
		assert_ok!(Game::report(RuntimeOrigin::signed(BOB), report));

		// ALICE reported first, so BOB's credit is the first leaf.
		let leaves = vec![credit_leaf(&alice, &bob), credit_leaf(&bob, &alice)];
		assert_eq!(
			awards_of(tree_block)
				.iter()
				.map(|award| NftCredits::compute_nft_claim_credit_leaf(
					&award.claimant,
					&award.credit
				))
				.collect::<Vec<_>>(),
			leaves,
		);
		assert_eq!(
			CreditBuffers::<Test>::get(tree_block),
			Some(CreditBuffer { game_index: 1, timestamp: report_open, awards: 2 })
		);
		// Nothing is committed until the block is over.
		assert_eq!(NftClaimCreditRoots::<Test>::iter().count(), 0);

		advance_process();

		let expected = NftClaimCreditTree {
			game_index: 1,
			root: binary_merkle_tree::merkle_root::<BlakeTwo256, _>(leaves).into(),
			leaf_count: 2,
			timestamp: report_open,
		};
		assert_eq!(NftClaimCreditRoots::<Test>::get(tree_block), Some(expected));
		assert_eq!(CreditBuffers::<Test>::get(tree_block), None);
		// The awards stay behind the root, so the block's claims are provable from state.
		assert_eq!(awards_of(tree_block).len(), 2);
		assert!(System::events().iter().any(|record| record.event ==
			RuntimeEvent::NftCredits(Event::<Test>::NftClaimCreditRootRecorded {
				block: tree_block,
				credit_root: expected,
			})));
	});
}

#[test]
fn a_built_credit_tree_is_queued_for_delivery() {
	// Only a block that really has a tree owes a delivery: an empty block commits nothing, so it
	// must not take a queue slot or a delivery sequence number.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB]);

		MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(schedule.game_play_time as u64));
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();

		let tree_block = System::block_number();
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), report));
		assert!(
			CreditTreeDeliveryQueue::<Test>::get().is_empty(),
			"nothing is queued before the block is over",
		);

		advance_process();
		assert_eq!(CreditTreeDeliveryQueue::<Test>::get().to_vec(), vec![(0, tree_block)]);
		assert_eq!(NextCreditTreeSequence::<Test>::get(), 1);

		// The next block awards no credit, so it builds no tree and queues nothing.
		advance_process();
		assert_eq!(CreditTreeDeliveryQueue::<Test>::get().to_vec(), vec![(0, tree_block)]);
		assert_eq!(NextCreditTreeSequence::<Test>::get(), 1);
	});
}

/// The leaf set of `block`'s tree, rebuilt the way an off-chain client has to: from the
/// `NftClaimCreditAwarded` events alone, ordered by the leaf index they carry. Each event names the
/// block whose tree commits it, which groups the events into one leaf set.
fn leaves_from_events(block: BlockNumberFor<Test>) -> Vec<NftClaimCreditLeaf> {
	let mut leaves = System::events()
		.iter()
		.filter_map(|record| match &record.event {
			RuntimeEvent::NftCredits(Event::<Test>::NftClaimCreditAwarded {
				claimant,
				credit,
				block: awarded_in,
				leaf_index,
			}) if *awarded_in == block =>
				Some((*leaf_index, NftCredits::compute_nft_claim_credit_leaf(claimant, credit))),
			_ => None,
		})
		.collect::<Vec<_>>();
	leaves.sort_by_key(|(leaf_index, _)| *leaf_index);
	assert_eq!(
		leaves.iter().map(|(leaf_index, _)| *leaf_index).collect::<Vec<_>>(),
		(0..leaves.len() as u32).collect::<Vec<_>>(),
		"the awarded credits must cover every leaf index of the block exactly once",
	);
	leaves.into_iter().map(|(_, leaf)| leaf).collect::<Vec<_>>()
}

#[test]
fn awarded_credit_events_yield_verifiable_inclusion_proofs() {
	// The proof a claimant presents on Asset Hub is built off chain from the block's
	// `NftClaimCreditAwarded` events, without replaying the block. Rebuild the leaf set from
	// them and check every leaf's inclusion proof verifies against the root the chain
	// committed for that block.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB, CHARLIE, DAVE]);
		MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(schedule.game_play_time as u64));

		let tree_block = System::block_number();
		for acc in [ALICE, BOB, CHARLIE] {
			let who = AccountOrPerson::Account(acc.clone());
			assert_ok!(Game::report(
				RuntimeOrigin::signed(acc),
				build_report_with_opinion(&who, |_| Report::Person),
			));
		}

		let leaves = leaves_from_events(tree_block);
		assert_eq!(
			leaves,
			awards_of(tree_block)
				.iter()
				.map(|award| NftCredits::compute_nft_claim_credit_leaf(
					&award.claimant,
					&award.credit
				))
				.collect::<Vec<_>>(),
		);

		advance_process();
		let credit_root =
			NftClaimCreditRoots::<Test>::get(tree_block).expect("the block awarded credits");
		assert_eq!(credit_root.leaf_count, leaves.len() as u32);

		for leaf_index in 0..credit_root.leaf_count {
			let proof =
				binary_merkle_tree::merkle_proof::<BlakeTwo256, _, _>(leaves.clone(), leaf_index);
			assert_eq!(CreditProofNode::from(proof.root), credit_root.root);
			assert!(binary_merkle_tree::verify_proof::<BlakeTwo256, _, _>(
				&credit_root.root.into(),
				proof.proof,
				proof.number_of_leaves,
				proof.leaf_index,
				&proof.leaf
			));
		}
	});
}

/// The block's awards, rebuilt the way an off-chain client has to once a block's awards have been
/// pruned: from the `NftClaimCreditAwarded` events alone, ordered by the leaf index they carry.
/// This is what `NftCredits::nft_claim_credit_proof_from_awards` takes.
fn awards_from_events(block: BlockNumberFor<Test>) -> Vec<NftClaimCreditAward<AccountId32>> {
	let mut awards = System::events()
		.iter()
		.filter_map(|record| match &record.event {
			RuntimeEvent::NftCredits(Event::<Test>::NftClaimCreditAwarded {
				claimant,
				credit,
				block: awarded_in,
				leaf_index,
			}) if *awarded_in == block => Some((
				*leaf_index,
				NftClaimCreditAward { claimant: claimant.clone(), credit: *credit },
			)),
			_ => None,
		})
		.collect::<Vec<_>>();
	awards.sort_by_key(|(leaf_index, _)| *leaf_index);
	awards.into_iter().map(|(_, award)| award).collect::<Vec<_>>()
}

/// Play one block of reporting in a group of four and return the tree block with the awards it
/// recorded, in leaf order, once the block's root is recorded.
fn award_credits_in_one_block() -> (BlockNumberFor<Test>, Vec<NftClaimCreditAward<AccountId32>>) {
	let schedule = GameSchedule::<u32, u128> {
		game_play_time: 100,
		rounds: 1,
		max_group_size: 4,
		..Default::default()
	};
	start_game_in_reporting_phase(&schedule, &[ALICE, BOB, CHARLIE, DAVE]);
	MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(schedule.game_play_time as u64));

	let tree_block = System::block_number();
	for acc in [ALICE, BOB, CHARLIE] {
		let who = AccountOrPerson::Account(acc.clone());
		assert_ok!(Game::report(
			RuntimeOrigin::signed(acc),
			build_report_with_opinion(&who, |_| Report::Person),
		));
	}
	let awards = awards_from_events(tree_block);
	advance_process();
	assert_eq!(awards_of(tree_block), awards);
	(tree_block, awards)
}

/// Assert that `proof` is the inclusion proof of `award` at `leaf_index` against `credit_root`,
/// the way Asset Hub verifies it.
fn assert_credit_proof(
	proof: &NftClaimCreditProof,
	credit_root: &NftClaimCreditTree,
	award: &NftClaimCreditAward<AccountId32>,
	leaf_index: u32,
) {
	assert_eq!(proof.credit, award.credit);
	assert_eq!(proof.leaf_index, leaf_index);
	// The root, the leaf count and the leaf are the verifier's own: it holds the tree and it
	// authenticated the claimant, so nothing here comes out of `proof`.
	let leaf = NftCredits::compute_nft_claim_credit_leaf(&award.claimant, &award.credit);
	assert!(binary_merkle_tree::verify_proof::<BlakeTwo256, _, _>(
		&credit_root.root.into(),
		proof.proof.iter().copied().map(H256::from).collect::<Vec<_>>(),
		credit_root.leaf_count,
		proof.leaf_index,
		&leaf
	));
}

#[test]
fn credit_proofs_api_serves_a_claimant_from_state_alone() {
	// The intended off-chain path: a claimant asks for one tree block and gets back a verifiable
	// proof per credit they hold there, without reading a single event.
	new_test_ext().execute_with(|| {
		let (tree_block, awards) = award_credits_in_one_block();
		let credit_root =
			NftClaimCreditRoots::<Test>::get(tree_block).expect("the block awarded credits");

		for claimant in [ALICE, BOB, CHARLIE, DAVE].map(AccountOrPerson::Account) {
			let expected = awards
				.iter()
				.enumerate()
				.filter(|(_, award)| award.claimant == claimant)
				.collect::<Vec<_>>();
			let proofs = NftCredits::nft_claim_credit_proofs(tree_block, &claimant)
				.expect("the block's awards are retained");
			assert_eq!(proofs.len(), expected.len(), "one proof per credit of {claimant:?}");
			for (proof, (leaf_index, award)) in proofs.iter().zip(expected) {
				assert_credit_proof(proof, &credit_root, award, leaf_index as u32);
			}
		}
	});
}

#[test]
fn credit_proofs_api_returns_nothing_for_a_claimant_the_block_awarded_nothing() {
	new_test_ext().execute_with(|| {
		let (tree_block, _) = award_credits_in_one_block();
		assert_eq!(
			NftCredits::nft_claim_credit_proofs(tree_block, &AccountOrPerson::Account(EVE)),
			Ok(vec![])
		);
	});
}

#[test]
fn credit_proofs_api_rejects_a_block_that_awarded_nothing() {
	new_test_ext().execute_with(|| {
		let (tree_block, _) = award_credits_in_one_block();
		assert_eq!(
			NftCredits::nft_claim_credit_proofs(tree_block + 1, &AccountOrPerson::Account(ALICE)),
			Err(NftClaimCreditProofError::UnknownCreditTree)
		);
	});
}

/// Award `count` credits of `game` to `count` distinct claimants, and return them in award order.
/// Awards directly rather than through a game, since a group is too small to fill more than one
/// chunk. A tree holds the credits of one game, so a second tree passes a second `game`.
fn award_credits(game: GameIdx, count: u32) -> Vec<AccountOrPerson<AccountId32>> {
	let claimants = (0..count)
		.map(|i| AccountOrPerson::Person(sp_io::hashing::blake2_256(&i.encode())))
		.collect::<Vec<_>>();
	for (i, claimant) in claimants.iter().enumerate() {
		let credit = sp_io::hashing::blake2_256(&(i as u32, b"credit").encode());
		assert_eq!(
			NftCredits::award_nft_claim_credit(game, claimant, credit, 0, 5_000),
			1,
			"award {i} must be recorded"
		);
	}
	claimants
}

#[test]
fn awards_past_the_first_chunk_keep_leaf_order() {
	// The leaf index the claims chain proves against is a position in the block's award sequence,
	// which chunking splits up. A block whose awards span three chunks must read back exactly as it
	// awarded.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let block = System::block_number();
		let count = AWARDS_PER_CHUNK * 2 + 5;

		let claimants = award_credits(1, count);

		assert_eq!(
			awards_of(block).into_iter().map(|award| award.claimant).collect::<Vec<_>>(),
			claimants
		);
		assert_eq!(
			NftClaimCreditAwards::<Test>::iter_prefix(block).count() as u32,
			count.div_ceil(AWARDS_PER_CHUNK),
			"one chunk per AWARDS_PER_CHUNK awards, the last one partly filled"
		);
		assert_eq!(CreditBuffers::<Test>::get(block).map(|info| info.awards), Some(count));
	});
}

#[test]
fn the_tree_commits_to_every_chunk_of_a_block() {
	// The root is built over the awards read back from the chunks, so a claimant whose leaf sits
	// in the last chunk must get a proof that verifies against it.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let block = System::block_number();
		let count = AWARDS_PER_CHUNK * 2 + 5;
		let claimants = award_credits(1, count);

		advance_process();

		let credit_root = NftClaimCreditRoots::<Test>::get(block).expect("the block awarded");
		assert_eq!(credit_root.leaf_count, count);

		let last = claimants.last().expect("the block awarded");
		let proofs = NftCredits::nft_claim_credit_proofs(block, last)
			.expect("the block's awards are retained");
		let proof = proofs.first().expect("the claimant holds one credit");
		assert_eq!(proof.leaf_index, count - 1);
		assert!(binary_merkle_tree::verify_proof::<BlakeTwo256, _, _>(
			&credit_root.root.into(),
			proof.proof.iter().copied().map(H256::from).collect::<Vec<_>>(),
			credit_root.leaf_count,
			proof.leaf_index,
			&NftCredits::compute_nft_claim_credit_leaf(last, &proof.credit)
		));
	});
}

#[test]
fn a_full_tree_spills_into_the_next_block() {
	// A full tree holds `AWARDS_PER_TREE` leaves, and awarding past that fills the next
	// block's buffer rather than losing the credit. The spilled awards start a leaf set of their
	// own, and their event names the block whose tree commits them.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let block = System::block_number();
		let spilled = 5;
		let claimants = award_credits(1, AWARDS_PER_TREE + spilled);

		assert_eq!(awards_of(block).len() as usize, AWARDS_PER_TREE as usize);
		assert_eq!(
			awards_of(block + 1).into_iter().map(|award| award.claimant).collect::<Vec<_>>(),
			claimants[AWARDS_PER_TREE as usize..]
		);
		assert_eq!(CreditBufferCursor::<Test>::get(), block + 1);
		assert_eq!(
			CreditBuffers::<Test>::get(block).map(|info| info.awards),
			Some(AWARDS_PER_TREE)
		);
		assert_eq!(CreditBuffers::<Test>::get(block + 1).map(|info| info.awards), Some(spilled));
		// The spilled leaves are indexed within the tree that commits them, not within the block
		// that earned them.
		let last = claimants.last().expect("the block awarded").clone();
		assert!(System::events().iter().any(|record| record.event ==
			RuntimeEvent::NftCredits(Event::<Test>::NftClaimCreditAwarded {
				claimant: last.clone(),
				credit: sp_io::hashing::blake2_256(
					&(AWARDS_PER_TREE + spilled - 1, b"credit").encode()
				),
				block: block + 1,
				leaf_index: spilled - 1,
			})));
		assert_eq!(NftClaimCreditBlocks::<Test>::get(&last).to_vec(), vec![block + 1]);
	});
}

#[test]
fn a_spilled_credit_is_committed_by_the_tree_that_holds_it() {
	// Two blocks, two roots, and a claimant whose leaf sits in the second. The proof must verify
	// against the root of the block the award landed in, which is the block the index names.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let block = System::block_number();
		let claimants = award_credits(1, AWARDS_PER_TREE + 5);

		advance_process(); // commits the full tree of `block`
		advance_process(); // commits the spill of `block + 1`

		let full = NftClaimCreditRoots::<Test>::get(block).expect("the first tree is full");
		let spill = NftClaimCreditRoots::<Test>::get(block + 1).expect("the spill has a tree");
		assert_eq!(full.leaf_count, AWARDS_PER_TREE);
		assert_eq!(spill.leaf_count, 5);
		assert_eq!(committed_leaf_count(), AWARDS_PER_TREE + 5);

		let last = claimants.last().expect("the block awarded");
		assert_eq!(
			NftCredits::nft_claim_credit_proofs(block, last),
			Ok(vec![]),
			"the full tree commits to none of the spilled credits"
		);
		let proofs =
			NftCredits::nft_claim_credit_proofs(block + 1, last).expect("the awards are retained");
		let proof = proofs.first().expect("the claimant holds one credit");
		assert_eq!(proof.leaf_index, 4);
		assert!(binary_merkle_tree::verify_proof::<BlakeTwo256, _, _>(
			&spill.root.into(),
			proof.proof.iter().copied().map(H256::from).collect::<Vec<_>>(),
			spill.leaf_count,
			proof.leaf_index,
			&NftCredits::compute_nft_claim_credit_leaf(last, &proof.credit)
		));
	});
}

#[test]
fn a_new_game_starts_a_tree_of_its_own() {
	// A tree carries one game index, and it must hold for every leaf under it, so awards of a
	// second game move on to the next buffer instead of joining a spill of the first.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let block = System::block_number();
		award_credits(1, 1);
		award_credits(2, 1);

		assert_eq!(awards_of(block).len(), 1);
		assert_eq!(awards_of(block + 1).len(), 1);
		assert_eq!(CreditBuffers::<Test>::get(block).map(|info| info.game_index), Some(1));
		assert_eq!(CreditBuffers::<Test>::get(block + 1).map(|info| info.game_index), Some(2));
	});
}

#[test]
fn a_swept_block_loses_every_chunk_it_held() {
	// The sweep removes a block's awards by clearing its chunks, so a block that filled several
	// must leave none behind. A chunk that outlived its block would sit in state for good, nothing
	// naming the block to remove it under any more.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let block = System::block_number();
		award_credits(1, AWARDS_PER_CHUNK * 2 + 5);
		advance_process();
		let credit_root =
			NftClaimCreditRoots::<Test>::get(block).expect("the block awarded credits");
		assert!(NftClaimCreditAwards::<Test>::iter_prefix(block).count() > 1);

		let due = expiry_deadline(credit_root.timestamp, AwardRetentionTtl::get());
		MOCK_UNIX_TIME.with(|time| *time.borrow_mut() = core::time::Duration::from_secs(due));
		assert_ok!(NftCredits::sweep_expired_awards(
			RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
			credit_root.timestamp,
			1
		));

		assert_eq!(NftClaimCreditAwards::<Test>::iter_prefix(block).count(), 0);
	});
}

/// Leave room for exactly `remaining` further credits of `game` in block `at`, by opening every
/// buffer the pallet allows and filling the last one to within `remaining` of a tree. Returns how
/// many credits the filler is.
///
/// The filler is written chunk by chunk rather than awarded one credit at a time. The result is a
/// real buffer, so the block it belongs to builds a tree over it like any other.
fn fill_credit_buffer(game: GameIdx, at: BlockNumberFor<Test>, remaining: u32) -> u32 {
	let filler = AWARDS_PER_TREE - remaining;
	let buffer = at + u64::from(MAX_PENDING_CREDIT_TREES - 1);
	for i in 0..filler {
		NftClaimCreditAwards::<Test>::try_append(
			buffer,
			i / AWARDS_PER_CHUNK,
			NftClaimCreditAward {
				claimant: AccountOrPerson::Person(sp_io::hashing::blake2_256(&i.encode())),
				credit: sp_io::hashing::blake2_256(&(i, b"filler").encode()),
			},
		)
		.expect("a chunk holds AWARDS_PER_CHUNK awards");
	}
	CreditBufferCursor::<Test>::put(buffer);
	CreditBuffers::<Test>::insert(
		buffer,
		CreditBuffer { game_index: game, timestamp: 5_000, awards: filler },
	);
	filler
}

/// Run blocks until every buffer has had its tree built, so that a test counting trees sees all of
/// them.
fn commit_every_pending_tree() {
	for _ in 0..=MAX_PENDING_CREDIT_TREES {
		if CreditBuffers::<Test>::iter().count() == 0 {
			return;
		}
		advance_process();
	}
	panic!("a buffer is still waiting for its tree");
}

/// A game of one round and groups of four, so a report carries three co-player entries and may
/// award three credits. Returns the game index.
fn start_game_for_a_three_credit_report() -> GameIdx {
	let schedule = GameSchedule::<u32, u128> {
		game_play_time: 100,
		rounds: 1,
		max_group_size: 4,
		..Default::default()
	};
	start_game_in_reporting_phase(&schedule, &[ALICE, BOB, CHARLIE, DAVE]);
	GameStore::<Test>::get().expect("the game is reporting").index
}

#[test]
fn a_report_that_does_not_fit_the_buffers_is_refused() {
	// A report awards all of its `Person` votes or none, so it is refused whole while fewer credits
	// than that can be recorded. Refusing keeps a credit from being earned and then dropped, and it
	// leaves the reporter's own state untouched to submit again.
	new_test_ext().execute_with(|| {
		let game = start_game_for_a_three_credit_report();
		let who = AccountOrPerson::Account(ALICE);
		let full_report = build_report_with_opinion(&who, |_| Report::Person);

		// One short of the three co-player entries the report may award.
		fill_credit_buffer(game, System::block_number(), 2);
		assert_eq!(NftCredits::remaining_credit_capacity(game), 2);

		assert_noop!(
			Game::report(RuntimeOrigin::signed(ALICE), full_report.clone()),
			indiv_pallet_game::Error::<Test>::CreditCapacityExhausted
		);
		assert_eq!(awarded_credit_count(), 0);
		assert!(!Players::<Test>::get(&who).expect("ALICE is registered").sent_report);

		// A refused report pays its fee, unlike the `Pays::No` of one that goes through, so it
		// cannot be replayed to spend the block for free.
		let refused = Game::report(RuntimeOrigin::signed(ALICE), full_report);
		assert_eq!(refused.expect_err("the report is refused").post_info.pays_fee, Pays::Yes);
	});
}

#[test]
fn a_report_that_exactly_fits_the_buffers_is_accepted() {
	// The refusal rests on what the report may award, not on what is left over afterwards. Capacity
	// for every entry is enough, even when the report then leaves the buffers full.
	new_test_ext().execute_with(|| {
		let game = start_game_for_a_three_credit_report();
		let who = AccountOrPerson::Account(ALICE);

		fill_credit_buffer(game, System::block_number(), 3);
		assert_eq!(NftCredits::remaining_credit_capacity(game), 3);

		assert_ok!(Game::report(
			RuntimeOrigin::signed(ALICE),
			build_report_with_opinion(&who, |_| Report::Person)
		));
		assert_eq!(awarded_credit_count(), 3);
		assert_eq!(NftCredits::remaining_credit_capacity(game), 0);
	});
}

#[test]
fn a_report_is_refused_on_its_person_votes_alone() {
	// A `NotPerson` vote awards nothing, so it needs no capacity. Room for the report's `Person`
	// votes is enough, however many entries the report carries.
	new_test_ext().execute_with(|| {
		let game = start_game_for_a_three_credit_report();
		let who = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let charlie = AccountOrPerson::Account(CHARLIE);

		// One slot, against a report of three entries.
		fill_credit_buffer(game, System::block_number(), 1);
		assert_eq!(NftCredits::remaining_credit_capacity(game), 1);

		assert_noop!(
			Game::report(
				RuntimeOrigin::signed(ALICE),
				build_report_with_opinion(&who, |member| if *member == bob || *member == charlie {
					Report::Person
				} else {
					Report::NotPerson
				})
			),
			indiv_pallet_game::Error::<Test>::CreditCapacityExhausted
		);
		assert_eq!(awarded_credit_count(), 0);

		assert_ok!(Game::report(
			RuntimeOrigin::signed(ALICE),
			build_report_with_opinion(&who, |member| if *member == bob {
				Report::Person
			} else {
				Report::NotPerson
			})
		));
		assert_eq!(awarded_credit_count(), 1);
		assert_eq!(NftCredits::remaining_credit_capacity(game), 0);
	});
}

#[test]
fn a_refused_report_is_accepted_once_a_block_commits_a_tree() {
	// Capacity comes back a tree at a time, so a reporter refused in one block submits again in a
	// later one. The refusal defers the report; it does not end the reporter's game.
	new_test_ext().execute_with(|| {
		let game = start_game_for_a_three_credit_report();
		let who = AccountOrPerson::Account(ALICE);

		fill_credit_buffer(game, System::block_number(), 0);
		assert_noop!(
			Game::report(
				RuntimeOrigin::signed(ALICE),
				build_report_with_opinion(&who, |_| Report::Person)
			),
			indiv_pallet_game::Error::<Test>::CreditCapacityExhausted
		);

		// One block, one tree built and one buffer's worth of capacity back.
		advance_process();
		assert_eq!(NftCredits::remaining_credit_capacity(game), AWARDS_PER_TREE);
		assert_ok!(Game::report(
			RuntimeOrigin::signed(ALICE),
			build_report_with_opinion(&who, |_| Report::Person)
		));
		assert_eq!(awarded_credit_count(), 3);
	});
}

#[test]
#[should_panic(expected = "a credit must have a buffer to go into")]
fn a_credit_with_no_buffer_left_is_a_defensive_failure() {
	// Every caller checks `remaining_credit_capacity` first, so awarding past the buffers is a bug.
	// A release runtime reports it as `NftClaimCreditDropped` and leaves the slot clear.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		fill_credit_buffer(1, System::block_number(), 0);
		assert_eq!(NftCredits::remaining_credit_capacity(1), 0);

		NftCredits::award_nft_claim_credit(
			1,
			&AccountOrPerson::Account(ALICE),
			sp_io::hashing::blake2_256(b"credit"),
			0,
			5_000,
		);
	});
}

#[test]
fn a_block_commits_a_tree_and_frees_capacity_for_another() {
	// A block builds one tree, so the window of buffers waiting for one slides with it and capacity
	// comes back a tree at a time. The limit is on the trees waiting, not on the credits a chain
	// awards over time.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		fill_credit_buffer(1, System::block_number(), 0);
		assert_eq!(NftCredits::remaining_credit_capacity(1), 0);

		advance_process();

		assert_eq!(NftCredits::remaining_credit_capacity(1), AWARDS_PER_TREE);
	});
}

#[test]
fn the_room_left_in_a_buffer_is_capacity_for_its_own_game_only() {
	// A tree carries one game index, so a credit of another game starts a buffer of its own and
	// what is left of this one is out of reach. Counting it would let the first award of a new game
	// pass the guard and then find no buffer to go into.
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		fill_credit_buffer(1, System::block_number(), 2);

		assert_eq!(NftCredits::remaining_credit_capacity(1), 2, "game 1 fills its own buffer");
		assert_eq!(
			NftCredits::remaining_credit_capacity(2),
			0,
			"game 2 needs a buffer of its own, and every one the pallet allows is open",
		);
	});
}

#[test]
fn pruned_tree_block_keeps_its_root_and_falls_back_to_the_events() {
	// A block whose awards the sweep has removed must cost no claimant their mint: the root
	// stays, and the awards rebuilt from the block's events still yield the same proof.
	new_test_ext().execute_with(|| {
		let (tree_block, awards) = award_credits_in_one_block();
		let credit_root =
			NftClaimCreditRoots::<Test>::get(tree_block).expect("the block awarded credits");
		let claimant = awards[0].claimant.clone();

		let due = expiry_deadline(credit_root.timestamp, AwardRetentionTtl::get());
		MOCK_UNIX_TIME.with(|time| *time.borrow_mut() = core::time::Duration::from_secs(due));
		assert_ok!(NftCredits::sweep_expired_awards(
			RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
			credit_root.timestamp,
			1
		));

		assert!(awards_of(tree_block).is_empty());
		// The root outlives the awards, so the credits are still mintable.
		assert_eq!(NftClaimCreditRoots::<Test>::get(tree_block), Some(credit_root));
		assert_eq!(
			NftCredits::nft_claim_credit_proofs(tree_block, &claimant),
			Err(NftClaimCreditProofError::AwardsPruned)
		);

		let proof = NftCredits::nft_claim_credit_proof_from_awards(tree_block, awards.clone(), 0)
			.expect("the block's awards rehash to its root");
		assert_credit_proof(&proof, &credit_root, &awards[0], 0);
	});
}

#[test]
fn credit_proof_from_awards_api_rejects_awards_that_do_not_match_the_recorded_root() {
	// Every way a caller can get the awards wrong is caught here rather than on Asset Hub: a
	// block that awarded nothing, an incomplete list, a leaf outside the tree, and a list in the
	// wrong order, which is the one an events reader can hit while holding every award.
	new_test_ext().execute_with(|| {
		let (tree_block, awards) = award_credits_in_one_block();
		let leaf_count = awards.len() as u32;
		assert!(leaf_count > 1, "the reordering case needs at least two awards");

		assert_eq!(
			NftCredits::nft_claim_credit_proof_from_awards(tree_block + 1, awards.clone(), 0),
			Err(NftClaimCreditProofError::UnknownCreditTree)
		);
		assert_eq!(
			NftCredits::nft_claim_credit_proof_from_awards(tree_block, awards[..1].to_vec(), 0),
			Err(NftClaimCreditProofError::LeafCountMismatch { expected: leaf_count })
		);
		assert_eq!(
			NftCredits::nft_claim_credit_proof_from_awards(tree_block, awards.clone(), leaf_count),
			Err(NftClaimCreditProofError::LeafIndexOutOfBounds)
		);

		let mut reordered = awards.clone();
		reordered.swap(0, 1);
		assert_eq!(
			NftCredits::nft_claim_credit_proof_from_awards(tree_block, reordered, 0),
			Err(NftClaimCreditProofError::RootMismatch)
		);
	});
}

/// `count` distinct leaves, standing in for a block's leaf set.
fn leaves(count: u32) -> Vec<NftClaimCreditLeaf> {
	(0..count)
		.map(|index| NftClaimCreditLeaf(sp_io::hashing::blake2_256(&index.encode())))
		.collect::<Vec<_>>()
}

#[test]
fn credit_tree_proofs_match_the_merkle_crate_at_every_index() {
	// The pallet holds its own copy of the tree layout Asset Hub's `verify_proof` rehashes along,
	// so it must give the root and siblings the crate gives, for leaf counts that promote an odd
	// node and those that do not.
	for count in (1..=17).chain([31, 32, 33, 64, 100]) {
		let leaves = leaves(count);
		let indices = (0..count).collect::<Vec<_>>();
		let (root, proofs) = NftCredits::credit_tree_proofs(&leaves, indices.iter().copied());

		assert_eq!(
			root,
			CreditProofNode::from(binary_merkle_tree::merkle_root::<BlakeTwo256, _>(
				leaves.clone()
			)),
			"root over {count} leaves"
		);
		for leaf_index in indices.iter().copied() {
			let expected =
				binary_merkle_tree::merkle_proof::<BlakeTwo256, _, _>(leaves.clone(), leaf_index);
			assert_eq!(
				proofs[leaf_index as usize],
				expected.proof.into_iter().map(CreditProofNode::from).collect::<Vec<_>>(),
				"siblings of leaf {leaf_index} of {count}"
			);
			assert!(
				binary_merkle_tree::verify_proof::<BlakeTwo256, _, _>(
					&root.into(),
					proofs[leaf_index as usize].iter().copied().map(H256::from),
					count,
					leaf_index,
					&leaves[leaf_index as usize]
				),
				"leaf {leaf_index} of {count} verifies"
			);
		}
	}
}

#[test]
fn credit_tree_proofs_serve_a_subset_of_indices_unchanged() {
	// A claimant asks about their own leaves only, so the proofs must not depend on which other
	// indices were asked for in the same call.
	let leaves = leaves(13);
	let (all_root, all_proofs) = NftCredits::credit_tree_proofs(&leaves, 0..13);

	let subset = [0, 5, 12];
	let (subset_root, subset_proofs) =
		NftCredits::credit_tree_proofs(&leaves, subset.iter().copied());
	assert_eq!(subset_root, all_root);
	for (proof, leaf_index) in subset_proofs.iter().zip(subset) {
		assert_eq!(proof, &all_proofs[leaf_index as usize]);
	}

	let (empty_root, empty_proofs) = NftCredits::credit_tree_proofs(&leaves, core::iter::empty());
	assert_eq!(empty_root, all_root);
	assert!(empty_proofs.is_empty());
}

#[test]
fn credit_proofs_api_serves_every_credit_of_a_claimant_that_holds_several() {
	// Each proof for the claimant with the most credits must be the one a single-index query
	// returns.
	new_test_ext().execute_with(|| {
		let (tree_block, awards) = award_credits_in_one_block();
		let credit_root =
			NftClaimCreditRoots::<Test>::get(tree_block).expect("the block awarded credits");
		let claimant = awards
			.iter()
			.max_by_key(|award| {
				awards.iter().filter(|other| other.claimant == award.claimant).count()
			})
			.expect("the block awarded credits")
			.claimant
			.clone();
		let expected = awards
			.iter()
			.enumerate()
			.filter(|(_, award)| award.claimant == claimant)
			.collect::<Vec<_>>();
		assert!(expected.len() > 1, "the claimant must hold several credits in the block");

		let proofs = NftCredits::nft_claim_credit_proofs(tree_block, &claimant)
			.expect("the block's awards are retained");
		assert_eq!(proofs.len(), expected.len());
		for (proof, (leaf_index, award)) in proofs.iter().zip(expected) {
			assert_credit_proof(proof, &credit_root, award, leaf_index as u32);
			// The same proof the per-index path builds, which rebuilds the tree for the one leaf.
			let single = NftCredits::nft_claim_credit_proof_from_awards(
				tree_block,
				awards.clone(),
				leaf_index as u32,
			)
			.expect("the block's awards rehash to its root");
			assert_eq!(proof, &single);
		}
	});
}

#[test]
fn credit_roots_api_lists_each_tree_block_with_its_root() {
	// A wallet's first query: the claimant's tree blocks resolved against the roots recorded
	// for them, so it knows which blocks to ask for proofs of and what each commits to.
	new_test_ext().execute_with(|| {
		let (tree_block, awards) = award_credits_in_one_block();
		let credit_root =
			NftClaimCreditRoots::<Test>::get(tree_block).expect("the block awarded credits");

		assert_eq!(
			NftCredits::nft_claim_credit_roots(&awards[0].claimant),
			vec![(tree_block, credit_root)],
			"the claimant's only tree block, with the root committing to their leaf",
		);
		assert_eq!(
			NftCredits::nft_claim_credit_roots(&AccountOrPerson::Account(EVE)),
			vec![],
			"a claimant with no credit has no root to mint against",
		);
	});
}

#[test]
fn credit_roots_api_omits_a_tree_block_before_its_root_is_recorded() {
	// A block's root is only recorded in the next block, so a wallet must not be
	// pointed at a block it cannot yet prove anything against.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB]);
		let tree_block = System::block_number();
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), report));

		let bob = AccountOrPerson::Account(BOB);
		assert_eq!(NftClaimCreditBlocks::<Test>::get(&bob).to_vec(), vec![tree_block]);
		assert_eq!(NftCredits::nft_claim_credit_roots(&bob), vec![]);

		advance_process();
		let credit_root =
			NftClaimCreditRoots::<Test>::get(tree_block).expect("the block awarded credits");
		assert_eq!(NftCredits::nft_claim_credit_roots(&bob), vec![(tree_block, credit_root)]);
	});
}

#[test]
fn credit_blocks_api_reports_a_block_as_pending_then_committed_then_removed() {
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB]);
		let tree_block = System::block_number();
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), report));
		let bob = AccountOrPerson::Account(BOB);

		assert_eq!(
			NftCredits::nft_claim_credit_blocks(&bob),
			vec![(tree_block, NftClaimCreditBlockState::Pending)]
		);

		advance_process();
		let credit_root =
			NftClaimCreditRoots::<Test>::get(tree_block).expect("the block awarded credits");
		assert_eq!(
			NftCredits::nft_claim_credit_blocks(&bob),
			vec![(tree_block, NftClaimCreditBlockState::Committed(credit_root))]
		);

		assert_ok!(NftCredits::receive_tree_deletions(
			claims_chain_origin(),
			bounded_vec![tree_block]
		));
		assert_eq!(
			NftCredits::nft_claim_credit_blocks(&bob),
			vec![(tree_block, NftClaimCreditBlockState::Removed)]
		);
		assert_eq!(NftCredits::nft_claim_credit_blocks(&AccountOrPerson::Account(EVE)), vec![]);
	});
}

#[test]
fn credit_apis_walk_a_wallet_from_claimant_to_verified_proof() {
	// The whole off-chain path in two queries: the roots API names the tree blocks, the proofs
	// API turns one of them into proofs that verify against the root it named.
	new_test_ext().execute_with(|| {
		let (_, awards) = award_credits_in_one_block();
		let claimant = awards[0].claimant.clone();

		let roots = NftCredits::nft_claim_credit_roots(&claimant);
		let (tree_block, credit_root) = roots.first().expect("the claimant holds a credit");

		let proofs = NftCredits::nft_claim_credit_proofs(*tree_block, &claimant)
			.expect("the block's awards are retained");
		let expected = awards
			.iter()
			.enumerate()
			.filter(|(_, award)| award.claimant == claimant)
			.collect::<Vec<_>>();
		assert_eq!(proofs.len(), expected.len(), "one proof per credit of the claimant");
		for (proof, (leaf_index, award)) in proofs.iter().zip(expected) {
			assert_credit_proof(proof, credit_root, award, leaf_index as u32);
		}
	});
}

#[test]
fn block_awarding_no_credit_records_no_root() {
	new_test_ext().execute_with(|| {
		let idle_block = System::block_number();
		advance_process();

		assert_eq!(NftClaimCreditRoots::<Test>::get(idle_block), None);
		assert_eq!(NftClaimCreditRoots::<Test>::iter().count(), 0);
	});
}

#[test]
fn every_credit_of_a_multi_round_game_is_awarded_exactly_once() {
	// The credit slot has to name the same bit whether `report` or the attendance backfill
	// reaches it, across every round and every position in a group. Two co-players sharing a
	// slot would silently swallow one of their credits, and a slot that differs between the
	// two paths would award one credit twice.
	new_test_ext().execute_with(|| {
		let players = [ALICE, BOB, CHARLIE, DAVE]
			.map(AccountOrPerson::Account)
			.into_iter()
			.collect::<Vec<_>>();
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 2,
			max_group_size: 4,
			..Default::default()
		};

		run_game_scenario(schedule.clone(), &players, |player| {
			Some(build_report_with_opinion(player, |_| Report::Person))
		});

		// Every player attends and plays both rounds in a group of four, so each earns one
		// credit per co-player per round.
		let expected = schedule.rounds as usize * (schedule.max_group_size as usize - 1);
		for player in &players {
			let credits = awarded_credits(player);
			assert_eq!(credits.len(), expected, "{player:?} should earn every credit once");
			let mut deduplicated = credits.clone();
			deduplicated.sort();
			deduplicated.dedup();
			assert_eq!(deduplicated.len(), credits.len(), "{player:?} has a credit twice");
		}
		assert_eq!(awarded_credit_count(), players.len() * expected);
		assert_eq!(committed_leaf_count() as usize, players.len() * expected);
	});
}

/// Stores one awarded credit entry for each of `players` players of game `game_index`.
fn put_awarded_credits(game_index: GameIdx, players: u32) {
	let mut credits = AwardedCredits::default();
	credits.insert(0);
	for i in 0..players {
		let mut alias = [0u8; 32];
		let i_bytes = i.to_le_bytes();
		alias[..i_bytes.len()].copy_from_slice(&i_bytes);
		let player = AccountOrPerson::<AccountId32>::Person(alias);
		AwardedNftClaimCredits::<Test>::insert(game_index, player, credits);
	}
}

/// `clear_game_credits` reports the entries that it clears and whether entries remain.
///
/// The test commits the entries first. A clear with a limit removes every uncommitted entry in one
/// pass, so the limit only applies to committed entries.
#[test]
fn clear_game_credits_reports_the_entries_it_clears() {
	let mut ext = new_test_ext();
	ext.execute_with(|| {
		put_awarded_credits(0, 250);
		put_awarded_credits(7, 3);
	});
	ext.commit_all().expect("the test storage commits");

	ext.execute_with(|| {
		let cleared = <NftCredits as AwardCredits<AccountId32>>::clear_game_credits(0, 100);
		assert_eq!(cleared.loops, 100);
		assert!(cleared.maybe_cursor.is_some(), "entries remain");
		assert_eq!(AwardedNftClaimCredits::<Test>::iter_prefix(0).count(), 150);
	});
	// The next clear runs in a later block.
	ext.commit_all().expect("the test storage commits");

	ext.execute_with(|| {
		let cleared = <NftCredits as AwardCredits<AccountId32>>::clear_game_credits(0, 200);
		assert_eq!(cleared.loops, 150);
		assert!(cleared.maybe_cursor.is_none(), "no entry remains");
		assert_eq!(AwardedNftClaimCredits::<Test>::iter_prefix(0).count(), 0);
		assert_eq!(
			AwardedNftClaimCredits::<Test>::iter_prefix(7).count(),
			3,
			"the entries of another game stay"
		);
	});
}

/// Step 2 of the player process charges the chunks of credit entries that it clears. The game
/// continues while it holds credit entries, also when the index maps are empty.
#[test]
fn process_players_clears_the_credit_entries_in_chunks() {
	type GameWeight = <Test as indiv_pallet_game::Config>::WeightInfo;
	let step_weight = |chunks: u64| {
		GameWeight::game_step_base()
			.saturating_add(GameWeight::player_process_step2())
			.saturating_add(GameWeight::player_process_step2_inner_loop().saturating_mul(chunks))
	};
	let process_players = || -> PostDispatchInfo {
		RuntimeCall::Game(indiv_pallet_game::Call::process_players {
			game_index: 0,
			discriminator: 0,
		})
		.dispatch(frame_system::RawOrigin::Authorized.into())
		.expect("the step runs")
	};

	let mut ext = new_test_ext();
	ext.execute_with(|| {
		GameStore::<Test>::put(GameInfo {
			index: 0,
			registration_ends: 0,
			shuffle_deadline: 0,
			game_date: 0,
			report_ends: 0,
			state: GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices },
			max_group_size: 2,
			rounds: 1,
			pending_attendance: 0,
			airdrops_scheduled: 0,
			tenure_claim_opens: 0,
		});
		put_awarded_credits(0, 250);
		put_awarded_credits(7, 3);
		// The index maps hold fewer entries than the credits. The first step clears them.
		for i in 0..30u32 {
			let player = AccountOrPerson::<AccountId32>::Person([i as u8; 32]);
			IndexToPlayer::<Test>::insert((0u8, i), &player);
			PlayerToIndex::<Test>::insert(&player, BoundedVec::truncate_from(vec![i]));
		}
		// The step budget is half of the block weight. It covers 2 chunks.
		MockBlockWeight::set(&Some(step_weight(2).saturating_mul(2)));
	});
	ext.commit_all().expect("the test storage commits");

	ext.execute_with(|| {
		let post = process_players();
		assert_eq!(post.actual_weight, Some(step_weight(2)));
		assert_eq!(AwardedNftClaimCredits::<Test>::iter_prefix(0).count(), 50);
		assert_eq!(IndexToPlayer::<Test>::iter().count(), 0);
		assert_eq!(PlayerToIndex::<Test>::iter().count(), 0);
		assert!(GameStore::<Test>::get().is_some(), "the game continues");
	});
	// The next step runs in a later block.
	ext.commit_all().expect("the test storage commits");

	ext.execute_with(|| {
		let post = process_players();
		assert_eq!(post.actual_weight, Some(step_weight(1)));
		assert_eq!(AwardedNftClaimCredits::<Test>::iter_prefix(0).count(), 0);
		assert_eq!(
			AwardedNftClaimCredits::<Test>::iter_prefix(7).count(),
			3,
			"the entries of another game stay"
		);
		assert!(GameStore::<Test>::get().is_none(), "the game is removed");
	});
}

#[test]
fn credit_slots_are_dropped_when_the_game_ends() {
	// The mask names group positions, which only the per-game index maps resolve, so it is
	// drained with them rather than left behind for every game the chain ever runs.
	new_test_ext().execute_with(|| {
		let players = [ALICE, BOB].map(AccountOrPerson::Account).into_iter().collect::<Vec<_>>();
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};

		run_game_scenario(schedule, &players, |player| {
			Some(build_report_with_opinion(player, |_| Report::Person))
		});

		assert_eq!(awarded_credit_count(), 2, "the game did award credits");
		assert_eq!(AwardedNftClaimCredits::<Test>::iter().count(), 0);
		// What outlives the game is the commitment, and where to find it.
		assert_eq!(committed_leaf_count(), 2);
		for player in &players {
			assert!(!NftClaimCreditBlocks::<Test>::get(player).is_empty());
		}
	});
}

/// The place `player` holds in their group in `round`, as [`Pallet::credit_slot`] counts it.
fn group_position(player: &AccountOrPerson<AccountId32>, round: RoundIndex) -> AttesterPosition {
	let game = indiv_pallet_game::Game::<Test>::get().expect("game exists");
	let player_count = match game.state {
		GameState::Reporting { player_count } => player_count,
		_ => panic!("game must be in Reporting state"),
	};
	let index = PlayerToIndex::<Test>::get(player).expect("player has indices")[round as usize];
	let groups = GroupsSetting { full_group_size: game.max_group_size, player_count };
	let group_index = groups.group_index_from_player_index(index);
	groups
		.group_members(group_index)
		.position(|member| member == index)
		.expect("a player is a member of their own group") as AttesterPosition
}

#[test]
fn award_marks_the_attester_position_of_the_reporting_co_player() {
	// The stored mask must mark the slot of the co-player that awarded the credit, and only
	// that one: a wrong slot would let the attendance backfill award the same credit again.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB, CHARLIE, DAVE]);
		MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(schedule.game_play_time as u64));

		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let charlie = AccountOrPerson::Account(CHARLIE);
		let (alice_slot, bob_slot, charlie_slot) =
			(group_position(&alice, 0), group_position(&bob, 0), group_position(&charlie, 0));

		assert_ok!(Game::report(
			RuntimeOrigin::signed(ALICE),
			build_report_with_opinion(&alice, |_| Report::Person),
		));

		// BOB holds ALICE's credit, in ALICE's slot: not his own, and not a silent co-player's.
		let awarded = AwardedNftClaimCredits::<Test>::get(1, &bob);
		assert!(awarded.contains(NftCredits::credit_slot(0, alice_slot)));
		assert!(!awarded.contains(NftCredits::credit_slot(0, bob_slot)));
		assert!(!awarded.contains(NftCredits::credit_slot(0, charlie_slot)));
		assert_eq!(awarded.count(), 1);

		// ALICE reported on others and nobody on her, so her own mask stays empty.
		assert_eq!(AwardedNftClaimCredits::<Test>::get(1, &alice), AwardedCredits::default());

		// A second award of the same credit records nothing further: the mask refuses it.
		let credit = NftCredits::compute_nft_claim_credit(1, 0, &alice, &bob);
		let awards_recorded = NftCredits::award_nft_claim_credit(
			1,
			&bob,
			credit,
			NftCredits::credit_slot(0, alice_slot),
			0,
		);
		assert_eq!(awards_recorded, 0);
	});
}

#[test]
fn awarded_credits_records_slots_within_capacity_only() {
	let mut awarded = AwardedCredits::default();
	assert_eq!(awarded.count(), 0);

	awarded.insert(0);
	awarded.insert(AwardedCredits::CAPACITY - 1);
	assert!(awarded.contains(0));
	assert!(awarded.contains(AwardedCredits::CAPACITY - 1));
	assert!(!awarded.contains(1));
	assert_eq!(awarded.count(), 2);

	// A slot the set cannot hold is neither recorded nor reported, rather than wrapping onto
	// another slot and swallowing that credit.
	assert!(!AwardedCredits::within_capacity(AwardedCredits::CAPACITY));
	awarded.insert(AwardedCredits::CAPACITY);
	assert!(!awarded.contains(AwardedCredits::CAPACITY));
	assert_eq!(awarded.count(), 2);
}

#[test]
fn credit_blocks_index_records_each_tree_block_once() {
	// The index maps a claimant to the blocks whose tree holds a credit of theirs. A block is
	// recorded once however many credits it awards the claimant, and blocks accumulate in
	// ascending order across the game.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB, CHARLIE, DAVE]);
		MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(schedule.game_play_time as u64));

		// ALICE and BOB report in the same block, so CHARLIE earns two credits in it.
		let first_block = System::block_number();
		for acc in [ALICE, BOB] {
			let who = AccountOrPerson::Account(acc.clone());
			assert_ok!(Game::report(
				RuntimeOrigin::signed(acc),
				build_report_with_opinion(&who, |_| Report::Person),
			));
		}

		advance_process();

		// CHARLIE reports in the next block, awarding ALICE a credit there.
		let second_block = System::block_number();
		let charlie = AccountOrPerson::Account(CHARLIE);
		assert_ok!(Game::report(
			RuntimeOrigin::signed(CHARLIE),
			build_report_with_opinion(&charlie, |_| Report::Person),
		));

		let alice = AccountOrPerson::Account(ALICE);
		assert_eq!(
			NftClaimCreditBlocks::<Test>::get(&alice).to_vec(),
			vec![first_block, second_block]
		);
		// Two credits in one block, one entry, and none for the block CHARLIE only reported in.
		assert_eq!(awarded_credits(&charlie).len(), 2, "CHARLIE is reported on by ALICE and BOB");
		assert_eq!(NftClaimCreditBlocks::<Test>::get(&charlie).to_vec(), vec![first_block]);

		// Every indexed block commits a tree the claimant can prove inclusion against.
		advance_process();
		for block in NftClaimCreditBlocks::<Test>::get(&alice) {
			assert!(NftClaimCreditRoots::<Test>::contains_key(block));
		}
	});
}

#[test]
fn credit_blocks_index_drops_its_oldest_block_when_full() {
	// The index is a bounded ring: a claimant with more tree blocks than it holds loses the
	// oldest, while the credit itself is still awarded and committed.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB, CHARLIE, DAVE]);
		MOCK_UNIX_TIME
			.with(|t| *t.borrow_mut() = Duration::from_secs(schedule.game_play_time as u64));
		MaxCreditBlocksPerClaimant::set(&1);

		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		assert_ok!(Game::report(
			RuntimeOrigin::signed(BOB),
			build_report_with_opinion(&bob, |_| Report::Person),
		));

		advance_process();

		let last_block = System::block_number();
		let charlie = AccountOrPerson::Account(CHARLIE);
		assert_ok!(Game::report(
			RuntimeOrigin::signed(CHARLIE),
			build_report_with_opinion(&charlie, |_| Report::Person),
		));

		assert_eq!(NftClaimCreditBlocks::<Test>::get(&alice).to_vec(), vec![last_block]);
		assert_eq!(
			awarded_credits(&alice).len(),
			2,
			"both credits are awarded, only the older block falls out of the index"
		);
	});
}

#[test]
fn credit_is_committed_once_and_keeps_its_first_tree_block() {
	// Both players report `Person`, so every credit of the game is awarded during
	// reporting. The attendance backfill walks the very same credits again: it must leave
	// their tree block alone and contribute no second leaf, otherwise the claimant could
	// mint twice from one credit, or look for their leaf in the wrong block's tree.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 2,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB]);

		let report_open = schedule.game_play_time;
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(report_open as u64));

		let report_block = System::block_number();
		let report: FullReport<Test> =
			vec![vec![Report::Person].try_into().unwrap()].try_into().unwrap();
		assert_ok!(Game::report(RuntimeOrigin::signed(ALICE), report.clone()));
		assert_ok!(Game::report(RuntimeOrigin::signed(BOB), report));

		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let credit_for_alice = NftCredits::compute_nft_claim_credit(1, 0, &bob, &alice);

		// Run the backfill in a later block than the reports.
		let backfill_time = GameTimes::<Test>::reporting_end(&schedule) + 1;
		MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(backfill_time as u64));
		while indiv_pallet_game::Game::<Test>::get().is_some() {
			advance_process();
		}
		advance_process(); // commit the last block's leaves, if any

		// The credit is awarded once, in the reporting block, and the backfill adds neither a
		// second leaf nor a second block to look for one in.
		assert!(awarded_credits(&alice).contains(&credit_for_alice));
		assert_eq!(awarded_credit_count(), 2);
		assert_eq!(committed_leaf_count(), 2);
		assert_eq!(NftClaimCreditBlocks::<Test>::get(&alice).to_vec(), vec![report_block]);

		// The root info is written after the award, so the backfill blocks, whose awards were all
		// refused, leave none behind. In the reverse order the info would be set over a buffer with
		// no awards, and that block would record a root over no leaves.
		assert_eq!(CreditBuffers::<Test>::iter().count(), 0);
		assert_eq!(NftClaimCreditRoots::<Test>::iter().count(), 1);
		assert!(NftClaimCreditRoots::<Test>::get(report_block).is_some());
	});
}

/// A zero-length window retains nothing, leaving every claim on the events fallback.
#[test]
#[should_panic(expected = "`AwardRetentionTtl` must be greater than zero")]
fn integrity_test_rejects_a_zero_award_window() {
	new_test_ext().execute_with(|| {
		AwardRetentionTtl::set(&0);
		<Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

/// Awards outliving their root would prove nothing, the root being what a proof is checked
/// against.
#[test]
#[should_panic(expected = "AwardRetentionTtl")]
fn integrity_test_rejects_awards_outliving_their_root() {
	new_test_ext().execute_with(|| {
		AwardRetentionTtl::set(&(NftCredits::root_ttl() + 1));
		<Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

/// The credit tree delivery to the NFT claims chain: the queue the `on_initialize` commit feeds,
/// the offchain-worker-driven `send_credit_trees` and the `replay_credit_trees` repair.
mod credit_tree_delivery {
	use super::*;
	use frame_support::{dispatch::GetDispatchInfo, weights::Weight};
	use sp_runtime::{
		transaction_validity::{TransactionSource, TransactionValidityError},
		DispatchError,
	};

	/// Records the credit tree of `block` and queues it for delivery, as a block that awarded
	/// credits does at the following block's `on_initialize`.
	fn queue_credit_tree(block: u64) -> NftClaimCreditTree {
		let tree = NftClaimCreditTree {
			game_index: 7,
			root: CreditProofNode([block as u8; 32]),
			leaf_count: 3,
			timestamp: 1_000 + block as u32,
		};
		NftClaimCreditRoots::<Test>::insert(block, tree);
		NftCredits::queue_credit_tree_delivery(block);
		tree
	}

	/// The blocks to replay, as `replay_credit_trees` takes them.
	fn replay_blocks(blocks: Vec<u64>) -> BoundedVec<u64, MaxCreditTreesPerMessage> {
		BoundedVec::try_from(blocks).expect("the list fits MaxCreditTreesPerMessage")
	}

	fn authorized_origin() -> RuntimeOrigin {
		frame_system::RawOrigin::Authorized.into()
	}

	fn set_time(secs: u64) {
		MOCK_UNIX_TIME.with(|time| *time.borrow_mut() = Duration::from_secs(secs));
	}

	#[test]
	fn send_credit_trees_delivers_the_queue_and_clears_it() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			let first = queue_credit_tree(10);
			let second = queue_credit_tree(12);

			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));

			let batch = last_sent_credit_tree_batch();
			assert_eq!(batch.trees.len(), 2);
			assert_eq!(batch.trees[0].sequence, Some(0));
			assert_eq!(batch.trees[0].block, 10);
			assert_eq!(batch.trees[0].tree, first);
			assert_eq!(batch.trees[1].sequence, Some(1));
			assert_eq!(batch.trees[1].block, 12);
			assert_eq!(batch.trees[1].tree, second);

			assert!(CreditTreeDeliveryQueue::<Test>::get().is_empty());
			assert!(recorded_events().contains(&RuntimeEvent::NftCredits(
				Event::CreditTreesSent { trees: bounded_vec![(0, 10), (1, 12)] }
			)));
			// The trees themselves stay: a claimant still needs them to build a proof.
			assert_eq!(NftClaimCreditRoots::<Test>::get(10), Some(first));
		});
	}

	#[test]
	fn send_credit_trees_sends_at_most_one_message_worth() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			// One tree more than a message can carry.
			for block in 1..=MaxCreditTreesPerMessage::get() as u64 + 1 {
				queue_credit_tree(block);
			}

			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));

			assert_eq!(
				last_sent_credit_tree_batch().trees.len(),
				MaxCreditTreesPerMessage::get() as usize
			);
			let leftover_sequence = MaxCreditTreesPerMessage::get() as u64;
			assert_eq!(
				CreditTreeDeliveryQueue::<Test>::get().to_vec(),
				vec![(leftover_sequence, leftover_sequence + 1)]
			);

			// The leftover goes out in the next round.
			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), leftover_sequence, 0));
			assert_eq!(last_sent_credit_tree_batch().trees.len(), 1);
			assert!(CreditTreeDeliveryQueue::<Test>::get().is_empty());
		});
	}

	/// A channel sized for `n` trees must carry `n` trees: the room the pallet asks for and the
	/// capacity it derives back from the channel are the same computation, and the message it then
	/// builds has to fit what the router takes. This is the setup `send_credit_trees`' benchmark
	/// runs, which only fails once the message goes out over a real router.
	#[test]
	fn a_channel_sized_for_a_message_carries_exactly_that_message() {
		// `MaxCreditTreesPerMessage` is a `pub storage` value, so reading it needs externalities.
		let max = new_test_ext().execute_with(MaxCreditTreesPerMessage::get);

		for trees in 1..=max {
			new_test_ext().execute_with(|| {
				// `frame_system` drops events deposited at block zero.
				System::set_block_number(1);
				set_claims_max_message_size(NftCredits::credit_tree_channel_size(trees));
				for block in 1..=max as u64 {
					queue_credit_tree(block);
				}

				assert_eq!(NftCredits::max_credit_trees_per_message(), Some(trees));
				assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));

				assert_eq!(last_sent_credit_tree_batch().trees.len(), trees as usize);
				assert_eq!(CreditTreeDeliveryQueue::<Test>::get().len() as u32, max - trees);
			});
		}
	}

	#[test]
	fn send_credit_trees_keeps_the_queue_without_a_channel() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);
			close_claims_channel();

			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));

			assert!(sent_credit_tree_xcms().is_empty());
			assert_eq!(CreditTreeDeliveryQueue::<Test>::get().to_vec(), vec![(0, 10)]);
			assert!(
				recorded_events().contains(&RuntimeEvent::NftCredits(Event::CreditTreeSendFailed))
			);
		});
	}

	#[test]
	fn send_credit_trees_keeps_the_queue_when_the_xcm_fails() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);
			fail_credit_tree_xcms(true);

			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));

			assert!(sent_credit_tree_xcms().is_empty());
			assert_eq!(CreditTreeDeliveryQueue::<Test>::get().to_vec(), vec![(0, 10)]);
			assert!(
				recorded_events().contains(&RuntimeEvent::NftCredits(Event::CreditTreeSendFailed))
			);

			// The next cycle's retry goes through and drains the same tree.
			fail_credit_tree_xcms(false);
			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));
			assert_eq!(last_sent_credit_tree_batch().trees.len(), 1);
			assert!(CreditTreeDeliveryQueue::<Test>::get().is_empty());
		});
	}

	#[test]
	fn send_credit_trees_drops_a_queued_block_whose_tree_is_gone() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);
			queue_credit_tree(12);
			NftClaimCreditRoots::<Test>::remove(10);

			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));

			let batch = last_sent_credit_tree_batch();
			assert_eq!(batch.trees.len(), 1);
			assert_eq!(batch.trees[0].block, 12);
			assert!(CreditTreeDeliveryQueue::<Test>::get().is_empty());
			// Only the tree that was sent is listed, and the sequence spent on the one that was
			// not is reported on its own.
			assert!(recorded_events().contains(&RuntimeEvent::NftCredits(
				Event::CreditTreesSent { trees: bounded_vec![(1, 12)] }
			)));
			assert!(recorded_events().contains(&RuntimeEvent::NftCredits(
				Event::CreditTreeDeliverySkipped { sequence: 0, block: 10 }
			)));
		});
	}

	#[test]
	fn send_credit_trees_clears_the_queue_with_nothing_left_to_send() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);
			NftClaimCreditRoots::<Test>::remove(10);

			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));

			assert!(sent_credit_tree_xcms().is_empty());
			assert!(CreditTreeDeliveryQueue::<Test>::get().is_empty());
			assert!(recorded_events().contains(&RuntimeEvent::NftCredits(
				Event::CreditTreesSent { trees: bounded_vec![] }
			)));
			// The spent sequence is reported, because the gap it leaves on the claims chain is
			// the one a replay cannot fill.
			assert!(recorded_events().contains(&RuntimeEvent::NftCredits(
				Event::CreditTreeDeliverySkipped { sequence: 0, block: 10 }
			)));
		});
	}

	#[test]
	fn send_credit_trees_refunds_down_to_the_trees_it_sent() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);

			let pre_dispatch =
				Call::<Test>::send_credit_trees { first_sequence: 0, discriminator: 0 }
					.get_dispatch_info()
					.call_weight;
			let post =
				NftCredits::send_credit_trees(authorized_origin(), 0, 0).expect("sending succeeds");

			let actual = post.actual_weight.expect("the weight is refunded");
			assert_eq!(actual, <MockWeightInfo as WeightInfo>::send_credit_trees(1));
			assert!(actual.all_lt(pre_dispatch), "{actual:?} must be below {pre_dispatch:?}");
		});
	}

	#[test]
	fn send_credit_trees_rejects_any_other_origin() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);

			assert_noop!(
				NftCredits::send_credit_trees(RuntimeOrigin::signed(ALICE), 0, 0),
				DispatchError::BadOrigin
			);
			assert_noop!(
				NftCredits::send_credit_trees(RuntimeOrigin::root(), 0, 0),
				DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn a_full_delivery_queue_reports_the_tree_it_could_not_take() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			for block in 1..=MaxQueuedCreditTrees::get() as u64 {
				queue_credit_tree(block);
			}

			queue_credit_tree(100);

			// The overflowing tree consumes no sequence number, so the claims chain never sees a
			// gap for a message that was never sent.
			assert_eq!(NextCreditTreeSequence::<Test>::get(), MaxQueuedCreditTrees::get() as u64);
			assert_eq!(
				CreditTreeDeliveryQueue::<Test>::get().len(),
				MaxQueuedCreditTrees::get() as usize
			);
			assert!(recorded_events().contains(&RuntimeEvent::NftCredits(
				Event::CreditTreeDeliveryDropped { block: 100 }
			)));
			// The tree stays, so a replay can still deliver it.
			assert!(NftClaimCreditRoots::<Test>::contains_key(100));
		});
	}

	#[test]
	fn authorize_send_credit_trees_accepts_a_local_transaction() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);

			let (validity, weight) =
				NftCredits::authorize_send_credit_trees(TransactionSource::Local, &0)
					.expect("valid");

			assert_eq!(weight, Weight::zero());
			assert!(!validity.propagate);
			assert!(validity.priority > 0);
		});
	}

	#[test]
	fn authorize_send_credit_trees_rejects_an_external_transaction() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);

			assert_eq!(
				NftCredits::authorize_send_credit_trees(TransactionSource::External, &0),
				Err(AuthorizeInvalidity::TransactionNotLocal.into())
			);
		});
	}

	#[test]
	fn authorize_send_credit_trees_rejects_an_empty_queue() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			assert_eq!(
				NftCredits::authorize_send_credit_trees(TransactionSource::Local, &0),
				Err(AuthorizeInvalidity::NoQueuedCreditTrees.into())
			);
		});
	}

	#[test]
	fn authorize_send_credit_trees_orders_by_the_queued_sequence() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			queue_credit_tree(10);
			queue_credit_tree(12);
			// Delivering the tree of sequence 0 leaves sequence 1 at the front of the queue.
			CreditTreeDeliveryQueue::<Test>::mutate(|queued| {
				queued.remove(0);
			});

			assert_eq!(
				NftCredits::authorize_send_credit_trees(TransactionSource::Local, &0),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Stale))
			);
			assert_eq!(
				NftCredits::authorize_send_credit_trees(TransactionSource::Local, &2),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Future))
			);
			assert!(NftCredits::authorize_send_credit_trees(TransactionSource::Local, &1).is_ok());
		});
	}

	#[test]
	fn the_offchain_worker_submits_a_delivery_for_the_queued_trees() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			clear_pool();
			queue_credit_tree(10);

			AllPalletsWithSystem::offchain_worker(System::block_number());

			assert_eq!(
				submitted_calls(),
				vec![RuntimeCall::NftCredits(Call::send_credit_trees {
					first_sequence: 0,
					discriminator: System::block_number() / 8,
				})]
			);
		});
	}

	#[test]
	fn the_offchain_worker_submits_nothing_with_an_empty_queue() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			clear_pool();

			AllPalletsWithSystem::offchain_worker(System::block_number());

			assert!(submitted_calls().is_empty());
		});
	}

	#[test]
	fn replay_credit_trees_resends_the_named_trees_without_a_sequence() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			let first = queue_credit_tree(10);
			let second = queue_credit_tree(12);

			assert_ok!(NftCredits::replay_credit_trees(
				RuntimeOrigin::signed(ALICE),
				replay_blocks(vec![10, 12])
			));

			let batch = last_sent_credit_tree_batch();
			assert_eq!(batch.trees.len(), 2);
			assert_eq!(batch.trees[0].sequence, None);
			assert_eq!(batch.trees[0].tree, first);
			assert_eq!(batch.trees[1].sequence, None);
			assert_eq!(batch.trees[1].tree, second);
			assert!(recorded_events()
				.contains(&RuntimeEvent::NftCredits(Event::CreditTreesReplayed { count: 2 })));
			// A replay is not a delivery: the queue is untouched.
			assert_eq!(CreditTreeDeliveryQueue::<Test>::get().to_vec(), vec![(0, 10), (1, 12)]);
		});
	}

	#[test]
	fn replay_credit_trees_skips_blocks_without_a_tree() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(12);

			assert_ok!(NftCredits::replay_credit_trees(
				RuntimeOrigin::signed(ALICE),
				replay_blocks(vec![10, 12])
			));

			let batch = last_sent_credit_tree_batch();
			assert_eq!(batch.trees.len(), 1);
			assert_eq!(batch.trees[0].block, 12);
			// A replayed block spends no sequence, so its skip leaves no gap to report.
			assert!(!recorded_events().iter().any(|event| matches!(
				event,
				RuntimeEvent::NftCredits(Event::CreditTreeDeliverySkipped { .. })
			)));
		});
	}

	#[test]
	fn replay_credit_trees_rejects_a_list_without_any_tree() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);

			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(ALICE),
					replay_blocks(vec![10])
				),
				Error::<Test>::NoCreditTreeForBlock
			);
		});
	}

	#[test]
	fn replay_credit_trees_rejects_an_empty_or_unsorted_list() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);
			queue_credit_tree(12);

			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(ALICE),
					replay_blocks(vec![])
				),
				Error::<Test>::NoBlocksToReplay
			);
			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(ALICE),
					replay_blocks(vec![12, 10])
				),
				Error::<Test>::UnsortedReplayBlocks
			);
			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(ALICE),
					replay_blocks(vec![10, 10])
				),
				Error::<Test>::UnsortedReplayBlocks
			);
		});
	}

	#[test]
	fn replay_credit_trees_rejects_an_unsigned_origin() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);

			assert_noop!(
				NftCredits::replay_credit_trees(RuntimeOrigin::root(), replay_blocks(vec![10])),
				DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn rejected_replay_starts_no_cooldown() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);

			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(ALICE),
					replay_blocks(vec![])
				),
				Error::<Test>::NoBlocksToReplay
			);
			assert_eq!(LastReplayTime::<Test>::get(), None);
		});
	}

	#[test]
	fn replay_credit_trees_rejects_a_second_replay_in_the_window() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);
			queue_credit_tree(12);

			assert_ok!(NftCredits::replay_credit_trees(
				RuntimeOrigin::signed(BOB),
				replay_blocks(vec![10])
			));

			// Another account, another tree, one second later.
			set_time(1_001);
			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(ALICE),
					replay_blocks(vec![12])
				),
				Error::<Test>::ReplayCooldownActive
			);
			assert_eq!(sent_credit_tree_xcms().len(), 1);
		});
	}

	#[test]
	fn replay_credit_trees_serves_a_repair_once_the_window_has_passed() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);
			let missing = queue_credit_tree(12);

			assert_ok!(NftCredits::replay_credit_trees(
				RuntimeOrigin::signed(BOB),
				replay_blocks(vec![10])
			));

			set_time(1_000 + ReplayCooldownSeconds::get());
			assert_ok!(NftCredits::replay_credit_trees(
				RuntimeOrigin::signed(ALICE),
				replay_blocks(vec![12])
			));
			let batch = last_sent_credit_tree_batch();
			assert_eq!(batch.trees.len(), 1);
			assert_eq!(batch.trees[0].tree, missing);
		});
	}

	#[test]
	fn the_replay_cooldown_does_not_hold_up_the_delivery_stream() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);
			queue_credit_tree(12);

			assert_ok!(NftCredits::replay_credit_trees(
				RuntimeOrigin::signed(BOB),
				replay_blocks(vec![10])
			));

			// Still inside the window.
			assert_ok!(NftCredits::send_credit_trees(authorized_origin(), 0, 0));
			assert!(CreditTreeDeliveryQueue::<Test>::get().is_empty());
			assert_eq!(sent_credit_tree_xcms().len(), 2);
		});
	}

	#[test]
	fn an_invalid_replay_reports_itself_inside_the_window() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);
			queue_credit_tree(12);

			assert_ok!(NftCredits::replay_credit_trees(
				RuntimeOrigin::signed(BOB),
				replay_blocks(vec![10])
			));

			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(BOB),
					replay_blocks(vec![12, 10])
				),
				Error::<Test>::UnsortedReplayBlocks
			);
		});
	}

	#[test]
	fn replay_credit_trees_fails_without_a_channel() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);
			close_claims_channel();

			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(ALICE),
					replay_blocks(vec![10])
				),
				Error::<Test>::ExceedsClaimsChannelCapacity
			);
		});
	}

	#[test]
	fn replay_credit_trees_fails_when_the_message_would_not_fit() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			set_time(1_000);
			queue_credit_tree(10);
			queue_credit_tree(12);
			// Room for exactly one tree.
			set_claims_max_message_size(NftCredits::credit_tree_channel_size(1));

			assert_noop!(
				NftCredits::replay_credit_trees(
					RuntimeOrigin::signed(ALICE),
					replay_blocks(vec![10, 12])
				),
				Error::<Test>::ExceedsClaimsChannelCapacity
			);
			assert_ok!(NftCredits::replay_credit_trees(
				RuntimeOrigin::signed(ALICE),
				replay_blocks(vec![10])
			));
		});
	}

	#[test]
	fn replay_credit_trees_charges_the_remote_execution_weight_per_tree() {
		new_test_ext().execute_with(|| {
			// `frame_system` drops events deposited at block zero.
			System::set_block_number(1);
			let one = Call::<Test>::replay_credit_trees { blocks: replay_blocks(vec![10]) }
				.get_dispatch_info()
				.call_weight;
			let two = Call::<Test>::replay_credit_trees { blocks: replay_blocks(vec![10, 12]) }
				.get_dispatch_info()
				.call_weight;

			assert_eq!(
				one,
				<MockWeightInfo as WeightInfo>::replay_credit_trees(1) +
					NftClaimsRemoteWeight::get()
			);
			assert_eq!(
				two,
				<MockWeightInfo as WeightInfo>::replay_credit_trees(2) +
					NftClaimsRemoteWeight::get() * 2
			);
		});
	}
}

#[cfg(feature = "testnet")]
mod testnet_granted_credits {
	use super::*;
	use frame_support::traits::Get;
	use indiv_pallet_game::Config as GameConfig;
	use sp_runtime::DispatchError;

	const GAME: GameIdx = 7;

	fn grant(
		claimant: &AccountOrPerson<AccountId32>,
		attester: &AccountOrPerson<AccountId32>,
		round: RoundIndex,
		attester_position: AttesterPosition,
	) -> frame_support::pallet_prelude::DispatchResult {
		NftCredits::testnet_grant_nft_claim_credit(
			RuntimeOrigin::root(),
			claimant.clone(),
			attester.clone(),
			GAME,
			round,
			attester_position,
		)
	}

	#[test]
	fn a_granted_credit_is_committed_to_the_blocks_tree() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			MOCK_UNIX_TIME.with(|t| *t.borrow_mut() = Duration::from_secs(5_000));

			let alice = AccountOrPerson::Account(ALICE);
			let bob = AccountOrPerson::Account(BOB);
			let tree_block = System::block_number();

			// No game is ongoing, and neither identity has ever signed up for one.
			assert!(indiv_pallet_game::Game::<Test>::get().is_none());
			assert_ok!(grant(&alice, &bob, 0, 0));

			let credit = NftCredits::compute_nft_claim_credit(GAME, 0, &bob, &alice);
			let leaf = NftCredits::compute_nft_claim_credit_leaf(&alice, &credit);
			assert_eq!(
				awards_of(tree_block),
				vec![NftClaimCreditAward { claimant: alice.clone(), credit }]
			);
			assert_eq!(NftClaimCreditBlocks::<Test>::get(&alice).to_vec(), vec![tree_block]);
			assert!(System::events().iter().any(|record| record.event ==
				RuntimeEvent::NftCredits(Event::<Test>::NftClaimCreditAwarded {
					claimant: alice.clone(),
					credit,
					block: tree_block,
					leaf_index: 0,
				})));

			advance_process();

			// The tree the claim chain verifies a proof against is built over the grant like
			// over any other award.
			assert_eq!(
				NftClaimCreditRoots::<Test>::get(tree_block),
				Some(NftClaimCreditTree {
					game_index: GAME,
					root: binary_merkle_tree::merkle_root::<BlakeTwo256, _>(vec![leaf]).into(),
					leaf_count: 1,
					timestamp: 5_000,
				})
			);
		});
	}

	#[test]
	fn varying_the_attester_position_grants_a_second_credit() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);

			let alice = AccountOrPerson::Account(ALICE);
			let bob = AccountOrPerson::Account(BOB);

			assert_ok!(grant(&alice, &bob, 0, 0));
			assert_ok!(grant(&alice, &bob, 0, 1));

			assert_eq!(awards_of(System::block_number()).len(), 2);
		});
	}

	#[test]
	fn a_repeated_credit_slot_grants_nothing() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);

			let alice = AccountOrPerson::Account(ALICE);
			let bob = AccountOrPerson::Account(BOB);
			let charlie = AccountOrPerson::Account(CHARLIE);

			assert_ok!(grant(&alice, &bob, 0, 0));
			// The slot is what a game spends, so a different attester on the same slot is the
			// same credit as far as the mask is concerned and mints nothing further.
			assert_noop!(grant(&alice, &charlie, 0, 0), Error::<Test>::CreditNotAwarded);
			assert_eq!(awards_of(System::block_number()).len(), 1);
		});
	}

	#[test]
	fn a_round_or_slot_beyond_a_games_bounds_is_rejected() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);

			let alice = AccountOrPerson::Account(ALICE);
			let bob = AccountOrPerson::Account(BOB);
			let rounds = <<Test as GameConfig>::MaxRounds as Get<u32>>::get() as RoundIndex;
			let group = <<Test as GameConfig>::MaxGroupSize as Get<u32>>::get();

			assert_noop!(grant(&alice, &bob, rounds, 0), Error::<Test>::CreditSlotOutOfBounds);
			assert_noop!(grant(&alice, &bob, 0, group), Error::<Test>::CreditSlotOutOfBounds);
			assert_ok!(grant(&alice, &bob, rounds - 1, group - 1));
		});
	}

	#[test]
	fn only_root_can_grant_a_credit() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);

			let alice = AccountOrPerson::Account(ALICE);
			assert_noop!(
				NftCredits::testnet_grant_nft_claim_credit(
					RuntimeOrigin::signed(ALICE),
					alice.clone(),
					AccountOrPerson::Account(BOB),
					GAME,
					0,
					0
				),
				DispatchError::BadOrigin
			);
			assert!(awards_of(System::block_number()).is_empty());
		});
	}
}

#[test]
fn attended_player_gets_credits_from_non_reporting_co_members() {
	// Regression test for the "award all unawarded NFT claim credits on attendance" feature.
	//
	// Setup: a single 3-player group, single round. Alice is the only one who
	// reports (she calls everyone a `Person`). Bob and Charlie never report.
	//
	// Under the old contract, Alice — despite being attended — would receive no
	// credits at all because nobody reported `Person` on her. Under the new contract,
	// the moment Alice's attendance is enacted, the pallet must backfill a credit for
	// every group co-member (Bob and Charlie) ⇒ exactly 2 credits for Alice.
	new_test_ext().execute_with(|| {
		let alice = AccountOrPerson::Account(ALICE);
		let bob = AccountOrPerson::Account(BOB);
		let charlie = AccountOrPerson::Account(CHARLIE);
		let players = [alice.clone(), bob.clone(), charlie.clone()];

		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 10,
			rounds: 1,
			max_group_size: 3,
			..Default::default()
		};

		run_game_scenario(schedule, &players, |player| {
			// Only Alice reports; Bob and Charlie are silent (mimicking
			// early-enacted losers that skip the reporting call).
			if player.account() != Some(&ALICE) {
				return None;
			}

			// Alice's group in round 0 is the entire player set; she reports
			// every co-member as `Person`.
			let alice_index = PlayerToIndex::<Test>::get(&alice).unwrap()[0];
			let group_size: u32 = 3;
			let number_of_group: u32 = 1;
			let partial_report = (0..group_size)
				.map(|x| (alice_index % number_of_group) + x * number_of_group)
				.filter(|&x| x < players.len() as u32)
				.filter(|&x| x != alice_index)
				.map(|_| Report::Person)
				.collect::<Vec<_>>();
			Some(vec![partial_report.try_into().unwrap()].try_into().unwrap())
		});

		// Alice attended (she sent her report and her tally is 0 yes / 0 no, which
		// passes the `yes.saturating_sub(1) >= no` rule).
		let alice_score = indiv_pallet_score::Participants::<Test>::get(&alice).unwrap();
		assert!(alice_score.streak.absence() == 0, "alice should have attended");

		// Bob and Charlie did not attend (no report sent).
		let bob_score = indiv_pallet_score::Participants::<Test>::get(&bob).unwrap();
		let charlie_score = indiv_pallet_score::Participants::<Test>::get(&charlie).unwrap();
		assert_eq!(bob_score.streak.absence(), 1);
		assert_eq!(charlie_score.streak.absence(), 1);

		// The new contract: Alice has 2 credits — one keyed by (game, round, Bob,
		// Alice), one by (game, round, Charlie, Alice) — even though neither Bob
		// nor Charlie ever submitted a report.
		let alice_credits = awarded_credits(&alice);
		assert_eq!(alice_credits.len(), 2);
		assert!(alice_credits.contains(&NftCredits::compute_nft_claim_credit(1, 0, &bob, &alice)));
		assert!(
			alice_credits.contains(&NftCredits::compute_nft_claim_credit(1, 0, &charlie, &alice))
		);
	});
}

#[test]
fn player_process_step1_defers_players_that_do_not_fit_the_block_awards() {
	// ALICE, BOB and CHARLIE report all-`Person`; DAVE never reports. The three reporters
	// attend, and each is backfilled the one credit DAVE never awarded them. With room for a
	// single player's worst case per block, step1 processes one player per block and carries
	// the rest over, instead of dropping their credits.
	new_test_ext().execute_with(|| {
		let schedule = GameSchedule::<u32, u128> {
			game_play_time: 100,
			rounds: 1,
			max_group_size: 4,
			..Default::default()
		};
		start_game_in_reporting_phase(&schedule, &[ALICE, BOB, CHARLIE, DAVE]);

		for acc in [ALICE, BOB, CHARLIE] {
			let who = AccountOrPerson::Account(acc.clone());
			assert_ok!(Game::report(
				RuntimeOrigin::signed(acc),
				build_report_with_opinion(&who, |_| Report::Person),
			));
		}
		// 3 reporters × 3 co-players, all awarded during reporting.
		assert_eq!(awarded_credit_count(), 9);
		advance_process(); // commit the reporting block's leaves

		MOCK_UNIX_TIME.with(|t| {
			*t.borrow_mut() =
				Duration::from_secs(GameTimes::<Test>::reporting_end(&schedule) as u64 + 1)
		});

		// One attendee's worst case is `rounds * (max_group_size - 1)` report credits plus
		// `MaxTenureThresholds` tenure credits, so a buffer with room for exactly that fits one
		// player and defers the rest. The buffer window slides with the block number, so the
		// filler is topped up per block until step1 runs against it.
		let game = GameStore::<Test>::get().expect("the game is reporting").index;
		let mut filler = 0;
		let deferred = |state| {
			matches!(
				state,
				GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers { last_iteration: Some(_), .. },
				}
			)
		};
		for _ in 0..4 {
			filler += fill_credit_buffer(
				game,
				System::block_number() + 1,
				3 + MaxTenureThresholds::get(),
			);
			advance_process();
			if GameStore::<Test>::get().is_some_and(|game| deferred(game.state)) {
				break;
			}
		}
		assert!(
			GameStore::<Test>::get().is_some_and(|game| deferred(game.state)),
			"step1 must stop at the awards bound and resume in a later block",
		);
		// One player was processed against the tight buffer, the rest carried over. No credit was
		// dropped for want of room.
		assert_eq!(awarded_credit_count(), 10);
		assert!(!System::events().iter().any(|record| matches!(
			record.event,
			RuntimeEvent::NftCredits(Event::<Test>::NftClaimCreditDropped { .. })
		)));

		while GameStore::<Test>::get().is_some() {
			advance_process();
		}
		commit_every_pending_tree();

		// Each of the three attendees earned DAVE's credit on top of the nine awarded while
		// reporting, and every credit was committed to exactly one tree.
		assert_eq!(awarded_credit_count(), 12);
		assert_eq!(committed_leaf_count(), 12 + filler);
	});
}

mod root_removal {
	use super::*;
	use frame_support::pallet_prelude::{
		InvalidTransaction, TransactionSource, TransactionValidityError,
	};
	use indiv_support::credit_trees::{expiry_deadline, oldest_expiry, ExpiryTimestamp};

	/// The wall-clock time the first recorded root commits to. It is well above zero, so a test
	/// can name a timestamp before it.
	const TIMESTAMP: u32 = 1_000_000;

	/// The wall-clock time the root of `block` commits to. One timestamp per root, so a sweep
	/// takes the roots in block order.
	fn timestamp_of(block: u64) -> u32 {
		TIMESTAMP.saturating_add(block as u32)
	}

	/// The first second at which the root of `block` is past its TTL.
	fn due_at(block: u64) -> u64 {
		expiry_deadline(timestamp_of(block), NftCredits::root_ttl())
	}

	fn set_now(secs: u64) {
		MOCK_UNIX_TIME.with(|now| *now.borrow_mut() = Duration::from_secs(secs));
	}

	/// The timestamp the next sweep starts at.
	fn oldest_filed() -> Option<u32> {
		oldest_expiry::<RootExpiries<Test>, u64>()
	}

	fn credit_events() -> Vec<Event<Test>> {
		recorded_events()
			.into_iter()
			.filter_map(|event| match event {
				RuntimeEvent::NftCredits(event) => Some(event),
				_ => None,
			})
			.collect()
	}

	/// Records a root under each of `blocks`, as `build_credit_tree` does once a block has awarded.
	/// Each root commits to a timestamp of its own, as the roots of two blocks do.
	///
	/// This also moves the block number off zero. `frame_system` drops the events of block zero,
	/// and every removal path here reports an event.
	fn record_roots(blocks: &[u64]) {
		System::set_block_number(1);
		for block in blocks {
			record_root_at(*block, timestamp_of(*block));
		}
	}

	/// Records the root of `block` under `timestamp`, which several roots can share.
	fn record_root_at(block: u64, timestamp: u32) {
		NftClaimCreditRoots::<Test>::insert(
			block,
			NftClaimCreditTree {
				game_index: 7,
				root: CreditProofNode([block as u8; 32]),
				leaf_count: 1,
				timestamp,
			},
		);
		crate::Pallet::<Test>::note_root_expiry(block, timestamp);
	}

	fn sweep(oldest: u32) -> frame_support::dispatch::DispatchResultWithPostInfo {
		NftCredits::sweep_expired_roots(
			RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
			oldest,
			1,
		)
	}

	#[test]
	fn a_recorded_root_is_filed_under_its_timestamp() {
		new_test_ext().execute_with(|| {
			record_roots(&[10]);

			assert!(RootExpiries::<Test>::contains_key(
				ExpiryTimestamp::from(timestamp_of(10)),
				10
			));
			assert_eq!(oldest_filed(), Some(timestamp_of(10)));
		});
	}

	#[test]
	fn the_claims_chain_deletes_the_roots_it_is_finished_with() {
		new_test_ext().execute_with(|| {
			record_roots(&[10, 11]);

			assert_ok!(NftCredits::receive_tree_deletions(
				claims_chain_origin(),
				bounded_vec![10, 11]
			));

			assert!(!NftClaimCreditRoots::<Test>::contains_key(10));
			assert!(!NftClaimCreditRoots::<Test>::contains_key(11));
			assert_eq!(RootExpiries::<Test>::iter().count(), 0);
			assert!(credit_events().contains(&Event::CreditRootsDeleted { named: 2, count: 2 }));
		});
	}

	#[test]
	fn deleting_a_root_that_is_already_gone_is_a_no_op() {
		new_test_ext().execute_with(|| {
			record_roots(&[10]);

			// Two deletions of one block, as a resend or a race with the local TTL produces.
			assert_ok!(NftCredits::receive_tree_deletions(claims_chain_origin(), bounded_vec![10]));
			System::reset_events();
			assert_ok!(NftCredits::receive_tree_deletions(
				claims_chain_origin(),
				bounded_vec![10, 99]
			));

			assert!(credit_events().contains(&Event::CreditRootsDeleted { named: 2, count: 0 }));
		});
	}

	#[test]
	fn only_the_claims_chain_can_delete_a_root() {
		new_test_ext().execute_with(|| {
			record_roots(&[10]);

			assert_noop!(
				NftCredits::receive_tree_deletions(RuntimeOrigin::signed(ALICE), bounded_vec![10]),
				sp_runtime::DispatchError::BadOrigin
			);
			assert_noop!(
				NftCredits::receive_tree_deletions(RuntimeOrigin::root(), bounded_vec![10]),
				sp_runtime::DispatchError::BadOrigin
			);

			assert!(NftClaimCreditRoots::<Test>::contains_key(10));
		});
	}

	#[test]
	fn a_sweep_removes_the_due_roots() {
		new_test_ext().execute_with(|| {
			record_roots(&[10]);
			set_now(due_at(10));

			assert_ok!(sweep(timestamp_of(10)));

			assert_eq!(NftClaimCreditRoots::<Test>::iter().count(), 0);
			assert_eq!(oldest_filed(), None);
			assert!(credit_events().contains(&Event::CreditRootsExpired { count: 1 }));
		});
	}

	#[test]
	fn a_sweep_stops_at_the_first_root_that_is_not_due() {
		new_test_ext().execute_with(|| {
			// Block 11's root is timestamped one second after block 10's, so its TTL runs out one
			// second later as well.
			record_roots(&[10, 11]);
			set_now(due_at(10));

			let post = sweep(timestamp_of(10)).expect("the sweep goes through");

			assert_eq!(post.actual_weight, Some(MockWeightInfo::sweep_expired_roots(1)));
			assert!(!NftClaimCreditRoots::<Test>::contains_key(10));
			assert!(
				NftClaimCreditRoots::<Test>::contains_key(11),
				"the root that is not due stays"
			);
			assert_eq!(oldest_filed(), Some(timestamp_of(11)));
			assert!(credit_events().contains(&Event::CreditRootsExpired { count: 1 }));
		});
	}

	#[test]
	fn more_due_roots_than_one_sweep_removes_take_several() {
		new_test_ext().execute_with(|| {
			// Three roots against a `MaxRootsPerSweep` of two.
			record_roots(&[10, 11, 12]);
			set_now(due_at(12));

			let post = sweep(timestamp_of(10)).expect("the first sweep goes through");
			assert_eq!(post.actual_weight, Some(MockWeightInfo::sweep_expired_roots(2)));
			assert_eq!(NftClaimCreditRoots::<Test>::iter().count(), 1);
			assert_eq!(oldest_filed(), Some(timestamp_of(12)), "the sweep is up to the third root");

			let post = sweep(timestamp_of(12)).expect("the second sweep goes through");
			assert_eq!(post.actual_weight, Some(MockWeightInfo::sweep_expired_roots(1)));
			assert_eq!(NftClaimCreditRoots::<Test>::iter().count(), 0);
			assert_eq!(oldest_filed(), None);
		});
	}

	#[test]
	fn roots_sharing_a_timestamp_are_swept_under_it_until_it_is_empty() {
		new_test_ext().execute_with(|| {
			// Three roots of one timestamp against a `MaxRootsPerSweep` of two, as two blocks of
			// one second give.
			System::set_block_number(1);
			for block in [10, 11, 12] {
				record_root_at(block, TIMESTAMP);
			}
			set_now(expiry_deadline(TIMESTAMP, NftCredits::root_ttl()));

			assert_ok!(sweep(TIMESTAMP));
			assert_eq!(
				oldest_filed(),
				Some(TIMESTAMP),
				"the timestamp the sweep is on still holds a root",
			);

			assert_ok!(sweep(TIMESTAMP));
			assert_eq!(NftClaimCreditRoots::<Test>::iter().count(), 0);
			assert_eq!(oldest_filed(), None);
		});
	}

	#[test]
	fn the_offchain_worker_submits_one_sweep_per_block() {
		new_test_ext().execute_with(|| {
			record_roots(&[10, 11, 12]);
			set_now(due_at(10));
			clear_pool();

			crate::Pallet::<Test>::submit_root_expiry_sweep(5);
			crate::Pallet::<Test>::submit_root_expiry_sweep(6);

			// The discriminator is the submitting block, so the sweeps of two blocks differ while
			// no sweep has been included. `oldest` alone cannot tell them apart, and a repeated
			// encoding gives a hash the pool has banned.
			assert_eq!(
				submitted_calls(),
				vec![
					RuntimeCall::NftCredits(Call::sweep_expired_roots {
						oldest: timestamp_of(10),
						discriminator: 5
					}),
					RuntimeCall::NftCredits(Call::sweep_expired_roots {
						oldest: timestamp_of(10),
						discriminator: 6
					}),
				]
			);
		});
	}

	#[test]
	fn a_sweep_is_authorized_only_for_the_oldest_filed_timestamp() {
		new_test_ext().execute_with(|| {
			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_roots(
					TransactionSource::Local,
					&timestamp_of(10)
				),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
					AuthorizeInvalidity::NothingToSweep as u8
				))),
				"nothing is filed",
			);

			record_roots(&[10, 11]);
			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_roots(
					TransactionSource::Local,
					&timestamp_of(10)
				),
				Err(InvalidTransaction::Future.into()),
				"the oldest root's TTL has not run out",
			);

			set_now(due_at(10));
			assert!(crate::Pallet::<Test>::authorize_sweep_expired_roots(
				TransactionSource::Local,
				&timestamp_of(10)
			)
			.is_ok());

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_roots(
					TransactionSource::External,
					&timestamp_of(10)
				),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
					AuthorizeInvalidity::TransactionNotLocal as u8
				))),
			);

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_roots(
					TransactionSource::Local,
					&timestamp_of(11)
				),
				Err(InvalidTransaction::Future.into()),
				"a timestamp the sweep has not reached",
			);

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_roots(
					TransactionSource::Local,
					&(timestamp_of(10) - 1)
				),
				Err(InvalidTransaction::Stale.into()),
				"a timestamp the sweep is past",
			);
		});
	}

	#[test]
	fn the_local_ttl_outlives_the_claims_chains_deadline() {
		new_test_ext().execute_with(|| {
			// The ordering `root_ttl` gives, stated as the property it holds: a root is still here
			// at the moment the claims chain gives up on the tree built from it.
			let claims_deadline = expiry_deadline(TIMESTAMP, ClaimsChainTreeTtl::get());
			let local_deadline = expiry_deadline(TIMESTAMP, NftCredits::root_ttl());

			assert!(claims_deadline < local_deadline);
		});
	}
}

/// Removal of a block's awards once their own TTL has run out, the root outliving them.
mod award_removal {
	use super::*;
	use frame_support::pallet_prelude::{
		InvalidTransaction, TransactionSource, TransactionValidityError,
	};
	use indiv_support::credit_trees::{expiry_deadline, oldest_expiry, ExpiryTimestamp};

	/// The wall-clock time the first tree block commits to. It is well above zero, so a test can
	/// name a timestamp before it.
	const TIMESTAMP: u32 = 1_000_000;

	/// The wall-clock time the root of `block` commits to. One timestamp per block, so a sweep
	/// takes the blocks in block order.
	fn timestamp_of(block: u64) -> u32 {
		TIMESTAMP.saturating_add(block as u32)
	}

	/// The first second at which `block`'s awards are past their TTL.
	fn due_at(block: u64) -> u64 {
		expiry_deadline(timestamp_of(block), AwardRetentionTtl::get())
	}

	fn set_now(secs: u64) {
		MOCK_UNIX_TIME.with(|now| *now.borrow_mut() = Duration::from_secs(secs));
	}

	/// The timestamp the next award sweep starts at.
	fn oldest_filed() -> Option<u32> {
		oldest_expiry::<NftClaimCreditAwardExpiries<Test>, u64>()
	}

	fn credit_events() -> Vec<Event<Test>> {
		recorded_events()
			.into_iter()
			.filter_map(|event| match event {
				RuntimeEvent::NftCredits(event) => Some(event),
				_ => None,
			})
			.collect()
	}

	/// Records a root and a block's worth of awards under each of `blocks`, as
	/// `build_credit_tree` does once a block has awarded.
	///
	/// This also moves the block number off zero. `frame_system` drops the events of block zero,
	/// and the sweep reports one.
	fn record_tree_blocks(blocks: &[u64]) {
		System::set_block_number(1);
		for block in blocks {
			let timestamp = timestamp_of(*block);
			NftClaimCreditAwards::<Test>::insert(
				block,
				0,
				BoundedVec::truncate_from(vec![NftClaimCreditAward {
					claimant: AccountOrPerson::Account(ALICE),
					credit: [*block as u8; 32],
				}]),
			);
			NftClaimCreditRoots::<Test>::insert(
				block,
				NftClaimCreditTree {
					game_index: 7,
					root: CreditProofNode([*block as u8; 32]),
					leaf_count: 1,
					timestamp,
				},
			);
			crate::Pallet::<Test>::note_root_expiry(*block, timestamp);
			crate::Pallet::<Test>::note_award_expiry(*block, timestamp);
		}
	}

	fn sweep(oldest: u32) -> frame_support::dispatch::DispatchResultWithPostInfo {
		NftCredits::sweep_expired_awards(
			RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
			oldest,
			1,
		)
	}

	#[test]
	fn a_tree_block_is_filed_under_the_timestamp_of_its_root() {
		new_test_ext().execute_with(|| {
			let (block, _) = award_credits_in_one_block();
			let root = NftClaimCreditRoots::<Test>::get(block).expect("the block awarded credits");

			assert!(NftClaimCreditAwardExpiries::<Test>::contains_key(
				ExpiryTimestamp::from(root.timestamp),
				block
			));
			assert_eq!(oldest_filed(), Some(root.timestamp));
		});
	}

	#[test]
	fn a_sweep_removes_the_due_awards_and_leaves_the_roots() {
		new_test_ext().execute_with(|| {
			record_tree_blocks(&[10]);
			set_now(due_at(10));

			assert_ok!(sweep(timestamp_of(10)));

			assert_eq!(NftClaimCreditAwards::<Test>::iter().count(), 0);
			assert_eq!(oldest_filed(), None);
			// The roots run on the longer TTL, so a claimant holding their own proof still mints.
			assert_eq!(NftClaimCreditRoots::<Test>::iter().count(), 1);
			assert!(credit_events().contains(&Event::CreditAwardsExpired { count: 1 }));
		});
	}

	#[test]
	fn a_sweep_stops_at_the_first_tree_block_that_is_not_due() {
		new_test_ext().execute_with(|| {
			// Block 11's root is timestamped one second after block 10's, so its awards fall due
			// one second later as well.
			record_tree_blocks(&[10, 11]);
			set_now(due_at(10));

			let post = sweep(timestamp_of(10)).expect("the sweep goes through");

			assert_eq!(post.actual_weight, Some(MockWeightInfo::sweep_expired_awards(1)));
			assert!(awards_of(10).is_empty());
			assert!(!awards_of(11).is_empty(), "the tree block that is not due stays");
			assert_eq!(oldest_filed(), Some(timestamp_of(11)));
		});
	}

	#[test]
	fn more_due_tree_blocks_than_one_sweep_removes_take_several() {
		new_test_ext().execute_with(|| {
			// Three tree blocks against a `MaxAwardBlocksPerSweep` of two.
			record_tree_blocks(&[10, 11, 12]);
			set_now(due_at(12));

			let post = sweep(timestamp_of(10)).expect("the first sweep goes through");
			assert_eq!(post.actual_weight, Some(MockWeightInfo::sweep_expired_awards(2)));
			assert_eq!(NftClaimCreditAwards::<Test>::iter().count(), 1);
			assert_eq!(
				oldest_filed(),
				Some(timestamp_of(12)),
				"the sweep is up to the third tree block",
			);

			assert_ok!(sweep(timestamp_of(12)));
			assert_eq!(NftClaimCreditAwards::<Test>::iter().count(), 0);
			assert_eq!(oldest_filed(), None);
		});
	}

	#[test]
	fn a_sweep_is_authorized_only_for_the_oldest_filed_timestamp() {
		new_test_ext().execute_with(|| {
			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_awards(
					TransactionSource::Local,
					&timestamp_of(10)
				),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
					AuthorizeInvalidity::NothingToSweepAwards as u8
				))),
				"nothing is filed",
			);

			record_tree_blocks(&[10, 11]);
			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_awards(
					TransactionSource::Local,
					&timestamp_of(10)
				),
				Err(InvalidTransaction::Future.into()),
				"the oldest tree block's TTL has not run out",
			);

			set_now(due_at(10));
			assert!(crate::Pallet::<Test>::authorize_sweep_expired_awards(
				TransactionSource::Local,
				&timestamp_of(10)
			)
			.is_ok());

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_awards(
					TransactionSource::External,
					&timestamp_of(10)
				),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
					AuthorizeInvalidity::TransactionNotLocal as u8
				))),
			);

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_awards(
					TransactionSource::Local,
					&timestamp_of(11)
				),
				Err(InvalidTransaction::Future.into()),
				"a timestamp the sweep has not reached",
			);

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_awards(
					TransactionSource::Local,
					&(timestamp_of(10) - 1)
				),
				Err(InvalidTransaction::Stale.into()),
				"a timestamp the sweep is past",
			);
		});
	}

	#[test]
	fn the_offchain_worker_submits_one_sweep_per_block() {
		new_test_ext().execute_with(|| {
			record_tree_blocks(&[10, 11, 12]);
			set_now(due_at(10));
			clear_pool();

			crate::Pallet::<Test>::submit_award_expiry_sweep(5);
			crate::Pallet::<Test>::submit_award_expiry_sweep(6);

			// The discriminator is the submitting block, as it is for the root sweep: `oldest`
			// alone cannot tell two blocks' sweeps apart while none has been included.
			assert_eq!(
				submitted_calls(),
				vec![
					RuntimeCall::NftCredits(Call::sweep_expired_awards {
						oldest: timestamp_of(10),
						discriminator: 5
					}),
					RuntimeCall::NftCredits(Call::sweep_expired_awards {
						oldest: timestamp_of(10),
						discriminator: 6
					}),
				]
			);
		});
	}

	#[test]
	fn awards_fall_due_before_the_root_they_prove_against() {
		new_test_ext().execute_with(|| {
			// The ordering the two TTLs give, stated as the property it holds: a credit inside its
			// claim deadline always has a root, whether or not its awards are still in state.
			assert!(due_at(10) < expiry_deadline(timestamp_of(10), NftCredits::root_ttl()));
		});
	}
}

mod migration {
	use super::*;
	use crate::migration::MigrateV0ToV1;
	use frame_support::traits::{GetStorageVersion, OnRuntimeUpgrade, StorageVersion};
	use indiv_support::credit_trees::{expiry_deadline, oldest_expiry, ExpiryTimestamp};

	/// The wall-clock time the first migrated root commits to.
	const TIMESTAMP: u32 = 1_000_000;

	/// Records the root of `block` the way a chain running the old code left it: the root alone,
	/// with no expiry entry.
	fn record_root_without_an_expiry(block: u64, timestamp: u32) {
		NftClaimCreditRoots::<Test>::insert(
			block,
			NftClaimCreditTree {
				game_index: 7,
				root: CreditProofNode([block as u8; 32]),
				leaf_count: 1,
				timestamp,
			},
		);
	}

	/// The awards map as the old code declared it: one entry a block, holding every award of that
	/// block. The key is the one the chunked map now shares between a block's chunks.
	mod v0 {
		use super::*;
		use frame_support::{storage_alias, Twox64Concat};

		#[storage_alias]
		pub type NftClaimCreditAwards<T: Config> = StorageMap<
			Pallet<T>,
			Twox64Concat,
			BlockNumberFor<T>,
			BoundedVec<
				NftClaimCreditAward<<T as frame_system::Config>::AccountId>,
				frame_support::traits::ConstU32<1200>,
			>,
			ValueQuery,
		>;
	}

	/// Records `block`'s awards the way a chain running the old code left them: one entry under the
	/// old layout, with no expiry entry, and the block named by the ring that bounded them.
	fn record_awards_without_an_expiry(block: u64) {
		v0::NftClaimCreditAwards::<Test>::insert(
			block,
			BoundedVec::truncate_from(vec![NftClaimCreditAward {
				claimant: AccountOrPerson::Account(ALICE),
				credit: [block as u8; 32],
			}]),
		);
		crate::migration::v1::NftClaimCreditAwardBlocks::<Test>::put(vec![block]);
	}

	#[test]
	fn the_migration_files_every_root_under_its_timestamp() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(0).put::<NftCredits>();
			let late = 3 * TIMESTAMP;
			let early = TIMESTAMP;
			record_root_without_an_expiry(10, late);
			record_root_without_an_expiry(11, early);

			<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();

			assert!(RootExpiries::<Test>::contains_key(ExpiryTimestamp::from(late), 10));
			assert!(RootExpiries::<Test>::contains_key(ExpiryTimestamp::from(early), 11));
			// The sweep starts at the oldest root, whichever was filed last.
			assert_eq!(oldest_expiry::<RootExpiries<Test>, u64>(), Some(early));
			assert_eq!(NftCredits::on_chain_storage_version(), 1);
		});
	}

	#[test]
	fn the_migration_files_the_awards_of_a_root_and_drops_the_ring() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(0).put::<NftCredits>();
			record_root_without_an_expiry(10, TIMESTAMP);
			record_awards_without_an_expiry(10);
			// A block the ring had already dropped: its root is filed, its awards are not there
			// to file.
			record_root_without_an_expiry(11, TIMESTAMP);

			<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();

			let timestamp = ExpiryTimestamp::from(TIMESTAMP);
			assert!(NftClaimCreditAwardExpiries::<Test>::contains_key(timestamp, 10));
			assert!(
				!NftClaimCreditAwardExpiries::<Test>::contains_key(timestamp, 11),
				"a block whose awards are gone is filed for its root alone",
			);
			assert!(
				!crate::migration::v1::NftClaimCreditAwardBlocks::<Test>::exists(),
				"the ring the awards used to be bounded by is dropped",
			);
		});
	}

	#[test]
	fn the_migration_files_retained_awards_whose_root_is_gone_under_its_own_time() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(0).put::<NftCredits>();
			// A deletion message removed this block's root, so nothing on chain dates its awards.
			record_awards_without_an_expiry(10);
			let upgrade_time = 5 * TIMESTAMP;
			MOCK_UNIX_TIME.with(|now| *now.borrow_mut() = Duration::from_secs(upgrade_time as u64));

			<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();

			assert!(
				NftClaimCreditAwardExpiries::<Test>::contains_key(
					ExpiryTimestamp::from(upgrade_time),
					10
				),
				"a retained block with no root is filed, so a sweep still reaches its awards",
			);
		});
	}

	#[test]
	fn migrated_awards_are_swept_like_recorded_ones() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			StorageVersion::new(0).put::<NftCredits>();
			record_root_without_an_expiry(10, TIMESTAMP);
			record_awards_without_an_expiry(10);
			<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();
			assert!(
				v0::NftClaimCreditAwards::<Test>::contains_key(10),
				"the migration leaves the awards where the old layout put them",
			);

			MOCK_UNIX_TIME.with(|now| {
				*now.borrow_mut() =
					Duration::from_secs(expiry_deadline(TIMESTAMP, AwardRetentionTtl::get()))
			});
			assert_ok!(NftCredits::sweep_expired_awards(
				RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
				TIMESTAMP,
				1
			));

			assert!(
				!v0::NftClaimCreditAwards::<Test>::contains_key(10),
				"the old layout wrote the key a block's chunks are cleared by, so the sweep \
			removes it",
			);
			assert_eq!(NftClaimCreditAwardExpiries::<Test>::iter().count(), 0);
			assert!(
				NftClaimCreditRoots::<Test>::contains_key(10),
				"the root outlives the awards it was built from",
			);
		});
	}

	#[test]
	fn a_migrated_root_is_swept_like_a_recorded_one() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			StorageVersion::new(0).put::<NftCredits>();
			record_root_without_an_expiry(10, TIMESTAMP);
			<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();

			MOCK_UNIX_TIME.with(|now| {
				*now.borrow_mut() =
					Duration::from_secs(expiry_deadline(TIMESTAMP, NftCredits::root_ttl()))
			});
			assert_ok!(NftCredits::sweep_expired_roots(
				RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
				TIMESTAMP,
				1
			));

			assert_eq!(NftClaimCreditRoots::<Test>::get(10), None);
			assert_eq!(RootExpiries::<Test>::iter().count(), 0);
		});
	}

	#[test]
	fn the_version_gate_keeps_the_migration_from_running_twice() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(0).put::<NftCredits>();
			record_root_without_an_expiry(10, TIMESTAMP);
			<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();

			// A root of the shape the migration files, recorded after it ran. Only a second run
			// files this one, and the version gate is what stops that.
			let later = TIMESTAMP + 1;
			record_root_without_an_expiry(11, later);
			<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();

			assert!(
				!RootExpiries::<Test>::contains_key(ExpiryTimestamp::from(later), 11),
				"the version gate must keep the migration from running twice"
			);
		});
	}
}

mod claim_tenure_credits {
	use super::*;
	use frame_support::{assert_err_ignore_postinfo, dispatch::GetDispatchInfo};
	// The tenure claim is the game's, so its calls, storage, errors, events and weights shadow this
	// pallet's of the same name.
	use indiv_pallet_game::{
		Call, CancellingStep, Error, Event, GamesAttended, PlayerRegistration, TenureClaims,
		TenureThresholds, WeightInfo,
	};
	use indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER;
	use indiv_pallet_score::{Participants, Recognition};
	use indiv_support::traits::{
		AddOnlyPeopleTrait, AppendOnlyMembers, PersonalId, RingExponent, RingMode,
	};
	use sp_runtime::DispatchError;

	/// The game's play time. The tenure claim window opens `WINDOW` seconds before it.
	const PLAY: u32 = 1_000;
	const WINDOW: u32 = 900;
	const OPENS: u64 = (PLAY - WINDOW) as u64;

	fn set_time(secs: u64) {
		MOCK_UNIX_TIME.with(|time| *time.borrow_mut() = Duration::from_secs(secs));
	}

	fn schedule() -> GameSchedule<u32, u128> {
		GameSchedule {
			game_play_time: PLAY,
			rounds: 1,
			max_group_size: 4,
			tenure_claim_window: WINDOW,
			..Default::default()
		}
	}

	fn set_thresholds(thresholds: Vec<GamesAttended>) {
		assert_ok!(Game::set_tenure_thresholds(
			RuntimeOrigin::root(),
			BoundedVec::truncate_from(thresholds)
		));
	}

	fn sign_up(who: &AccountId32) {
		assert_ok!(sign_up_account(who.clone()));
	}

	/// Signs `who` up for the game, then recognises them as a person.
	///
	/// Returns their personal id.
	fn sign_up_recognised(who: &AccountId32) -> PersonalId {
		sign_up(who);
		recognise(who)
	}

	/// Recognises `who`, a participant, as a person.
	///
	/// Returns their personal id.
	fn recognise(who: &AccountId32) -> PersonalId {
		let id = People::reserve_new_id();
		let (key, _) = mock_key(id);
		assert_ok!(People::recognize_personhood(id, Some(key)));
		set_recognition(who, Recognition::Recognized { id, newly_recognized: false });
		id
	}

	fn set_recognition(who: &AccountId32, recognition: Recognition) {
		Participants::<Test>::mutate(AccountOrPerson::Account(who.clone()), |participant| {
			participant.as_mut().expect("sign-up onboards the account").recognition = recognition;
		});
	}

	/// Suspends `who`, a participant, recognised as a person or not.
	fn suspend(who: &AccountId32) {
		let id = match Participants::<Test>::get(AccountOrPerson::Account(who.clone()))
			.expect("sign-up onboards the account")
			.recognition
		{
			Recognition::Recognized { id, .. } => id,
			_ => recognise(who),
		};
		set_recognition(who, Recognition::Suspended(id));
	}

	/// Sets the tenure of `who`, a participant.
	fn set_tenure(who: &AccountId32, tenure: GamesAttended) {
		Participants::<Test>::mutate(AccountOrPerson::Account(who.clone()), |participant| {
			participant
				.as_mut()
				.expect("sign-up onboards the account")
				.attended_games_while_recognized = tenure;
		});
	}

	/// Starts the game at time zero and signs ALICE up as a recognised person.
	fn set_up_alice() -> GameIdx {
		assert_ok!(Members::create_collection(
			0,
			PEOPLE_MEMBER_IDENTIFIER,
			1,
			RingMode::Flexible,
			RingExponent::R2e9,
			None,
		));
		start_scheduled_game(&schedule());
		sign_up_recognised(&ALICE);
		GameStore::<Test>::get().expect("the game is registering").index
	}

	/// Starts the game at time zero and signs ALICE up as a recognised person and BOB, CHARLIE and
	/// DAVE as accounts that are not persons.
	fn set_up_full_group() -> GameIdx {
		let game = set_up_alice();
		for who in [BOB, CHARLIE, DAVE] {
			sign_up(&who);
		}
		game
	}

	/// Plays the game to its end. Each of `reporters` reports every co-player as a person, so
	/// they attend and the players that do not report do not.
	fn play_to_end(reporters: &[AccountId32]) {
		advance_to_reporting_phase(&schedule());
		for who in reporters {
			let player = AccountOrPerson::Account(who.clone());
			assert_ok!(Game::report(
				RuntimeOrigin::signed(who.clone()),
				build_report_with_opinion(&player, |_| Report::Person),
			));
		}
		set_time(GameTimes::<Test>::reporting_end(&schedule()) as u64 + 1);
		while GameStore::<Test>::get().is_some() {
			advance_process();
		}
	}

	fn claim_tenure_credits(who: &AccountId32) -> DispatchResultWithPostInfo {
		Game::claim_tenure_credits(RuntimeOrigin::signed(who.clone()))
	}

	fn slots(game: GameIdx, who: &AccountId32) -> AwardedCredits {
		AwardedNftClaimCredits::<Test>::get(game, AccountOrPerson::Account(who.clone()))
	}

	fn tenure_claim_of(who: &AccountId32) -> Option<u32> {
		TenureClaims::<Test>::get(AccountOrPerson::Account(who.clone()))
	}

	/// The tenure credits of `game` awarded to `who` so far, by threshold index.
	fn awarded_tenure_credits(game: GameIdx, who: &AccountId32) -> Vec<u32> {
		let player = AccountOrPerson::Account(who.clone());
		let credits = awarded_credits(&player);
		(0..MaxTenureThresholds::get())
			.filter(|&index| {
				credits.contains(&NftCredits::compute_tenure_credit(game, index, &player))
			})
			.collect::<Vec<_>>()
	}

	#[test]
	fn a_new_game_opens_its_tenure_claim_window_before_play() {
		new_test_ext().execute_with(|| {
			start_scheduled_game(&schedule());
			assert_eq!(GameStore::<Test>::get().unwrap().tenure_claim_opens, PLAY - WINDOW);
		});
	}

	#[test]
	fn a_person_is_awarded_one_credit_per_threshold_reached_at_tenure_claim() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1, 2, 5]);
			let game = set_up_alice();
			set_tenure(&ALICE, 3);
			set_time(OPENS);

			let post = claim_tenure_credits(&ALICE).expect("ALICE claims tenure credits");

			assert_eq!(slots(game, &ALICE).count(), 3);
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0, 1, 2]);
			assert_eq!(tenure_claim_of(&ALICE), Some(3));
			System::assert_has_event(
				Event::<Test>::TenureCreditsClaimed {
					player: AccountOrPerson::Account(ALICE),
					game_index: game,
					credits: 3,
				}
				.into(),
			);
			assert_eq!(post.pays_fee, Pays::No);
		});
	}

	#[test]
	fn a_candidate_tenure_claim_awards_nothing_before_the_game() {
		new_test_ext().execute_with(|| {
			let game = set_up_full_group();
			set_time(OPENS);

			let post = claim_tenure_credits(&BOB).expect("BOB claims tenure credits");

			assert_eq!(tenure_claim_of(&BOB), Some(1));
			assert_eq!(slots(game, &BOB).count(), 0);
			assert_eq!(awarded_credit_count(), 0);
			// Charged as a tenure claim that awards one credit, the least the weight covers.
			assert_eq!(
				post.actual_weight,
				Some(<MockWeightInfo as WeightInfo>::claim_tenure_credits(1))
			);
			assert_eq!(post.pays_fee, Pays::No);
		});
	}

	#[test]
	fn a_candidate_that_attends_is_awarded_their_tenure_credit() {
		new_test_ext().execute_with(|| {
			let game = set_up_full_group();
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&BOB));

			play_to_end(&[ALICE, BOB, CHARLIE, DAVE]);

			assert_eq!(awarded_tenure_credits(game, &BOB), vec![0]);
			assert_eq!(tenure_claim_of(&BOB), None);
		});
	}

	#[test]
	fn a_candidate_that_does_not_attend_forfeits_their_tenure_credit() {
		new_test_ext().execute_with(|| {
			let game = set_up_full_group();
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&BOB));

			play_to_end(&[ALICE, CHARLIE, DAVE]);

			assert_eq!(awarded_tenure_credits(game, &BOB), Vec::<u32>::new());
			assert_eq!(tenure_claim_of(&BOB), None);
		});
	}

	#[test]
	fn a_candidate_recognised_after_tenure_claim_is_paid_without_attending() {
		new_test_ext().execute_with(|| {
			let game = set_up_full_group();
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&BOB));
			recognise(&BOB);

			play_to_end(&[ALICE, CHARLIE, DAVE]);

			assert_eq!(awarded_tenure_credits(game, &BOB), vec![0]);
			assert_eq!(tenure_claim_of(&BOB), None);
		});
	}

	#[test]
	fn a_player_that_does_not_claim_earns_no_tenure_credit() {
		new_test_ext().execute_with(|| {
			let game = set_up_full_group();

			play_to_end(&[ALICE, BOB, CHARLIE, DAVE]);

			for who in [ALICE, BOB, CHARLIE, DAVE] {
				assert_eq!(awarded_tenure_credits(game, &who), Vec::<u32>::new());
			}
		});
	}

	#[test]
	fn tenure_counts_the_games_attended_while_recognised() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			set_up_full_group();
			// ALICE attends as a person and BOB as an account that is not a person.
			play_to_end(&[ALICE, BOB, CHARLIE, DAVE]);

			let play = PLAY + 10_000;
			let next = GameSchedule { game_play_time: play, ..schedule() };
			start_scheduled_game(&next);
			sign_up(&ALICE);
			sign_up(&BOB);
			set_time((play - WINDOW).into());

			assert_ok!(claim_tenure_credits(&ALICE));
			assert_ok!(claim_tenure_credits(&BOB));

			assert_eq!(tenure_claim_of(&ALICE), Some(2));
			assert_eq!(tenure_claim_of(&BOB), Some(1));
		});
	}

	#[test]
	fn a_player_that_claimed_in_a_game_claims_again_in_the_next() {
		new_test_ext().execute_with(|| {
			set_up_full_group();
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&ALICE));
			play_to_end(&[ALICE, BOB, CHARLIE, DAVE]);

			let play = PLAY + 10_000;
			let next = GameSchedule { game_play_time: play, ..schedule() };
			start_scheduled_game(&next);
			sign_up(&ALICE);
			set_time((play - WINDOW).into());

			// The first game raised ALICE's tenure, so this claim earns more than her first.
			assert_ok!(claim_tenure_credits(&ALICE));
			assert_eq!(tenure_claim_of(&ALICE), Some(2));
		});
	}

	#[test]
	fn a_person_whose_tenure_claim_does_not_fit_the_buffers_is_awarded_after_the_game() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			set_tenure(&ALICE, 1);
			set_time(OPENS);
			fill_credit_buffer(game, System::block_number(), 0);

			assert_ok!(claim_tenure_credits(&ALICE));
			assert_eq!(slots(game, &ALICE).count(), 0);
			assert_eq!(tenure_claim_of(&ALICE), Some(2));

			// ALICE does not attend, which a person's tenure claim does not depend on.
			play_to_end(&[BOB, CHARLIE, DAVE]);

			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0, 1]);
			assert_eq!(tenure_claim_of(&ALICE), None);
		});
	}

	#[test]
	fn a_person_awarded_at_tenure_claim_is_not_awarded_again_after_the_game() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			set_tenure(&ALICE, 1);
			set_time(OPENS);
			fill_credit_buffer(game, System::block_number(), 1);

			// One credit fits the buffers now and the attendance backfill awards the other.
			assert_ok!(claim_tenure_credits(&ALICE));
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0]);

			play_to_end(&[ALICE, BOB, CHARLIE, DAVE]);

			let alice = AccountOrPerson::Account(ALICE);
			let credits = awarded_credits(&alice);
			for index in 0..2 {
				let credit = NftCredits::compute_tenure_credit(game, index, &alice);
				assert_eq!(credits.iter().filter(|&&c| c == credit).count(), 1);
			}
		});
	}

	#[test]
	fn a_suspended_person_keeps_their_tenure_but_is_awarded_nothing_at_tenure_claim() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1, 2]);
			let game = set_up_full_group();
			set_tenure(&BOB, 1);
			suspend(&BOB);
			set_time(OPENS);

			assert_ok!(claim_tenure_credits(&BOB));

			assert_eq!(tenure_claim_of(&BOB), Some(2));
			assert_eq!(awarded_tenure_credits(game, &BOB), Vec::<u32>::new());
		});
	}

	#[test]
	fn a_suspended_person_that_attends_is_awarded_their_tenure_credits() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			set_tenure(&BOB, 1);
			suspend(&BOB);
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&BOB));

			play_to_end(&[ALICE, BOB, CHARLIE, DAVE]);

			assert_eq!(awarded_tenure_credits(game, &BOB), vec![0, 1]);
			assert_eq!(tenure_claim_of(&BOB), None);
		});
	}

	#[test]
	fn a_suspended_person_that_does_not_attend_forfeits_their_tenure_credits() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			set_tenure(&BOB, 1);
			suspend(&BOB);
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&BOB));

			play_to_end(&[ALICE, CHARLIE, DAVE]);

			assert_eq!(awarded_tenure_credits(game, &BOB), Vec::<u32>::new());
			assert_eq!(tenure_claim_of(&BOB), None);
		});
	}

	#[test]
	fn a_person_suspended_after_tenure_claim_receives_the_rest_only_if_they_attend() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			set_tenure(&ALICE, 1);
			set_time(OPENS);
			fill_credit_buffer(game, System::block_number(), 1);
			assert_ok!(claim_tenure_credits(&ALICE));
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0]);

			suspend(&ALICE);
			play_to_end(&[BOB, CHARLIE, DAVE]);

			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0]);
			assert_eq!(tenure_claim_of(&ALICE), None);
		});
	}

	#[test]
	fn an_alias_player_without_tenure_receives_one_credit() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_alice();
			let alias = [9u8; 32];
			let statement_account = AccountId32::new(alias);
			assert_ok!(Game::sign_up_with_alias(
				runtime_origin_for_alias(&alias),
				DEFAULT_IDENTIFIER_KEY,
				statement_account.clone(),
				StatementSignature(statement_account),
				None,
			));
			set_time(OPENS);

			assert_ok!(Game::claim_tenure_credits(runtime_origin_for_alias(&alias)));

			let player = AccountOrPerson::Person(alias);
			assert_eq!(TenureClaims::<Test>::get(&player), Some(1));
			assert_eq!(
				awarded_credits(&player),
				vec![NftCredits::compute_tenure_credit(game, 0, &player)]
			);
		});
	}

	#[test]
	fn a_participant_origin_checks_in() {
		new_test_ext().execute_with(|| {
			let game = set_up_alice();
			set_time(OPENS);

			assert_ok!(Game::claim_tenure_credits(
				indiv_pallet_score::Origin::<Test>::AccountParticipant(ALICE).into()
			));

			assert!(slots(game, &ALICE).contains(NftCredits::tenure_credit_slot(0)));
		});
	}

	#[test]
	fn tenure_credits_counts_what_a_tenure_claim_grants() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 2, 5]);
			set_up_alice();
			set_tenure(&ALICE, 2);
			let alice = AccountOrPerson::Account(ALICE);
			set_time(OPENS);
			assert_eq!(Game::tenure_credits(alice.clone()), Ok(2));
			assert_ok!(claim_tenure_credits(&ALICE));

			assert_eq!(
				Game::tenure_credits(alice),
				Err(Error::<Test>::TenureCreditsAlreadyClaimed.into())
			);
		});
	}

	#[test]
	fn tenure_credits_reports_why_a_tenure_claim_fails() {
		new_test_ext().execute_with(|| {
			let alice = AccountOrPerson::Account(ALICE);
			assert_eq!(Game::tenure_credits(alice.clone()), Err(Error::<Test>::NoGame.into()));

			set_up_alice();
			set_time(OPENS - 1);
			assert_eq!(
				Game::tenure_credits(alice.clone()),
				Err(Error::<Test>::TenureClaimNotOpen.into())
			);

			set_time(PLAY.into());
			assert_eq!(Game::tenure_credits(alice), Err(Error::<Test>::TenureClaimClosed.into()));

			set_time(OPENS);
			assert_eq!(
				Game::tenure_credits(AccountOrPerson::Account(BOB)),
				Err(Error::<Test>::NotRegistered.into())
			);
		});
	}

	#[test]
	fn a_tenure_claim_refunds_down_to_the_credits_it_awards() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1, 2]);
			let game = set_up_alice();
			set_tenure(&ALICE, 2);
			set_time(OPENS);
			fill_credit_buffer(game, System::block_number(), 2);

			let post = claim_tenure_credits(&ALICE).expect("ALICE claims tenure credits");

			// ALICE earns three credits, but the buffers have room for two.
			assert_eq!(tenure_claim_of(&ALICE), Some(3));
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0, 1]);
			let declared = Call::<Test>::claim_tenure_credits {}.get_dispatch_info().call_weight;
			let actual = post.actual_weight.expect("the tenure claim reports its weight");
			assert_eq!(actual, <MockWeightInfo as WeightInfo>::claim_tenure_credits(2));
			assert!(actual.all_lt(declared));
		});
	}

	#[test]
	fn a_player_checks_in_once_even_when_the_thresholds_drop() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![1, 3]);
			let game = set_up_alice();
			set_tenure(&ALICE, 2);
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&ALICE));

			set_thresholds(vec![1, 2]);

			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::TenureCreditsAlreadyClaimed
			);
			assert_eq!(slots(game, &ALICE).count(), 1);
			assert_eq!(tenure_claim_of(&ALICE), Some(1));
		});
	}

	#[test]
	fn a_tenure_claim_with_nothing_new_is_refused_and_pays() {
		new_test_ext().execute_with(|| {
			set_up_full_group();
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&BOB));

			let refused = claim_tenure_credits(&BOB).expect_err("nothing is left to claim");

			assert_eq!(refused.error, Error::<Test>::TenureCreditsAlreadyClaimed.into());
			assert_eq!(refused.post_info.pays_fee, Pays::Yes);
			assert_eq!(
				refused.post_info.actual_weight,
				Some(<MockWeightInfo as WeightInfo>::claim_tenure_credits(1))
			);
			assert_eq!(tenure_claim_of(&BOB), Some(1));
		});
	}

	#[test]
	fn a_tenure_below_every_threshold_earns_nothing() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![1]);
			set_up_full_group();
			set_time(OPENS);

			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::NoTenureCredit
			);
			// Without a threshold of zero, a candidate earns nothing.
			assert_err_ignore_postinfo!(claim_tenure_credits(&BOB), Error::<Test>::NoTenureCredit);
			assert_eq!(tenure_claim_of(&BOB), None);
		});
	}

	#[test]
	fn a_player_with_tenure_earns_nothing_when_the_thresholds_are_emptied() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			set_tenure(&ALICE, 3);
			set_time(OPENS);

			set_thresholds(vec![]);

			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::NoTenureCredit
			);
			assert_err_ignore_postinfo!(claim_tenure_credits(&BOB), Error::<Test>::NoTenureCredit);
			assert_eq!(tenure_claim_of(&ALICE), None);
			assert_eq!(slots(game, &ALICE).count(), 0);
		});
	}

	#[test]
	fn a_tenure_claim_made_before_the_thresholds_are_emptied_is_awarded_after_the_game() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			set_tenure(&ALICE, 1);
			set_time(OPENS);
			fill_credit_buffer(game, System::block_number(), 0);
			assert_ok!(claim_tenure_credits(&ALICE));
			assert_eq!(slots(game, &ALICE).count(), 0);

			set_thresholds(vec![]);
			play_to_end(&[ALICE, BOB, CHARLIE, DAVE]);

			// The tenure claim holds the credits it earned when ALICE claimed.
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0, 1]);
			assert_eq!(tenure_claim_of(&ALICE), None);
		});
	}

	#[test]
	fn tenure_claims_open_at_the_window_and_close_at_play() {
		new_test_ext().execute_with(|| {
			set_up_alice();

			set_time(OPENS - 1);
			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::TenureClaimNotOpen
			);
			set_time(PLAY.into());
			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::TenureClaimClosed
			);

			set_time(PLAY as u64 - 1);
			assert_ok!(claim_tenure_credits(&ALICE));
		});
	}

	#[test]
	fn tenure_claims_stay_open_through_the_shuffle_and_reporting() {
		new_test_ext().execute_with(|| {
			set_up_full_group();
			set_time(GameTimes::<Test>::registration_end(&schedule()) as u64 + 1);

			advance_process();
			assert!(matches!(GameStore::<Test>::get().unwrap().state, GameState::Shuffle { .. }));
			assert_ok!(claim_tenure_credits(&ALICE));

			advance_process();
			assert!(matches!(GameStore::<Test>::get().unwrap().state, GameState::Reporting { .. }));
			assert_ok!(claim_tenure_credits(&BOB));
		});
	}

	#[test]
	fn a_game_without_a_window_takes_no_tenure_claim() {
		new_test_ext().execute_with(|| {
			start_scheduled_game(&GameSchedule { tenure_claim_window: 0, ..schedule() });
			set_time(PLAY as u64 - 1);

			// Tenure claims open at play, which is also when they close.
			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::TenureClaimClosed
			);
		});
	}

	#[test]
	fn a_cancelling_game_takes_no_tenure_claim() {
		new_test_ext().execute_with(|| {
			set_up_alice();
			set_time(OPENS);
			GameStore::<Test>::mutate(|game| {
				game.as_mut().unwrap().state =
					GameState::Cancelling { step: CancellingStep::Step1DrainShuffle };
			});

			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::TenureClaimClosed
			);

			// A cancelling game never opens, so the window is closed rather than not yet open.
			set_time(OPENS - 1);
			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::TenureClaimClosed
			);
		});
	}

	#[test]
	fn a_processing_game_takes_no_tenure_claim() {
		new_test_ext().execute_with(|| {
			set_up_alice();
			set_time(OPENS);
			GameStore::<Test>::mutate(|game| {
				game.as_mut().unwrap().state = GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers {
						last_iteration: None,
						player_count: 0,
					},
				};
			});

			assert_err_ignore_postinfo!(
				claim_tenure_credits(&ALICE),
				Error::<Test>::TenureClaimClosed
			);
		});
	}

	#[test]
	fn a_cancelled_game_drops_its_tenure_claims() {
		new_test_ext().execute_with(|| {
			let game = set_up_full_group();
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&ALICE));
			assert_ok!(claim_tenure_credits(&BOB));

			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));
			while GameStore::<Test>::get().is_some() {
				advance_process();
			}

			assert_eq!(TenureClaims::<Test>::iter().count(), 0);
			// ALICE keeps the credit awarded at the claim, and BOB receives none.
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0]);
			assert_eq!(awarded_tenure_credits(game, &BOB), Vec::<u32>::new());
		});
	}

	#[test]
	fn a_cancelled_game_clears_the_slots_of_every_claimant() {
		new_test_ext().execute_with(|| {
			let game = set_up_full_group();
			sign_up_recognised(&EVE);
			set_time(OPENS);
			assert_ok!(claim_tenure_credits(&ALICE));
			assert_ok!(claim_tenure_credits(&EVE));

			// EVE unregisters with her awarded slot. ALICE stays registered with hers.
			assert_ok!(Game::unregister(RuntimeOrigin::signed(EVE)));
			assert_eq!(slots(game, &ALICE).count(), 1);
			assert_eq!(slots(game, &EVE).count(), 1);

			assert_ok!(Game::cancel_game(RuntimeOrigin::root()));
			while GameStore::<Test>::get().is_some() {
				advance_process();
			}

			assert_eq!(AwardedNftClaimCredits::<Test>::iter().count(), 0);
			assert_eq!(TenureClaims::<Test>::iter().count(), 0);
		});
	}

	#[test]
	fn a_player_that_unregisters_keeps_their_tenure_claim_and_is_paid_as_an_absent_player() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			sign_up(&EVE);
			set_tenure(&ALICE, 1);
			set_time(OPENS);
			fill_credit_buffer(game, System::block_number(), 1);

			// One of ALICE's credits fits the buffers now. EVE is not a person and is awarded
			// nothing before the game.
			assert_ok!(claim_tenure_credits(&ALICE));
			assert_ok!(claim_tenure_credits(&EVE));
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0]);

			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));
			assert_ok!(Game::unregister(RuntimeOrigin::signed(EVE)));

			assert_eq!(tenure_claim_of(&ALICE), Some(2));
			assert_eq!(tenure_claim_of(&EVE), Some(1));
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0]);

			play_to_end(&[BOB, CHARLIE, DAVE]);

			// The attendance backfill pays a person the rest of a tenure claim, and pays an
			// absent account that is not a person nothing.
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0, 1]);
			assert_eq!(awarded_tenure_credits(game, &EVE), Vec::<u32>::new());
			assert_eq!(TenureClaims::<Test>::iter().count(), 0);
		});
	}

	#[test]
	fn a_player_that_unregisters_cannot_claim_tenure_credits_again() {
		new_test_ext().execute_with(|| {
			set_thresholds(vec![0, 1]);
			let game = set_up_full_group();
			set_tenure(&ALICE, 1);
			set_time(OPENS);
			fill_credit_buffer(game, System::block_number(), 1);

			// One credit fits the buffers now.
			assert_ok!(claim_tenure_credits(&ALICE));
			assert_ok!(Game::unregister(RuntimeOrigin::signed(ALICE)));

			// A tenure claim takes a registered player, and ALICE cannot sign up again.
			assert_err_ignore_postinfo!(claim_tenure_credits(&ALICE), Error::<Test>::NotRegistered);
			assert_noop!(
				Game::sign_up_with_account(
					RuntimeOrigin::signed(ALICE),
					DEFAULT_IDENTIFIER_KEY,
					None
				),
				Error::<Test>::UnregisteredFromGame
			);
			assert_eq!(awarded_tenure_credits(game, &ALICE), vec![0]);
		});
	}

	#[test]
	fn a_tenure_claim_without_a_game_is_refused() {
		new_test_ext().execute_with(|| {
			assert_err_ignore_postinfo!(claim_tenure_credits(&ALICE), Error::<Test>::NoGame);
		});
	}

	#[test]
	fn a_player_must_sign_up_to_claim_tenure_credits() {
		new_test_ext().execute_with(|| {
			set_up_full_group();
			set_time(OPENS);
			assert_err_ignore_postinfo!(claim_tenure_credits(&EVE), Error::<Test>::NotRegistered);

			play_to_end(&[ALICE, BOB, CHARLIE, DAVE]);
			let play = PLAY + 10_000;
			start_scheduled_game(&GameSchedule { game_play_time: play, ..schedule() });
			set_time((play - WINDOW).into());

			// ALICE played the previous game, but did not sign up for this one.
			let player = Players::<Test>::get(AccountOrPerson::Account(ALICE))
				.expect("ALICE stays a player after the game");
			assert_eq!(player.registration, PlayerRegistration::NotRegistered);
			let refused = claim_tenure_credits(&ALICE).expect_err("ALICE did not sign up");
			assert_eq!(refused.error, Error::<Test>::NotRegistered.into());
			assert_eq!(refused.post_info.pays_fee, Pays::Yes);
			assert_eq!(tenure_claim_of(&ALICE), None);
		});
	}

	#[test]
	fn player_process_step1_reserves_room_for_tenure_credits() {
		// The buffers hold a player's report credits but not their tenure credits too, so step1
		// processes nobody.
		new_test_ext().execute_with(|| {
			let game = set_up_full_group();
			advance_to_reporting_phase(&schedule());
			set_time(GameTimes::<Test>::reporting_end(&schedule()) as u64 + 1);

			for _ in 0..4 {
				fill_credit_buffer(
					game,
					System::block_number() + 1,
					3 + MaxTenureThresholds::get() - 1,
				);
				advance_process();
			}

			assert!(matches!(
				GameStore::<Test>::get().map(|game| game.state),
				Some(GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers { last_iteration: None, .. },
				})
			));
		});
	}

	#[test]
	fn the_default_thresholds_apply_until_set() {
		new_test_ext().execute_with(|| {
			assert_eq!(TenureThresholds::<Test>::get().into_inner(), vec![0, 1, 2]);
			assert_eq!(Game::tenure_credit_count(0), 1);
			assert_eq!(Game::tenure_credit_count(1), 2);
			assert_eq!(Game::tenure_credit_count(2), 3);
			assert_eq!(Game::tenure_credit_count(5), 3);
		});
	}

	#[test]
	fn setting_thresholds_requires_the_manager_origin() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			assert_noop!(
				Game::set_tenure_thresholds(
					RuntimeOrigin::signed(ALICE),
					BoundedVec::truncate_from(vec![1])
				),
				DispatchError::BadOrigin
			);

			set_thresholds(vec![1, 2]);

			assert_eq!(TenureThresholds::<Test>::get().into_inner(), vec![1, 2]);
			System::assert_last_event(
				Event::<Test>::TenureThresholdsSet {
					thresholds: BoundedVec::truncate_from(vec![1, 2]),
				}
				.into(),
			);
		});
	}

	#[test]
	fn thresholds_must_be_strictly_ascending() {
		new_test_ext().execute_with(|| {
			for unsorted in [vec![2, 1], vec![1, 1]] {
				assert_noop!(
					Game::set_tenure_thresholds(
						RuntimeOrigin::root(),
						BoundedVec::truncate_from(unsorted)
					),
					Error::<Test>::UnsortedTenureThresholds
				);
			}
		});
	}

	#[test]
	fn tenure_credit_slots_sit_above_the_report_slots() {
		new_test_ext().execute_with(|| {
			assert_eq!(NftCredits::tenure_credit_slot(0), NftCredits::max_report_credit_slots());
			let last_report_slot = NftCredits::credit_slot(
				(<<Test as indiv_pallet_game::Config>::MaxRounds as Get<u32>>::get() - 1)
					as RoundIndex,
				<<Test as indiv_pallet_game::Config>::MaxGroupSize as Get<u32>>::get() - 1,
			);
			assert!(last_report_slot < NftCredits::tenure_credit_slot(0));
		});
	}
}

/// The game benchmarks that award credits, run against this pallet's buffers. The game's own mock
/// awards nothing, so only here does the setup show that the awards spill.
#[cfg(feature = "runtime-benchmarks")]
mod game_benchmarks {
	use super::*;
	use indiv_pallet_game::benchmarking::benches::{
		_claim_tenure_credits, _player_process_step1_inner_loop, _report,
	};

	/// The block the benchmarks award in.
	const BLOCK: u64 = 10;

	/// Asserts that the awards filled the buffer of [`BLOCK`] and spilled into the next one.
	fn assert_spilled() {
		assert_eq!(
			CreditBuffers::<Test>::get(BLOCK).map(|buffer| buffer.awards),
			Some(AWARDS_PER_TREE)
		);
		assert!(CreditBuffers::<Test>::get(BLOCK + 1).is_some_and(|buffer| buffer.awards > 0));
	}

	#[test]
	fn player_process_step1_inner_loop_spills() {
		new_test_ext().execute_with(|| {
			let rounds = <<Test as indiv_pallet_game::Config>::MaxRounds as Get<u32>>::get();
			assert_ok!(_player_process_step1_inner_loop::<Test>(rounds, true));

			assert_spilled();
		});
	}

	#[test]
	fn claim_tenure_credits_spills() {
		new_test_ext().execute_with(|| {
			assert_ok!(_claim_tenure_credits::<Test>(2, true));

			assert_spilled();
		});
	}

	#[test]
	fn report_spills() {
		new_test_ext().execute_with(|| {
			let max_group_size =
				<<Test as indiv_pallet_game::Config>::MaxGroupSize as Get<u32>>::get();
			assert_ok!(_report::<Test>(max_group_size - 1, 0, true));

			assert_spilled();
		});
	}
}
