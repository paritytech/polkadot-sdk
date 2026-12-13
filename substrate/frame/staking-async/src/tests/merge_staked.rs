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

//! Tests for `merge_staked`.

use super::*;
use crate::asset;
use frame_election_provider_support::ElectionDataProvider;
use mock::Session;

type VoterList = <T as Config>::VoterList;

const STASH_ALICE: AccountId = 60;
const STASH_BOB: AccountId = 61;
const E2E_STASH_ALICE: AccountId = 102;
const E2E_STASH_BOB: AccountId = 101;

fn merge_ext_builder() -> ExtBuilder {
	ExtBuilder::default().set_nominators_slashable(false)
}

fn e2e_ext_builder() -> ExtBuilder {
	merge_ext_builder().nominate(true).session_per_era(3).add_staker(
		E2E_STASH_ALICE,
		1_000,
		StakerStatus::<AccountId>::Nominator(vec![11, 21]),
	)
}

fn setup_nominator(stash: AccountId, amount: Balance, validator: AccountId) {
	asset::set_stakeable_balance::<T>(&stash, amount);
	assert_ok!(Staking::bond(RuntimeOrigin::signed(stash), amount, RewardDestination::Staked));
	assert_ok!(Staking::nominate(RuntimeOrigin::signed(stash), vec![validator]));
}

#[test]
fn merge_staked_partial_transfer_moves_hold_balance() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);

		let free_before = [STASH_ALICE, STASH_BOB].map(Balances::free_balance);
		let _ = staking_events_since_last_call();

		assert_ok!(Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30));

		assert_eq!(asset::staked::<T>(&STASH_ALICE), 70);
		assert_eq!(asset::staked::<T>(&STASH_BOB), 80);
		assert_eq!([STASH_ALICE, STASH_BOB].map(Balances::free_balance), free_before);
		assert_eq!(VoterList::get_score(&STASH_ALICE), Ok(70));
		assert_eq!(VoterList::get_score(&STASH_BOB), Ok(80));
		assert_eq!(
			staking_events_since_last_call(),
			vec![Event::StakeMerged {
				from: STASH_ALICE,
				to: STASH_BOB,
				amount: 30,
				from_rest: 70,
			}]
		);

		let ledger_bob = Ledger::<T>::get(STASH_BOB).expect("Bob is bonded; qed");
		assert_eq!(ledger_bob.active, 80);
		assert_eq!(ledger_bob.total, 80);

		let ledger_alice = Ledger::<T>::get(STASH_ALICE).expect("Alice is bonded; qed");
		assert_eq!(ledger_alice.active, 70);
		assert_eq!(ledger_alice.total, 70);
	});
}

#[test]
fn merge_staked_rejects_full_transfer_and_accepts_minimum_remainder() {
	merge_ext_builder().min_nominator_bond(50).build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 21);

		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 100),
			Error::<T>::InvalidMergeAmount
		);
		assert_ok!(Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 50));
		assert_eq!(asset::staked::<T>(&STASH_ALICE), 50);
		assert_eq!(asset::staked::<T>(&STASH_BOB), 100);
		assert_eq!(Payee::<T>::get(STASH_ALICE), Some(RewardDestination::Staked));
	});
}

#[test]
fn merge_staked_rolls_back_when_voter_list_is_locked() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 21);

		VoterList::lock();
		// assert_noop checks the entire storage root, including balances, ledgers and events.
		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30),
			Error::<T>::VoterListUnavailable
		);
		assert_eq!(VoterList::get_score(&STASH_ALICE), Ok(100));
		assert_eq!(VoterList::get_score(&STASH_BOB), Ok(50));
		VoterList::unlock();
		assert_ok!(Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30));
	});
}

#[test]
fn merge_staked_rolls_back_the_first_update_if_the_second_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 21);

		hypothetically!({
			assert_ok!(VoterList::on_remove(&STASH_BOB));
			assert_noop!(
				Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30),
				Error::<T>::VoterListUnavailable
			);
			assert_eq!(VoterList::get_score(&STASH_ALICE), Ok(100));
		});
	});
}

#[test]
fn merge_staked_waits_for_the_last_snapshot_page() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 2_000, 11);
		setup_nominator(STASH_BOB, 50, 21);

		let bounds = ElectionBoundsBuilder::default().voters_count(1.into()).build().voters;
		assert_ok!(Staking::electing_voters(bounds, 1));
		assert_eq!(VoterSnapshotStatus::<T>::get(), SnapshotStatus::Ongoing(STASH_ALICE));
		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30),
			Error::<T>::VoterListUnavailable
		);

		assert_ok!(Staking::electing_voters(DataProviderBounds::default(), 0));
		assert_eq!(VoterSnapshotStatus::<T>::get(), SnapshotStatus::Waiting);
		assert_ok!(Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30));
	});
}

#[test]
fn merge_staked_to_self_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_ALICE, 50),
			Error::<T>::MergeIdentical
		);
	});
}

#[test]
fn merge_staked_zero_amount_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);
		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 0),
			Error::<T>::InvalidMergeAmount
		);
	});
}

#[test]
fn merge_staked_exceeds_active_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);
		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 150),
			Error::<T>::InvalidMergeAmount
		);
	});
}

#[test]
fn merge_staked_with_pending_unlock_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);
		assert_ok!(Staking::unbond(RuntimeOrigin::signed(STASH_ALICE), 50));
		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30),
			Error::<T>::HasPendingUnlock
		);
	});
}

#[test]
fn merge_staked_requires_both_stashes_to_nominate() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		asset::set_stakeable_balance::<T>(&STASH_BOB, 50);
		assert_ok!(Staking::bond(RuntimeOrigin::signed(STASH_BOB), 50, RewardDestination::Staked));
		for (from, to) in [(STASH_ALICE, STASH_BOB), (STASH_BOB, STASH_ALICE)] {
			assert_noop!(
				Staking::merge_staked(RuntimeOrigin::signed(from), to, 30),
				Error::<T>::NotANominator
			);
		}
	});
}

#[test]
fn merge_staked_leaves_insufficient_bond_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);
		MinNominatorBond::<T>::set(50u64.into());
		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 60),
			Error::<T>::InsufficientBond
		);
	});
}

#[test]
fn merge_staked_while_nominators_are_slashable_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);
		AreNominatorsSlashable::<T>::put(true);

		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30),
			Error::<T>::SlashingRisk
		);
	});
}

#[test]
fn merge_staked_with_slashable_history_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);
		ErasNominatorsSlashable::<T>::insert(active_era(), true);

		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30),
			Error::<T>::SlashingRisk
		);
	});
}

#[test]
fn merge_staked_for_recent_validator_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);
		LastValidatorEra::<T>::insert(STASH_ALICE, active_era());

		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30),
			Error::<T>::SlashingRisk
		);
	});
}

#[test]
fn merge_staked_with_relevant_offence_queue_fails() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 11);
		OffenceQueueEras::<T>::put(WeakBoundedVec::force_from(vec![active_era()], None));

		assert_noop!(
			Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30),
			Error::<T>::SlashingRisk
		);
		OffenceQueueEras::<T>::kill();
	});
}

#[test]
fn merge_staked_target_with_pending_unlock_accepts_merge() {
	merge_ext_builder().build_and_execute(|| {
		setup_nominator(STASH_ALICE, 100, 11);
		setup_nominator(STASH_BOB, 50, 21);
		assert_ok!(Staking::unbond(RuntimeOrigin::signed(STASH_BOB), 20));
		let unlocking = Ledger::<T>::get(STASH_BOB).expect("Bob is bonded; qed").unlocking;
		assert!(!unlocking.is_empty());
		let nominations = Nominators::<T>::get(STASH_BOB);

		assert_ok!(Staking::merge_staked(RuntimeOrigin::signed(STASH_ALICE), STASH_BOB, 30));

		assert_eq!(Ledger::<T>::get(STASH_ALICE).expect("Alice is bonded; qed").active, 70);
		let bob = Ledger::<T>::get(STASH_BOB).expect("Bob is bonded; qed");
		assert_eq!(bob.active, 60);
		assert_eq!(bob.total, 80);
		assert_eq!(bob.unlocking, unlocking);
		assert_eq!(Nominators::<T>::get(STASH_BOB), nominations);
		assert_eq!(asset::staked::<T>(&STASH_BOB), 80);
	});
}

fn merge_e2e_stake(amount: Balance) -> sp_runtime::DispatchResult {
	Staking::merge_staked(RuntimeOrigin::signed(E2E_STASH_ALICE), E2E_STASH_BOB, amount)
}

fn assert_era_payout(era: EraIndex, expected: [Balance; 2]) {
	let balances = || [E2E_STASH_ALICE, E2E_STASH_BOB].map(|who| asset::total_balance::<T>(&who));
	let before = balances();
	let _ = staking_events_since_last_call();
	make_all_reward_payment(era);
	let events = staking_events_since_last_call();
	assert!(!events.iter().any(|event| matches!(event, Event::Unexpected(_))));
	let after = balances();
	assert_eq!([after[0] - before[0], after[1] - before[1]], expected, "era {era}");
}

#[test]
fn merge_staked_preserves_unpaid_active_and_planned_era_rewards() {
	e2e_ext_builder().build_and_execute(|| {
		// Pay to the accounts so the payouts themselves do not change future election weights.
		for who in [E2E_STASH_ALICE, E2E_STASH_BOB, 11, 21] {
			assert_ok!(Staking::set_payee(
				RuntimeOrigin::signed(who),
				RewardDestination::Account(who)
			));
		}

		reward_all_elected();
		Session::roll_until_active_era(2);
		reward_all_elected();
		Session::roll_until_session(8);
		assert_eq!((active_era(), current_era()), (2, 3));

		// Era 1 is still unpaid. Era 3 has already been elected with the original stakes.
		assert_noop!(merge_e2e_stake(1_000), Error::<T>::InvalidMergeAmount);
		assert_ok!(merge_e2e_stake(300));
		assert_eq!(asset::staked::<T>(&E2E_STASH_ALICE), 700);
		assert_eq!(asset::staked::<T>(&E2E_STASH_BOB), 800);

		// Both validators have equal points. For the recorded exposures Alice and Bob
		// backed them with 1,000 and 500 respectively, out of 3,500 total stake.
		let original = [2_143, 1_071];
		assert_era_payout(1, original);
		Session::roll_until_active_era(3);
		assert_era_payout(2, original);
		reward_all_elected();
		Session::roll_until_active_era(4);
		assert_era_payout(3, original);

		// The first election after the merge uses the new 700 / 800 split.
		reward_all_elected();
		Session::roll_until_active_era(5);
		assert_era_payout(4, [1_499, 1_715]);
	});
}

#[test]
fn merge_staked_preserves_compounding_and_custom_payees_in_legacy_payouts() {
	e2e_ext_builder().legacy_reward_mode().build_and_execute(|| {
		let bob_payee = 1;
		assert_ok!(Staking::set_payee(
			RuntimeOrigin::signed(E2E_STASH_BOB),
			RewardDestination::Account(bob_payee)
		));
		reward_all_elected();
		Session::roll_until_active_era(2);
		assert_ok!(merge_e2e_stake(300));

		// Alice compounds her original share, while Bob's share goes to his chosen account.
		let before = asset::total_balance::<T>(&bob_payee);
		let _ = staking_events_since_last_call();
		make_all_reward_payment(1);
		assert!(!staking_events_since_last_call()
			.iter()
			.any(|event| matches!(event, Event::Unexpected(_))));
		assert_eq!(asset::staked::<T>(&E2E_STASH_ALICE), 700 + 2_143);
		assert_eq!(asset::staked::<T>(&E2E_STASH_BOB), 800);
		assert_eq!(asset::total_balance::<T>(&bob_payee), before + 1_071);
	});
}

#[test]
fn merge_staked_waits_for_slashable_history_and_deferred_slash() {
	e2e_ext_builder()
		.set_nominators_slashable(true)
		.slash_defer_duration(2)
		.build_and_execute(|| {
			// The offence occurred in era 1 while both nominators were slashable.
			assert_noop!(merge_e2e_stake(300), Error::<T>::SlashingRisk);
			AreNominatorsSlashable::<T>::put(false);
			Session::roll_until_active_era(2);
			add_slash_in_era(11, 1, Perbill::from_percent(10));
			Session::roll_next();
			assert_eq!(era_unapplied_slash_count(3), 1);
			assert_noop!(merge_e2e_stake(300), Error::<T>::SlashingRisk);

			Session::roll_until_active_era(3);
			Session::roll_next();
			let alice = asset::staked::<T>(&E2E_STASH_ALICE);
			let bob = asset::staked::<T>(&E2E_STASH_BOB);
			assert!(alice < 1_000 && bob < 500);
			// The slash was applied, but era 1 is still within the bonding window.
			assert_noop!(merge_e2e_stake(300), Error::<T>::SlashingRisk);

			Session::roll_until_active_era(1 + BondingDuration::get());
			assert_ok!(merge_e2e_stake(300));
			assert_eq!(asset::staked::<T>(&E2E_STASH_ALICE), alice - 300);
			assert_eq!(asset::staked::<T>(&E2E_STASH_BOB), bob + 300);
		});
}

#[test]
fn merge_staked_respects_slashability_at_the_time_of_each_offence() {
	e2e_ext_builder().build_and_execute(|| {
		Session::roll_until_active_era(2);
		assert_ok!(merge_e2e_stake(300));

		// Enable slashing for the next era. Past and active exposures retain their rules.
		AreNominatorsSlashable::<T>::put(true);
		for (era, validator) in [(1, 11), (2, 21)] {
			let before = asset::staked::<T>(&validator);
			add_slash_in_era(validator, era, Perbill::from_percent(10));
			Session::roll_next();
			assert!(asset::staked::<T>(&validator) < before);
			assert_eq!(asset::staked::<T>(&E2E_STASH_ALICE), 700);
			assert_eq!(asset::staked::<T>(&E2E_STASH_BOB), 800);
		}

		// New offences apply to the new exposures, and further merges are unavailable.
		Session::roll_until_active_era(3);
		assert_noop!(merge_e2e_stake(100), Error::<T>::SlashingRisk);
		let validator = Session::validators()[0];
		let exposure = Staking::eras_stakers(3, &validator);
		let fraction = Perbill::from_percent(10);
		add_slash_in_era(validator, 3, fraction);
		Session::roll_next();
		for (who, stake) in [(E2E_STASH_ALICE, 700), (E2E_STASH_BOB, 800)] {
			let share = exposure
				.others
				.iter()
				.find(|n| n.who == who)
				.expect("both nominators back the validator; qed");
			assert_eq!(asset::staked::<T>(&who), stake - fraction * share.value);
		}
	});
}
