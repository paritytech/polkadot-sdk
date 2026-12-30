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

//! Unit tests for the resources pallet.

use super::{pallet::*, *};
use crate::{
	migration::v2::{self, v1 as v1_storage, RecordConsumerAllowances},
	mock::*,
	types::{Credibility, NotificationReference},
	Error,
};
use codec::Encode;
use frame_support::{
	assert_noop, assert_ok,
	dispatch::{GetDispatchInfo, Pays},
	migrations::{SteppedMigration, SteppedMigrationError},
	traits::{Authorize, GetStorageVersion, Hooks, StorageVersion},
	weights::{Weight, WeightMeter},
};
use frame_system::RawOrigin as SystemOrigin;
use indiv_support::{
	context::{build_product_context, personhood},
	traits::AppendOnlyMembers,
};
use sp_core::Get;
use sp_runtime::{
	traits::DispatchTransaction,
	transaction_validity::{InvalidTransaction, TransactionSource},
	AccountId32,
};
use sp_statement_store::{get_allowance, increase_allowance_by, StatementAllowance};

// --- Test Helpers ---

/// Register a lite person with the given index. Uses a default communication identifier
/// (`comm_id(b"key1")`). Returns the account ID.
fn register_lite(idx: u64) -> AccountId32 {
	assert_ok!(Resources::register_lite_person(lite_person_origin(idx), comm_id(b"key1")));
	id_to_account(idx)
}

/// Register a full person: first registers a lite identity, then links it to a person
/// alias. The caller should set the clock beforehand. Returns the lite account ID.
fn register_full_person(lite_idx: u64, person_id: u64) -> AccountId32 {
	let lite_account = register_lite(lite_idx);
	let proof = mock_lite_proof(lite_account.clone());
	let origin = person_origin_for(person_id, 0, 0);
	assert_ok!(Resources::register_person(origin, lite_account.clone(), proof));
	lite_account
}

// --- Tests ---

#[test]
fn register_lite_person_success() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let user_account = id_to_account(1);
		let origin = lite_person_origin(1);
		let comm = comm_id(b"key1");

		assert_ok!(Resources::register_lite_person(origin.clone(), comm));

		let consumer_info = Consumers::<Test>::get(&user_account).unwrap();
		assert_eq!(consumer_info.identifier_key, comm);
		assert_eq!(consumer_info.credibility, Credibility::Lite);
		assert_eq!(System::sufficients(&user_account), 1); // Sufficiency increased

		System::assert_has_event(
			Event::<Test>::LitePersonRegistered { account: user_account }.into(),
		);
	});
}

#[test]
fn register_person_success() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let person_id = 10;
		let person_alias = id_to_alias(person_id);
		let origin = person_origin_for(person_id, 0, 0);

		let lite_account = register_lite(1);
		set_time_sec(100);

		let proof = mock_lite_proof(lite_account.clone());

		assert_ok!(Resources::register_person(origin.clone(), lite_account.clone(), proof));

		let consumer_info = Consumers::<Test>::get(&lite_account).unwrap();
		assert_eq!(consumer_info.identifier_key, comm_id(b"key1"));
		assert_eq!(
			consumer_info.credibility,
			Credibility::Person { alias: person_alias, last_update: 100, demoted: false }
		);
		assert_eq!(AccountOfAlias::<Test>::get(person_alias), Some(lite_account.clone()));
		assert_eq!(System::sufficients(&lite_account), 1); // Should still be 1

		System::assert_has_event(
			Event::<Test>::PersonRegistered { alias: person_alias, account: lite_account }.into(),
		);
	});
}

#[test]
fn register_fails_if_already_registered() {
	new_test_ext().execute_with(|| {
		let user_account = register_lite(1);

		// Try registering lite again
		assert_noop!(
			Resources::register_lite_person(lite_person_origin(1), comm_id(b"key1")),
			Error::<Test>::AlreadyRegistered
		);

		// Try registering as full person (linking this lite person)
		let person_id = 10;
		let person_alias = id_to_alias(person_id);
		let person_origin = person_origin_for(person_id, 0, 0);
		let proof = mock_lite_proof(user_account.clone());

		// Need to upgrade credibility before this check
		Consumers::<Test>::mutate(&user_account, |c| {
			if let Some(info) = c {
				info.credibility =
					Credibility::Person { alias: person_alias, last_update: 100, demoted: false };
			}
		});
		AccountOfAlias::<Test>::insert(person_alias, user_account.clone()); // Mock alias already used

		assert_noop!(
			Resources::register_person(person_origin.clone(), user_account.clone(), proof),
			Error::<Test>::AlreadyRegistered // Because alias is already registered
		);
	});
}

#[test]
fn register_person_fails_invalid_proof() {
	new_test_ext().execute_with(|| {
		let person_id = 10;
		let origin = person_origin_for(person_id, 0, 0);
		let lite_account = register_lite(1);

		// Create proof using a different account's authority
		let invalid_proof = mock_lite_proof(id_to_account(99)); // Proof for account 99

		assert_noop!(
			Resources::register_person(
				origin.clone(),
				lite_account.clone(),
				invalid_proof // Incorrect proof
			),
			Error::<Test>::InvalidProofOfOwnership
		);
	});
}

#[test]
fn register_person_fails_no_linked_lite_identity() {
	new_test_ext().execute_with(|| {
		let person_id = 10;
		let origin = person_origin_for(person_id, 0, 0);
		let non_existent_lite_account = id_to_account(99); // This account is not registered
		let proof = mock_lite_proof(non_existent_lite_account.clone());

		assert_noop!(
			Resources::register_person(
				origin.clone(),
				non_existent_lite_account.clone(), // Non-existent account
				proof
			),
			Error::<Test>::NoLinkedIdentity
		);
	});
}

#[test]
fn register_person_fails_lite_identity_already_linked() {
	new_test_ext().execute_with(|| {
		let person1_id = 10;
		let person1_origin = person_origin_for(person1_id, 0, 0);

		let person2_id = 20;
		let person2_origin = person_origin_for(person2_id, 1, 0); // Different ring/rev

		let lite_account = register_lite(1);

		// Person 1 links the lite account
		let proof1 = mock_lite_proof(lite_account.clone());
		assert_ok!(Resources::register_person(
			person1_origin.clone(),
			lite_account.clone(),
			proof1
		));

		// Person 2 tries to link the same lite account
		let proof2 = mock_lite_proof(lite_account.clone());
		assert_noop!(
			Resources::register_person(
				person2_origin.clone(),
				lite_account.clone(), // Already linked lite account
				proof2
			),
			Error::<Test>::AlreadyLinked
		);
	});
}

#[test]
fn touch_authorization_success() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let person_id = 10;
		let person_alias = id_to_alias(person_id);
		let person_origin = person_origin_for(person_id, 0, 0);
		set_time_sec(100);
		let lite_account = register_full_person(1, person_id);
		assert_eq!(
			Consumers::<Test>::get(&lite_account).unwrap().credibility,
			Credibility::Person { alias: person_alias, last_update: 100, demoted: false }
		);

		// Advance time past the minimum interval but within duration
		let duration: u32 = <Test as Config>::MinPersonAuthUpdateInterval::get();
		advance_time_sec(duration as u64 + 1);
		let new_time = TestClock::now().as_secs();

		// Touch authorization
		assert_ok!(Resources::touch_person_authorization(person_origin.clone()));

		// Check last_update is updated
		assert_eq!(
			Consumers::<Test>::get(&lite_account).unwrap().credibility,
			Credibility::Person { alias: person_alias, last_update: new_time, demoted: false }
		);

		System::assert_has_event(
			Event::<Test>::PersonAuthorizationTouched { account: lite_account }.into(),
		);
	});
}

#[test]
fn touch_authorization_fails_not_registered() {
	new_test_ext().execute_with(|| {
		let person_id = 10;
		let person_origin = person_origin_for(person_id, 0, 0); // Origin exists, but not registered in Resources

		assert_noop!(
			Resources::touch_person_authorization(person_origin.clone()),
			Error::<Test>::NotRegistered
		);
	});
}

#[test]
fn touch_authorization_fails_not_full_person() {
	new_test_ext().execute_with(|| {
		let lite_account = register_lite(1);

		// Try touching with a Person origin (that isn't linked) - should fail NotRegistered
		let person_id = 10;
		let person_origin = person_origin_for(person_id, 0, 0);
		assert_noop!(
			Resources::touch_person_authorization(person_origin),
			Error::<Test>::NotRegistered
		);

		// Even if we somehow got a Person origin linked to the lite account's alias
		// (this shouldn't happen without register_person), the check inside touch
		// requires `Credibility::Person`.
		// Manually insert the alias mapping to test the inner check.
		let alias = id_to_alias(person_id);
		AccountOfAlias::<Test>::insert(alias, lite_account.clone());
		let origin = person_origin_for(person_id, 0, 0);
		assert_noop!(
			Resources::touch_person_authorization(origin),
			Error::<Test>::NotFullPerson // Fails because credibility is `Lite`
		);
	});
}

#[test]
fn touch_authorization_fails_too_early() {
	new_test_ext().execute_with(|| {
		let person_id = 10;
		let person_origin = person_origin_for(person_id, 0, 0);
		set_time_sec(100);
		register_full_person(1, person_id);

		// Advance time less than the minimum interval
		let duration: u32 = <Test as Config>::MinPersonAuthUpdateInterval::get();
		advance_time_sec(duration as u64 - 1);

		// Touch authorization should fail
		assert_noop!(
			Resources::touch_person_authorization(person_origin.clone()),
			Error::<Test>::TouchNotReady
		);
	});
}

#[test]
fn update_identifier_key_success() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);
		let user_account = register_lite(1);
		let origin = RuntimeOrigin::signed(user_account.clone());
		let new_comm = comm_id(b"key2");

		assert_ok!(Resources::update_identifier_key(origin.clone(), new_comm));
		assert_eq!(Consumers::<Test>::get(&user_account).unwrap().identifier_key, new_comm);

		System::assert_has_event(
			Event::<Test>::IdentifierKeyUpdated { account: user_account }.into(),
		);
	});
}

#[test]
fn update_identifier_key_fails_not_registered() {
	new_test_ext().execute_with(|| {
		let non_registered_account = id_to_account(99);
		let origin = RuntimeOrigin::signed(non_registered_account.clone());
		let new_comm = comm_id(b"key2");

		assert_noop!(
			Resources::update_identifier_key(origin.clone(), new_comm),
			Error::<Test>::NotRegistered
		);
	});
}

// --- Statement Allowance Tests ---

#[test]
fn allowance_increases_for_full_person_and_reverts_on_demote() {
	new_test_ext().execute_with(|| {
		System::set_block_number(1);

		let person_id = 10;
		let person_origin = person_origin_for(person_id, 0, 0);
		let lite_account = id_to_account(1);
		let lite_allowance = <Test as Config>::LitePersonStatementLimit::get();
		let person_allowance = <Test as Config>::PersonStatementLimit::get();

		assert_eq!(get_allowance(&lite_account), StatementAllowance::default());

		// Register lite person first.
		assert_ok!(Resources::register_lite_person(lite_person_origin(1), comm_id(b"key")));

		// Verify lite person gets lite statement limit.
		let allowance_after_lite = get_allowance(&lite_account);
		assert_eq!(allowance_after_lite, lite_allowance);

		// Upgrade to full person
		let proof = mock_lite_proof(lite_account.clone());
		set_time_sec(100);
		assert_ok!(Resources::register_person(person_origin.clone(), lite_account.clone(), proof));

		// Verify full person gets higher statement limit.
		let allowance_after_person = get_allowance(&lite_account);
		assert_eq!(allowance_after_person, person_allowance);

		// Advance time past PersonAuthDuration (authorization expires) and demote.
		let auth_duration: u32 = <Test as Config>::PersonAuthDuration::get();
		advance_time_sec(auth_duration as u64 + 1);
		assert_ok!(Resources::demote_auth_expired(
			SystemOrigin::Authorized.into(),
			lite_account.clone()
		));

		// Verify expired person falls back to lite statement limit.
		let allowance_after_demote = get_allowance(&lite_account);
		assert_eq!(allowance_after_demote, lite_allowance);

		System::assert_has_event(Event::<Test>::PersonDemoted { account: lite_account }.into());
	});
}

#[test]
fn allowance_not_increased_on_duplicate_lite_register() {
	new_test_ext().execute_with(|| {
		let lite_account = id_to_account(1);
		let lite_allowance = <Test as Config>::LitePersonStatementLimit::get();

		assert_eq!(get_allowance(&lite_account), StatementAllowance::default());

		assert_ok!(Resources::register_lite_person(lite_person_origin(1), comm_id(b"key1")));
		assert_eq!(get_allowance(&lite_account), lite_allowance);

		assert_noop!(
			Resources::register_lite_person(lite_person_origin(1), comm_id(b"key2")),
			Error::<Test>::AlreadyRegistered
		);
		assert_eq!(get_allowance(&lite_account), lite_allowance);
	});
}

#[test]
fn allowance_not_increased_on_failed_person_register_invalid_proof() {
	new_test_ext().execute_with(|| {
		let person_origin = person_origin_for(10, 0, 0);
		let lite_allowance = <Test as Config>::LitePersonStatementLimit::get();

		let lite_account = register_lite(1);
		assert_eq!(get_allowance(&lite_account), lite_allowance);

		let invalid_proof = mock_lite_proof(id_to_account(2));
		assert_noop!(
			Resources::register_person(person_origin, lite_account.clone(), invalid_proof),
			Error::<Test>::InvalidProofOfOwnership
		);
		assert_eq!(get_allowance(&lite_account), lite_allowance);
	});
}

#[test]
fn allowance_not_increased_on_failed_person_register_already_linked() {
	new_test_ext().execute_with(|| {
		let lite_account = id_to_account(1);
		let first_person_origin = person_origin_for(10, 0, 0);
		let second_person_origin = person_origin_for(11, 0, 0);
		let lite_allowance = <Test as Config>::LitePersonStatementLimit::get();
		let person_allowance = <Test as Config>::PersonStatementLimit::get();

		assert_ok!(Resources::register_lite_person(lite_person_origin(1), comm_id(b"key1")));
		assert_eq!(get_allowance(&lite_account), lite_allowance);

		let proof = mock_lite_proof(lite_account.clone());
		set_time_sec(100);
		assert_ok!(Resources::register_person(
			first_person_origin,
			lite_account.clone(),
			proof.clone()
		));
		assert_eq!(get_allowance(&lite_account), person_allowance);

		assert_noop!(
			Resources::register_person(second_person_origin, lite_account.clone(), proof),
			Error::<Test>::AlreadyLinked
		);
		assert_eq!(get_allowance(&lite_account), person_allowance);
	});
}

#[test]
fn allowance_not_decreased_when_demote_not_expired() {
	new_test_ext().execute_with(|| {
		let person_allowance = <Test as Config>::PersonStatementLimit::get();

		set_time_sec(100);
		let lite_account = register_full_person(1, 10);
		assert_eq!(get_allowance(&lite_account), person_allowance);

		assert_noop!(
			Resources::demote_auth_expired(SystemOrigin::Authorized.into(), lite_account.clone()),
			Error::<Test>::PersonAuthNotExpired
		);
		assert_eq!(get_allowance(&lite_account), person_allowance);
	});
}

#[test]
fn allowance_not_decreased_when_demote_not_full_person() {
	new_test_ext().execute_with(|| {
		let lite_allowance = <Test as Config>::LitePersonStatementLimit::get();

		let lite_account = register_lite(1);
		assert_eq!(get_allowance(&lite_account), lite_allowance);

		assert_noop!(
			Resources::demote_auth_expired(SystemOrigin::Authorized.into(), lite_account.clone()),
			Error::<Test>::NotFullPerson
		);
		assert_eq!(get_allowance(&lite_account), lite_allowance);
	});
}

#[test]
fn demote_auth_expired_authorize_returns_custom_invalidity_when_not_demotable() {
	new_test_ext().execute_with(|| {
		assert_ok!(Resources::register_lite_person(lite_person_origin(1), comm_id(b"key1")));

		let call = crate::Call::<Test>::demote_auth_expired { account: id_to_account(1) };
		let result = call.authorize(TransactionSource::External);

		assert_eq!(
			result,
			Some(Err(InvalidTransaction::Custom(
				crate::extension::CustomValidity::InvalidPersonDemotion as u8
			)
			.into()))
		);
	});
}

#[test]
fn statement_allowance_lifecycle() {
	new_test_ext().execute_with(|| {
		let person_id = 10;
		let person_origin = person_origin_for(person_id, 0, 0);

		let lite_allowance = <Test as Config>::LitePersonStatementLimit::get();
		let person_allowance = <Test as Config>::PersonStatementLimit::get();

		// 1. Initially, the account should have zero allowance.
		let initial_allowance = get_allowance(id_to_account(1));
		assert_eq!(initial_allowance, StatementAllowance::default());

		// 2. Register as a lite person - should acquire lite person allowance.
		set_time_sec(100);
		let lite_account = register_lite(1);
		let allowance_after_lite = get_allowance(&lite_account);
		assert_eq!(allowance_after_lite, lite_allowance);

		// 3. Promote to a full person - should increase allowance to full person level.
		let proof = mock_lite_proof(lite_account.clone());
		assert_ok!(Resources::register_person(person_origin.clone(), lite_account.clone(), proof));
		let allowance_after_person = get_allowance(&lite_account);
		assert_eq!(allowance_after_person, person_allowance);

		// 4. Wait for person auth to expire, then demote via `demote_auth_expired`.
		// PersonAuthDuration is 20 seconds in the mock config.
		let auth_duration: u32 = <Test as Config>::PersonAuthDuration::get();
		advance_time_sec(auth_duration as u64 + 1);

		assert_ok!(Resources::demote_auth_expired(
			SystemOrigin::Authorized.into(),
			lite_account.clone()
		));

		// Verify allowance decreased back to lite person level.
		let allowance_after_demote = get_allowance(&lite_account);
		assert_eq!(allowance_after_demote, lite_allowance);

		// 5. Calling demote_auth_expired again should fail and not decrease allowance further.
		assert_noop!(
			Resources::demote_auth_expired(SystemOrigin::Authorized.into(), lite_account.clone()),
			Error::<Test>::AlreadyDemoted
		);

		// Verify allowance remains at lite person level (not decreased further).
		let allowance_after_second_demote = get_allowance(&lite_account);
		assert_eq!(allowance_after_second_demote, lite_allowance);
	});
}

/// Registers account 1 as a lite person holding `other` from another grant.
fn register_lite_person_with_other_grant(other: &StatementAllowance) -> AccountId32 {
	let lite_account = id_to_account(1);
	increase_allowance_by(&lite_account, other.clone());
	set_time_sec(100);
	assert_ok!(Resources::register_lite_person(lite_person_origin(1), comm_id(b"key1")));
	lite_account
}

/// Promotes the lite person `account` to a person with id 10.
fn promote_to_person(account: &AccountId32) {
	let proof = mock_lite_proof(account.clone());
	assert_ok!(Resources::register_person(person_origin_for(10, 0, 0), account.clone(), proof));
}

/// Lets the person authorisation of `account` expire and demotes it.
fn demote_expired_person(account: &AccountId32) {
	let auth_duration: u32 = <Test as Config>::PersonAuthDuration::get();
	advance_time_sec(auth_duration as u64 + 1);
	assert_ok!(Resources::demote_auth_expired(SystemOrigin::Authorized.into(), account.clone()));
}

/// Touches the person authorisation of the person with id 10.
fn touch_person() {
	let min_interval: u32 = <Test as Config>::MinPersonAuthUpdateInterval::get();
	advance_time_sec(min_interval as u64 + 1);
	assert_ok!(Resources::touch_person_authorization(person_origin_for(10, 0, 0)));
}

const OTHER_GRANT: StatementAllowance = StatementAllowance { max_count: 7, max_size: 70 };

#[test]
fn credibility_changes_replace_the_granted_allowance_after_limit_changes() {
	new_test_ext().execute_with(|| {
		let account = register_lite_person_with_other_grant(&OTHER_GRANT);
		promote_to_person(&account);
		assert_eq!(
			get_allowance(&account),
			OTHER_GRANT.saturating_add(PersonStatementLimit::get())
		);

		// Demotion revokes the granted person allowance, not the raised limit.
		let raised_person = StatementAllowance { max_count: 500, max_size: 160 * 1024 };
		PersonStatementLimit::set(&raised_person);
		demote_expired_person(&account);
		assert_eq!(
			get_allowance(&account),
			OTHER_GRANT.saturating_add(LitePersonStatementLimit::get())
		);

		// Touch revokes the granted lite allowance, not the lowered limit.
		LitePersonStatementLimit::set(&StatementAllowance { max_count: 1, max_size: 1 });
		touch_person();
		assert_eq!(get_allowance(&account), OTHER_GRANT.saturating_add(raised_person.clone()));
		assert_eq!(
			Consumers::<Test>::get(&account).map(|info| info.allowance),
			Some(raised_person.into())
		);
	});
}

#[test]
fn promotion_keeps_another_grant_with_one_empty_dimension() {
	new_test_ext().execute_with(|| {
		let size_only = StatementAllowance { max_count: 0, max_size: 70 };
		let account = register_lite_person_with_other_grant(&size_only);
		promote_to_person(&account);
		assert_eq!(get_allowance(&account), size_only.saturating_add(PersonStatementLimit::get()));
	});
}

/// A username in the storage version 1 layout.
fn v1_username(name: &[u8]) -> v1_storage::Username {
	name.to_vec().try_into().unwrap()
}

/// Rewrites the consumer `account` in the storage version 1 layout, with usernames and without
/// its allowance.
fn downgrade_consumer_to_v1(account: &AccountId32) {
	let info = Consumers::<Test>::get(account).unwrap();
	let full_username = match info.credibility {
		Credibility::Lite => None,
		Credibility::Person { .. } => Some(v1_username(b"personuser")),
	};
	v1_storage::Consumers::<Test>::insert(
		account,
		v1_storage::ConsumerInfo {
			identifier_key: info.identifier_key,
			full_username,
			lite_username: v1_username(b"liteuser.12"),
			credibility: info.credibility,
		},
	);
}

/// Rewrites every consumer in the storage version 1 layout and sets storage version 1.
fn downgrade_consumers_to_v1() {
	for account in Consumers::<Test>::iter_keys().collect::<Vec<_>>() {
		downgrade_consumer_to_v1(&account);
	}
	StorageVersion::new(1).put::<Resources>();
}

/// Stores the username reservation duration and one entry for each of `owners` in every username
/// storage map.
fn seed_username_storage(owners: &[AccountId32]) {
	v1_storage::UsernameReservationDuration::<Test>::put(60);
	for (i, owner) in owners.iter().enumerate() {
		let lite = v1_username(format!("liteuser.{i}").as_bytes());
		let reserved = v1_username(format!("reserved{i}").as_bytes());
		v1_storage::UsernameOwnerOf::<Test>::insert(lite, owner);
		v1_storage::UsernameReservationQueue::<Test>::insert(&reserved, vec![(owner.clone(), 100)]);
		v1_storage::ReservationOf::<Test>::insert(owner, reserved);
	}
}

/// The number of entries in the username storage maps, plus one for the reservation duration.
fn username_storage_len() -> usize {
	v1_storage::UsernameOwnerOf::<Test>::iter_keys().count() +
		v1_storage::UsernameReservationQueue::<Test>::iter_keys().count() +
		v1_storage::ReservationOf::<Test>::iter_keys().count() +
		usize::from(v1_storage::UsernameReservationDuration::<Test>::exists())
}

/// The weight of the step that removes one username storage entry.
fn username_step_weight() -> Weight {
	<Test as Config>::WeightInfo::migrate_username_entry_step()
}

/// The weight of the step that migrates one consumer.
fn consumer_step_weight() -> Weight {
	<Test as Config>::WeightInfo::migrate_consumer_allowances_step()
}

/// Run [`RecordConsumerAllowances`] to completion, one username storage entry or consumer per
/// step, and return the number of steps.
fn run_consumer_allowances_migration() -> u32 {
	let mut cursor = None;
	let mut steps = 0;
	loop {
		let limit = match cursor {
			Some(v2::Cursor::Consumers(_)) => consumer_step_weight(),
			_ => username_step_weight(),
		};
		let mut meter = WeightMeter::with_limit(limit);
		cursor = RecordConsumerAllowances::<Test>::step(cursor, &mut meter).unwrap();
		steps += 1;
		if cursor.is_none() {
			return steps;
		}
	}
}

/// Runs one step of [`RecordConsumerAllowances`] with `limit` and commits it, as a block does.
fn step_and_commit(
	ext: &mut sp_io::TestExternalities,
	cursor: Option<v2::Cursor<AccountId32>>,
	limit: Weight,
) -> Option<v2::Cursor<AccountId32>> {
	let cursor = ext.execute_with(|| {
		RecordConsumerAllowances::<Test>::step(cursor, &mut WeightMeter::with_limit(limit)).unwrap()
	});
	ext.commit_all().unwrap();
	cursor
}

/// The allowance recorded in the consumer `account`.
fn recorded_allowance(account: &AccountId32) -> Option<StatementAllowance> {
	Consumers::<Test>::get(account).map(|info| info.allowance.into())
}

#[test]
fn consumers_decode_wrongly_before_the_migration_rewrites_them() {
	new_test_ext().execute_with(|| {
		set_time_sec(100);
		register_lite(1);
		register_full_person(2, 20);
		let expected = Consumers::<Test>::iter().collect::<Vec<_>>();
		assert_eq!(expected.len(), 2);
		downgrade_consumers_to_v1();

		for (account, info) in expected {
			assert!(Consumers::<Test>::contains_key(&account));
			assert_ne!(Consumers::<Test>::get(&account), Some(info));
		}
	});
}

#[test]
fn migration_removes_the_username_storage_and_migrates_each_credibility() {
	new_test_ext().execute_with(|| {
		let lite = register_lite_person_with_other_grant(&OTHER_GRANT);
		promote_to_person(&lite);
		demote_expired_person(&lite);
		let person = register_full_person(2, 20);
		let still_lite = register_lite(3);
		let expected = Consumers::<Test>::iter().collect::<Vec<_>>();
		downgrade_consumers_to_v1();
		seed_username_storage(&[lite.clone(), person.clone()]);

		// One step per username storage entry, one per emptied map, one for the reservation
		// duration, one per consumer and a final step that finds no more consumers.
		assert_eq!(run_consumer_allowances_migration(), 6 + 3 + 1 + 3 + 1);
		assert_eq!(Resources::on_chain_storage_version(), 2);

		assert_eq!(username_storage_len(), 0);
		assert_eq!(recorded_allowance(&lite), Some(LitePersonStatementLimit::get()));
		assert_eq!(recorded_allowance(&still_lite), Some(LitePersonStatementLimit::get()));
		assert_eq!(recorded_allowance(&person), Some(PersonStatementLimit::get()));
		for (account, info) in expected {
			assert_eq!(Consumers::<Test>::get(&account), Some(info));
		}
	});
}

#[test]
fn migration_removes_committed_username_entries_across_steps() {
	let owners = [id_to_account(1), id_to_account(2), id_to_account(3)];
	let mut ext = new_test_ext();
	ext.execute_with(|| {
		seed_username_storage(&owners);
		StorageVersion::new(1).put::<Resources>();
	});
	// The migration removes backend entries, as on a live chain.
	ext.commit_all().unwrap();
	let limit = username_step_weight().saturating_mul(2);

	let cursor = step_and_commit(&mut ext, None, limit);

	assert_eq!(cursor, Some(v2::Cursor::UsernameOwnerOf));
	ext.execute_with(|| assert_eq!(v1_storage::UsernameOwnerOf::<Test>::iter_keys().count(), 1));

	// The step removes the last entry and then finds the map empty.
	let cursor = step_and_commit(&mut ext, cursor, limit);

	assert_eq!(cursor, Some(v2::Cursor::UsernameReservationQueue));
	ext.execute_with(|| {
		assert_eq!(v1_storage::UsernameOwnerOf::<Test>::iter_keys().count(), 0);
		assert_eq!(v1_storage::UsernameReservationQueue::<Test>::iter_keys().count(), 3);
	});
}

#[test]
fn migration_completes_in_one_step_on_empty_storage() {
	new_test_ext().execute_with(|| {
		StorageVersion::new(1).put::<Resources>();
		let mut meter = WeightMeter::new();

		assert_eq!(RecordConsumerAllowances::<Test>::step(None, &mut meter), Ok(None));

		assert_eq!(Resources::on_chain_storage_version(), 2);
		// One step per empty map, one for the reservation duration and one that finds no
		// consumer.
		assert_eq!(
			meter.consumed(),
			username_step_weight().saturating_mul(4).saturating_add(consumer_step_weight())
		);
	});
}

#[test]
fn migration_step_fails_without_weight_for_one_entry_or_consumer() {
	new_test_ext().execute_with(|| {
		let account = register_lite_person_with_other_grant(&OTHER_GRANT);
		downgrade_consumers_to_v1();
		seed_username_storage(&[account]);

		for (cursor, required) in [
			(None, username_step_weight()),
			(Some(v2::Cursor::Consumers(None)), consumer_step_weight()),
		] {
			let mut meter =
				WeightMeter::with_limit(required.saturating_sub(Weight::from_parts(1, 0)));

			assert_eq!(
				RecordConsumerAllowances::<Test>::step(cursor, &mut meter),
				Err(SteppedMigrationError::InsufficientWeight { required })
			);
		}
	});
}

#[test]
fn consumer_allowances_migration_skips_a_chain_not_at_version_1() {
	new_test_ext().execute_with(|| {
		let account = register_lite_person_with_other_grant(&OTHER_GRANT);
		downgrade_consumers_to_v1();
		seed_username_storage(std::slice::from_ref(&account));
		let stored = v1_storage::Consumers::<Test>::get(&account);
		assert!(stored.is_some());
		StorageVersion::new(2).put::<Resources>();
		let mut meter = WeightMeter::new();

		assert_eq!(RecordConsumerAllowances::<Test>::step(None, &mut meter), Ok(None));

		assert_eq!(meter.consumed(), Weight::zero());
		assert_eq!(v1_storage::Consumers::<Test>::get(&account), stored);
		assert_eq!(username_storage_len(), 4);
	});
}

/// Registers account 1 as a person and account 2 as a lite person, moves the storage to version 1
/// with username storage and migrates it. Returns the pre-upgrade state.
#[cfg(feature = "try-runtime")]
fn migrate_consumers_with_pre_upgrade_state() -> Vec<u8> {
	let person = register_lite_person_with_other_grant(&OTHER_GRANT);
	promote_to_person(&person);
	register_lite(2);
	downgrade_consumers_to_v1();
	seed_username_storage(&[person]);
	let state = RecordConsumerAllowances::<Test>::pre_upgrade().unwrap();
	run_consumer_allowances_migration();
	state
}

#[test]
#[cfg(feature = "try-runtime")]
fn consumer_allowances_try_runtime_checks_accept_a_complete_migration() {
	new_test_ext().execute_with(|| {
		let state = migrate_consumers_with_pre_upgrade_state();

		assert_ok!(RecordConsumerAllowances::<Test>::post_upgrade(state));
	});
}

#[test]
#[cfg(feature = "try-runtime")]
fn consumer_allowances_try_runtime_checks_reject_a_wrong_allowance() {
	new_test_ext().execute_with(|| {
		let state = migrate_consumers_with_pre_upgrade_state();
		Consumers::<Test>::mutate(id_to_account(1), |info| {
			info.as_mut().unwrap().allowance = LitePersonStatementLimit::get().into()
		});

		assert_eq!(
			RecordConsumerAllowances::<Test>::post_upgrade(state),
			Err("a consumer must keep its identifier key and credibility and record the \
			     allowance of its credibility"
				.into())
		);
	});
}

#[test]
#[cfg(feature = "try-runtime")]
fn consumer_allowances_try_runtime_checks_reject_a_consumer_in_the_version_1_layout() {
	// Account 1 is a person and account 2 is a lite person.
	for account in [id_to_account(1), id_to_account(2)] {
		new_test_ext().execute_with(|| {
			let state = migrate_consumers_with_pre_upgrade_state();
			downgrade_consumer_to_v1(&account);

			assert!(RecordConsumerAllowances::<Test>::post_upgrade(state).is_err());
		});
	}
}

#[test]
#[cfg(feature = "try-runtime")]
fn consumer_allowances_try_runtime_checks_reject_leftover_username_storage() {
	let leftovers: [(fn(), &str); 4] = [
		(
			|| v1_storage::UsernameOwnerOf::<Test>::insert(v1_username(b"name"), id_to_account(1)),
			"the migration must remove every username owner",
		),
		(
			|| {
				v1_storage::UsernameReservationQueue::<Test>::insert(
					v1_username(b"name"),
					vec![(id_to_account(1), 100)],
				)
			},
			"the migration must remove every username reservation queue",
		),
		(
			|| v1_storage::ReservationOf::<Test>::insert(id_to_account(1), v1_username(b"name")),
			"the migration must remove every username reservation",
		),
		(
			|| v1_storage::UsernameReservationDuration::<Test>::put(60),
			"the migration must remove the username reservation duration",
		),
	];
	for (leave, message) in leftovers {
		new_test_ext().execute_with(|| {
			let state = migrate_consumers_with_pre_upgrade_state();
			leave();

			assert_eq!(RecordConsumerAllowances::<Test>::post_upgrade(state), Err(message.into()));
		});
	}
}

#[test]
fn promotion_after_a_limit_change_revokes_the_migrated_allowance() {
	new_test_ext().execute_with(|| {
		let account = register_lite_person_with_other_grant(&OTHER_GRANT);
		downgrade_consumers_to_v1();
		run_consumer_allowances_migration();
		LitePersonStatementLimit::set(&StatementAllowance { max_count: 5, max_size: 2 * 1024 });

		promote_to_person(&account);

		assert_eq!(
			get_allowance(&account),
			OTHER_GRANT.saturating_add(PersonStatementLimit::get())
		);
	});
}

#[test]
fn demotion_after_a_limit_change_revokes_the_migrated_allowance() {
	new_test_ext().execute_with(|| {
		let account = register_lite_person_with_other_grant(&OTHER_GRANT);
		promote_to_person(&account);
		downgrade_consumers_to_v1();
		run_consumer_allowances_migration();
		PersonStatementLimit::set(&StatementAllowance { max_count: 40, max_size: 8 * 1024 });

		demote_expired_person(&account);

		assert_eq!(
			get_allowance(&account),
			OTHER_GRANT.saturating_add(LitePersonStatementLimit::get())
		);
	});
}

#[test]
fn touch_restores_allowance_for_demoted_person() {
	new_test_ext().execute_with(|| {
		let person_id = 10;
		let person_alias = id_to_alias(person_id);
		let person_origin = person_origin_for(person_id, 0, 0);

		let lite_allowance = <Test as Config>::LitePersonStatementLimit::get();
		let person_allowance = <Test as Config>::PersonStatementLimit::get();

		// Register as lite person, then promote to full person.
		set_time_sec(100);
		let lite_account = register_full_person(1, person_id);
		assert_eq!(get_allowance(&lite_account), person_allowance);

		// Let person auth expire and demote.
		let auth_duration: u32 = <Test as Config>::PersonAuthDuration::get();
		advance_time_sec(auth_duration as u64 + 1);
		assert_ok!(Resources::demote_auth_expired(
			SystemOrigin::Authorized.into(),
			lite_account.clone()
		));
		assert_eq!(get_allowance(&lite_account), lite_allowance);
		assert_eq!(
			Consumers::<Test>::get(&lite_account).unwrap().credibility,
			Credibility::Person { alias: person_alias, last_update: 100, demoted: true }
		);

		// Touch to re-promote — allowance should be restored to full person level.
		let min_interval: u32 = <Test as Config>::MinPersonAuthUpdateInterval::get();
		advance_time_sec(min_interval as u64 + 1);
		let touch_time = TestClock::now().as_secs();
		assert_ok!(Resources::touch_person_authorization(person_origin.clone()));

		assert_eq!(get_allowance(&lite_account), person_allowance);
		assert_eq!(
			Consumers::<Test>::get(&lite_account).unwrap().credibility,
			Credibility::Person { alias: person_alias, last_update: touch_time, demoted: false }
		);
	});
}

#[test]
fn touch_applies_a_changed_person_limit() {
	new_test_ext().execute_with(|| {
		let account = register_lite_person_with_other_grant(&OTHER_GRANT);
		promote_to_person(&account);

		let raised_person = StatementAllowance { max_count: 500, max_size: 160 * 1024 };
		PersonStatementLimit::set(&raised_person);
		touch_person();

		assert_eq!(get_allowance(&account), OTHER_GRANT.saturating_add(raised_person.clone()));
		assert_eq!(
			Consumers::<Test>::get(&account).map(|info| info.allowance),
			Some(raised_person.into())
		);
		assert!(matches!(
			Consumers::<Test>::get(&account).unwrap().credibility,
			Credibility::Person { demoted: false, .. }
		));
	});
}

mod notification {
	use super::*;

	#[test]
	fn notification_registration_rejects_non_current_period() {
		new_test_ext().execute_with(|| {
			set_time_sec(3 * SECONDS_PER_DAY + 123);

			let current_period =
				Resources::notification_period_from_timestamp(TestClock::now().as_secs());
			let stale_period = current_period.saturating_sub(3);
			let reference = NotificationReference { period: stale_period, seq: 0 };
			let origin = notification_origin(42);

			assert_noop!(
				Resources::set_notification_statement_account_for_sequence(
					origin,
					reference,
					id_to_account(99),
				),
				Error::<Test>::InvalidNotificationPeriod
			);
		});
	}

	#[test]
	fn notification_registration_rejects_previous_period_within_grace_window() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);

			let current_period =
				Resources::notification_period_from_timestamp(TestClock::now().as_secs());
			let previous_period = current_period.saturating_sub(1);
			let reference = NotificationReference { period: previous_period, seq: 1 };
			let origin = notification_origin(44);

			assert_noop!(
				Resources::set_notification_statement_account_for_sequence(
					origin,
					reference,
					id_to_account(101),
				),
				Error::<Test>::InvalidNotificationPeriod
			);
		});
	}

	#[test]
	fn notification_registration_rejects_older_period_within_statement_store_grace_window() {
		new_test_ext().execute_with(|| {
			set_time_sec(2 * SECONDS_PER_DAY + 100);

			let reference = NotificationReference { period: 0, seq: 1 };
			assert_noop!(
				Resources::set_notification_statement_account_for_sequence(
					notification_origin(45),
					reference,
					id_to_account(102),
				),
				Error::<Test>::InvalidNotificationPeriod
			);
		});
	}

	#[test]
	fn notification_registration_uses_period_context_and_sets_allowance() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 10);

			let now = TestClock::now().as_secs();
			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 3,
			};
			let alias = id_to_alias(77);
			let origin = notification_origin(77);
			let stmt_account = id_to_account(99);
			let pre_allowance = get_allowance(&stmt_account);

			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				origin,
				reference,
				stmt_account.clone(),
			));

			let registration = NotificationRegistrationByAlias::<Test>::get(alias)
				.expect("notification registration should exist");
			assert_eq!(registration.account_id, stmt_account);
			assert_eq!(registration.reference, reference);
			assert_eq!(NotificationAliasByAccount::<Test>::get(id_to_account(99)), Some(alias));

			let expected_allowance =
				pre_allowance.saturating_add(<Test as Config>::NotificationAllowance::get());
			assert_eq!(get_allowance(id_to_account(99)), expected_allowance);
		});
	}

	#[test]
	fn notification_cleanup_authorize_rejects_external_source() {
		new_test_ext().execute_with(|| {
			let reference = NotificationReference { period: 0u32, seq: 2 };
			let stmt_account = id_to_account(102);
			set_time_sec(100);
			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				notification_origin(55),
				reference,
				stmt_account.clone(),
			));

			set_time_sec(
				Resources::notification_expiration_time(reference.period).saturating_add(1),
			);
			let call = crate::Call::<Test>::clear_expired_notification_sequence {
				account: stmt_account,
				seq: reference.seq,
			};

			let result = call.authorize(TransactionSource::External);
			assert_eq!(result, Some(Err(InvalidTransaction::BadSigner.into())));
		});
	}

	#[test]
	fn notification_cleanup_authorize_returns_custom_invalidity_before_expiry() {
		new_test_ext().execute_with(|| {
			let previous_period = 0u32;
			let reference = NotificationReference { period: previous_period, seq: 2 };
			let stmt_account = id_to_account(102);
			set_time_sec(100);
			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				notification_origin(55),
				reference,
				stmt_account.clone(),
			));

			set_time_sec(Resources::notification_expiration_time(previous_period));
			let call = crate::Call::<Test>::clear_expired_notification_sequence {
				account: stmt_account,
				seq: reference.seq,
			};
			let result = call.authorize(TransactionSource::InBlock);

			assert_eq!(
				result,
				Some(Err(InvalidTransaction::Custom(
					crate::extension::CustomValidity::InvalidExpiredNotificationCleanup as u8
				)
				.into()))
			);
		});
	}

	#[test]
	fn offchain_worker_clears_expired_notification_registrations() {
		new_test_ext().execute_with(|| {
			let reference = NotificationReference { period: 0, seq: 3 };
			let alias = id_to_alias(56);
			let stmt_account = id_to_account(103);
			set_time_sec(100);
			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				notification_origin(56),
				reference,
				stmt_account.clone(),
			));

			assert_eq!(NotificationAliasByAccount::<Test>::get(&stmt_account), Some(alias));
			assert!(NotificationRegistrationByAlias::<Test>::contains_key(alias));

			set_time_sec(
				Resources::notification_expiration_time(reference.period).saturating_add(1),
			);
			advance_to_block(2);

			assert_eq!(NotificationAliasByAccount::<Test>::get(&stmt_account), None);
			assert!(!NotificationRegistrationByAlias::<Test>::contains_key(alias));
			assert_eq!(get_allowance(&stmt_account), StatementAllowance::default());
			System::assert_has_event(
				Event::<Test>::NotificationStmtUsageRemoved { account: id_to_account(103) }.into(),
			);
		});
	}

	#[test]
	fn notification_period_math_uses_full_u64_timestamp() {
		new_test_ext().execute_with(|| {
			let period_duration = u64::from(<Test as Config>::NotificationPeriodDuration::get());
			let now = u64::from(u32::MAX).saturating_add(period_duration);
			let expected = (now / period_duration) as u32;

			assert_eq!(Resources::notification_period_from_timestamp(now), expected);
		});
	}

	#[test]
	fn notification_context_uses_allocated_people_raw_suffix() {
		new_test_ext().execute_with(|| {
			let reference = NotificationReference { period: 0x0102_0304, seq: 0xAB };

			assert_eq!(
				Resources::notification_context(reference),
				build_product_context(
					personhood::PRODUCT_NAME,
					&<Test as Config>::Suffix::get(),
					personhood::resources_notification(reference.period, reference.seq),
				),
			);
		});
	}

	#[test]
	fn notification_registration_rejects_sequence_above_max() {
		new_test_ext().execute_with(|| {
			let now = 100u64;
			set_time_sec(now);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: <Test as Config>::NotificationSlotsPerPeriod::get() + 1,
			};
			let origin = notification_origin(7);

			assert_noop!(
				Resources::set_notification_statement_account_for_sequence(
					origin,
					reference,
					id_to_account(50),
				),
				Error::<Test>::InvalidNotificationSequence
			);
		});
	}

	#[test]
	fn notification_registration_rejects_signed_origin() {
		new_test_ext().execute_with(|| {
			let now = 321u64;
			set_time_sec(now);
			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 0,
			};

			assert_noop!(
				Resources::set_notification_statement_account_for_sequence(
					RuntimeOrigin::signed(id_to_account(7)),
					reference,
					id_to_account(70),
				),
				sp_runtime::DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn notification_registration_rejects_duplicate_alias() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 1,
			};
			let origin = notification_origin(7);

			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				origin.clone(),
				reference,
				id_to_account(50),
			));
			assert_noop!(
				Resources::set_notification_statement_account_for_sequence(
					origin,
					reference,
					id_to_account(51),
				),
				Error::<Test>::NotificationRegistrationAlreadyExists
			);
		});
	}

	#[test]
	fn notification_registration_invalid_period_returns_custom_invalidity() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now).saturating_add(10),
				seq: 1,
			};
			let context = Resources::notification_context(reference);

			let secret = MockCrypto::new_secret([1u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			let commitment = MockCrypto::open((), &member, core::iter::once(member))
				.expect("commitment should open");
			// The proof message is intentionally fake — this test relies on the extension
			// rejecting the invalid period before it reaches proof verification.
			let msg = [0u8; 32];
			let (proof, _) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationWithProof(proof, 0, 0),
			));
			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(99),
				},
			);

			let result = tx_ext.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				sp_runtime::transaction_validity::TransactionSource::External,
				0,
			);

			assert!(matches!(
				result,
				Err(sp_runtime::transaction_validity::TransactionValidityError::Invalid(
					sp_runtime::transaction_validity::InvalidTransaction::Custom(code),
				)) if code == crate::extension::CustomValidity::InvalidNotificationPeriod as u8
			));
		});
	}

	#[test]
	fn notification_registration_invalid_sequence_returns_custom_invalidity() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: <Test as Config>::NotificationSlotsPerPeriod::get() + 1,
			};
			let context = Resources::notification_context(reference);

			let secret = MockCrypto::new_secret([2u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			let commitment = MockCrypto::open((), &member, core::iter::once(member))
				.expect("commitment should open");
			let msg = [0u8; 32];
			let (proof, _) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationWithProof(proof, 0, 0),
			));
			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(100),
				},
			);

			let result = tx_ext.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				sp_runtime::transaction_validity::TransactionSource::External,
				0,
			);

			assert!(matches!(
				result,
				Err(sp_runtime::transaction_validity::TransactionValidityError::Invalid(
					sp_runtime::transaction_validity::InvalidTransaction::Custom(code),
				)) if code == crate::extension::CustomValidity::InvalidNotificationSequence as u8
			));
		});
	}

	#[test]
	fn notification_registration_rejects_occupied_account_before_dispatch() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			let stmt_account = id_to_account(79);
			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 2,
			};

			let first_origin = notification_origin(41);
			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				first_origin,
				reference,
				stmt_account.clone(),
			));

			// Match the collection-aware extension behavior for alias/account registration
			// conflicts.
			assert_eq!(
				Resources::validate_notification_registration(id_to_alias(42), &stmt_account)
					.map_err(|_| {
						crate::extension::CustomValidity::NotificationRegistrationConflict
					}),
				Err(crate::extension::CustomValidity::NotificationRegistrationConflict),
			);
		});
	}

	#[test]
	fn notification_registration_replay_is_rejected_before_dispatch() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([21u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(People::force_recognize_personhood(RuntimeOrigin::root(), vec![member]));
			advance_to_block(3);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 1,
			};
			let context = Resources::notification_context(reference);
			let stmt_account = id_to_account(78);
			let extension_version = 0u8;

			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: stmt_account.clone(),
				},
			);

			let msg = sp_runtime::traits::TxBaseImplication((extension_version, &call))
				.using_encoded(sp_io::hashing::blake2_256);
			let ring_members =
				Members::ring_members(indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let (proof, alias) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				RuntimeOrigin::from(OriginCaller::Resources(crate::Origin::NotificationAlias(
					alias
				))),
				reference,
				stmt_account.clone(),
			));

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationWithProof(proof, 0, 0),
			));
			let result = tx_ext.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				sp_runtime::transaction_validity::TransactionSource::External,
				extension_version,
			);

			assert!(matches!(
				result,
				Err(sp_runtime::transaction_validity::TransactionValidityError::Invalid(
					sp_runtime::transaction_validity::InvalidTransaction::Custom(code)
				)) if code
					== crate::extension::CustomValidity::NotificationRegistrationConflict as u8
			));
		});
	}

	#[test]
	fn notification_registration_uses_same_pool_tag_for_same_slot() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([22u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(People::force_recognize_personhood(RuntimeOrigin::root(), vec![member]));
			advance_to_block(3);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 4,
			};
			let context = Resources::notification_context(reference);
			let extension_version = 0u8;
			let ring_members =
				Members::ring_members(indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let first_call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(81),
				},
			);
			let second_call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(82),
				},
			);
			let first_msg = sp_runtime::traits::TxBaseImplication((extension_version, &first_call))
				.using_encoded(sp_io::hashing::blake2_256);
			let second_msg =
				sp_runtime::traits::TxBaseImplication((extension_version, &second_call))
					.using_encoded(sp_io::hashing::blake2_256);
			let (first_proof, _) =
				MockCrypto::create(commitment.clone(), &secret, &context, &first_msg)
					.expect("first proof should build");
			let (second_proof, _) = MockCrypto::create(commitment, &secret, &context, &second_msg)
				.expect("second proof should build");
			let first_tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationWithProof(first_proof, 0, 0),
			));
			let second_tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationWithProof(
					second_proof,
					0,
					0,
				),
			));

			let first_validity = first_tx_ext
				.validate_only(
					SystemOrigin::None.into(),
					&first_call,
					&first_call.get_dispatch_info(),
					0,
					sp_runtime::transaction_validity::TransactionSource::External,
					extension_version,
				)
				.expect("first notification registration should validate");
			let second_validity = second_tx_ext
				.validate_only(
					SystemOrigin::None.into(),
					&second_call,
					&second_call.get_dispatch_info(),
					0,
					sp_runtime::transaction_validity::TransactionSource::External,
					extension_version,
				)
				.expect("second notification registration should validate");

			assert_eq!(
				first_validity.0.provides, second_validity.0.provides,
				"same notification slot should dedupe in the tx pool even if account_id changes"
			);
		});
	}

	#[test]
	fn notification_dispatchable_with_alias_origin_succeeds() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let now = 123u64;
			set_time_sec(now);

			let stmt_account = id_to_account(200);
			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 1,
			};
			let origin = notification_origin(90);

			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				origin,
				reference,
				stmt_account.clone(),
			));

			let alias = id_to_alias(90);
			assert_eq!(NotificationAliasByAccount::<Test>::get(&stmt_account), Some(alias));
			assert!(NotificationRegistrationByAlias::<Test>::contains_key(alias));

			let notification_allowance = <Test as Config>::NotificationAllowance::get();
			assert_eq!(get_allowance(&stmt_account), notification_allowance);

			System::assert_has_event(
				Event::<Test>::NotificationStmtUsageSet {
					alias,
					period: reference.period,
					seq: reference.seq,
					account: id_to_account(200),
				}
				.into(),
			);
		});
	}

	#[test]
	fn collection_based_lite_notification_rejects_seq_above_lite_limit() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			let seq = <Test as Config>::LiteNotificationSlotsPerPeriod::get() + 1;
			// Ensure this seq is within the full-people limit, proving the rejection
			// is specific to the lite path.
			assert!(seq <= <Test as Config>::NotificationSlotsPerPeriod::get());

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq,
			};
			let context = Resources::notification_context(reference);

			let secret = MockCrypto::new_secret([30u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			let commitment = MockCrypto::open((), &member, core::iter::once(member))
				.expect("commitment should open");
			let msg = [0u8; 32];
			let (proof, _) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationForCollection(
					proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));
			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(201),
				},
			);

			let result = tx_ext.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				sp_runtime::transaction_validity::TransactionSource::External,
				0,
			);

			assert!(matches!(
				result,
				Err(sp_runtime::transaction_validity::TransactionValidityError::Invalid(
					sp_runtime::transaction_validity::InvalidTransaction::Custom(code),
				)) if code == crate::extension::CustomValidity::InvalidNotificationSequence as u8
			));
		});
	}

	#[test]
	fn collection_based_lite_notification_accepts_seq_at_lite_limit() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			let seq = <Test as Config>::LiteNotificationSlotsPerPeriod::get();
			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq,
			};
			let context = Resources::notification_context(reference);

			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([30u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(Members::add_members(
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				vec![member],
			));
			advance_to_block(3);

			let extension_version = 0u8;
			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(201),
				},
			);
			let msg = sp_runtime::traits::TxBaseImplication((extension_version, &call))
				.using_encoded(sp_io::hashing::blake2_256);
			let ring_members =
				Members::ring_members(indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let (proof, _) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationForCollection(
					proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));

			assert!(
				tx_ext
					.validate_only(
						SystemOrigin::None.into(),
						&call,
						&call.get_dispatch_info(),
						0,
						sp_runtime::transaction_validity::TransactionSource::External,
						extension_version,
					)
					.is_ok(),
				"lite collection should accept the boundary seq"
			);
		});
	}

	#[test]
	fn collection_based_people_variant_accepts_seq_above_lite_limit() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			// Use a seq that is above the lite limit but within the full-people limit.
			let seq = <Test as Config>::LiteNotificationSlotsPerPeriod::get() + 1;
			assert!(seq <= <Test as Config>::NotificationSlotsPerPeriod::get());

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq,
			};
			let context = Resources::notification_context(reference);

			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([31u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(People::force_recognize_personhood(RuntimeOrigin::root(), vec![member]));
			advance_to_block(3);

			let ring_members =
				Members::ring_members(indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let extension_version = 0u8;
			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(202),
				},
			);
			let msg = sp_runtime::traits::TxBaseImplication((extension_version, &call))
				.using_encoded(sp_io::hashing::blake2_256);
			let (proof, _) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationForCollection(
					proof,
					0,
					0,
					crate::types::MembershipCollection::People,
				),
			));

			let result = tx_ext.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				sp_runtime::transaction_validity::TransactionSource::External,
				extension_version,
			);

			assert!(result.is_ok(), "people collection should accept seq above lite limit");
		});
	}

	#[test]
	fn collection_based_notification_shared_storage_coexistence_via_extension() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let now = 123u64;
			set_time_sec(now);

			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let people_secret = MockCrypto::new_secret([33u8; 32]);
			let people_member = MockCrypto::member_from_secret(&people_secret);
			assert_ok!(People::force_recognize_personhood(
				RuntimeOrigin::root(),
				vec![people_member]
			));

			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let lite_secret = MockCrypto::new_secret([34u8; 32]);
			let lite_member = MockCrypto::member_from_secret(&lite_secret);
			assert_ok!(Members::add_members(
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				vec![lite_member],
			));
			advance_to_block(3);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 1,
			};
			let context = Resources::notification_context(reference);
			let extension_version = 0u8;

			let people_account = id_to_account(300);
			let people_call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: people_account.clone(),
				},
			);
			let people_msg =
				sp_runtime::traits::TxBaseImplication((extension_version, &people_call))
					.using_encoded(sp_io::hashing::blake2_256);
			let people_ring_members =
				Members::ring_members(indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER, 0);
			let people_commitment =
				MockCrypto::open((), &people_member, people_ring_members.into_iter())
					.expect("people commitment should open");
			let (people_proof, people_alias) =
				MockCrypto::create(people_commitment, &people_secret, &context, &people_msg)
					.expect("people proof should build");
			let people_tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationForCollection(
					people_proof,
					0,
					0,
					crate::types::MembershipCollection::People,
				),
			));
			assert_ok!(people_tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				people_call,
				&RuntimeCall::Resources(
					crate::Call::set_notification_statement_account_for_sequence {
						reference,
						account_id: people_account.clone(),
					},
				)
				.get_dispatch_info(),
				0,
				extension_version,
			));

			let lite_account = id_to_account(301);
			let lite_call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: lite_account.clone(),
				},
			);
			let lite_msg = sp_runtime::traits::TxBaseImplication((extension_version, &lite_call))
				.using_encoded(sp_io::hashing::blake2_256);
			let lite_ring_members =
				Members::ring_members(indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER, 0);
			let lite_commitment = MockCrypto::open((), &lite_member, lite_ring_members.into_iter())
				.expect("lite commitment should open");
			let (lite_proof, lite_alias) =
				MockCrypto::create(lite_commitment, &lite_secret, &context, &lite_msg)
					.expect("lite proof should build");
			let lite_tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationForCollection(
					lite_proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));
			assert_ok!(lite_tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				lite_call,
				&RuntimeCall::Resources(
					crate::Call::set_notification_statement_account_for_sequence {
						reference,
						account_id: lite_account.clone(),
					},
				)
				.get_dispatch_info(),
				0,
				extension_version,
			));

			assert_eq!(
				NotificationAliasByAccount::<Test>::get(&people_account),
				Some(people_alias)
			);
			assert_eq!(NotificationAliasByAccount::<Test>::get(&lite_account), Some(lite_alias));
			assert!(NotificationRegistrationByAlias::<Test>::contains_key(people_alias));
			assert!(NotificationRegistrationByAlias::<Test>::contains_key(lite_alias));
		});
	}

	#[test]
	fn collection_based_lite_notification_end_to_end_via_extension() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let now = 123u64;
			set_time_sec(now);

			// Set up a lite-people collection and add a member.
			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([40u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(Members::add_members(
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				vec![member],
			));
			advance_to_block(3);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 1,
			};
			let context = Resources::notification_context(reference);
			let extension_version = 0u8;
			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(400),
				},
			);
			let msg = sp_runtime::traits::TxBaseImplication((extension_version, &call))
				.using_encoded(sp_io::hashing::blake2_256);
			let ring_members =
				Members::ring_members(indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let (proof, alias) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationForCollection(
					proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));

			assert_ok!(tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				call,
				&RuntimeCall::Resources(
					crate::Call::set_notification_statement_account_for_sequence {
						reference,
						account_id: id_to_account(400),
					},
				)
				.get_dispatch_info(),
				0,
				extension_version,
			));

			assert_eq!(NotificationAliasByAccount::<Test>::get(id_to_account(400)), Some(alias));
			assert!(NotificationRegistrationByAlias::<Test>::contains_key(alias));
			assert_eq!(
				get_allowance(id_to_account(400)),
				<Test as Config>::NotificationAllowance::get()
			);
		});
	}

	#[test]
	fn collection_based_wrong_collection_proof_rejected() {
		new_test_ext().execute_with(|| {
			let now = 123u64;
			set_time_sec(now);

			// Set up a people collection (full persons) with a member.
			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([41u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(People::force_recognize_personhood(RuntimeOrigin::root(), vec![member]));
			advance_to_block(3);

			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 1,
			};
			let context = Resources::notification_context(reference);
			let extension_version = 0u8;
			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: id_to_account(401),
				},
			);
			let msg = sp_runtime::traits::TxBaseImplication((extension_version, &call))
				.using_encoded(sp_io::hashing::blake2_256);
			let ring_members =
				Members::ring_members(indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let (proof, _) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			// Submit with LitePeople collection, but the proof is from the People ring.
			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationForCollection(
					proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));

			let result = tx_ext.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				sp_runtime::transaction_validity::TransactionSource::External,
				extension_version,
			);

			assert!(
				matches!(
					result,
					Err(sp_runtime::transaction_validity::TransactionValidityError::Invalid(
						sp_runtime::transaction_validity::InvalidTransaction::BadProof
					))
				),
				"people proof submitted as LitePeople should be rejected"
			);
		});
	}

	#[test]
	fn collection_based_notification_cleanup_works_for_lite_registration_via_extension() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let now = 123u64;
			set_time_sec(now);

			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([42u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(Members::add_members(
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				vec![member],
			));
			advance_to_block(3);

			let stmt_account = id_to_account(310);
			let reference = NotificationReference {
				period: Resources::notification_period_from_timestamp(now),
				seq: 1,
			};
			let context = Resources::notification_context(reference);
			let extension_version = 0u8;
			let call = RuntimeCall::Resources(
				crate::Call::set_notification_statement_account_for_sequence {
					reference,
					account_id: stmt_account.clone(),
				},
			);
			let msg = sp_runtime::traits::TxBaseImplication((extension_version, &call))
				.using_encoded(sp_io::hashing::blake2_256);
			let ring_members =
				Members::ring_members(indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let (proof, alias) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");
			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterNotificationForCollection(
					proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));

			assert_ok!(tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				call,
				&RuntimeCall::Resources(
					crate::Call::set_notification_statement_account_for_sequence {
						reference,
						account_id: stmt_account.clone(),
					},
				)
				.get_dispatch_info(),
				0,
				extension_version,
			));

			assert!(NotificationRegistrationByAlias::<Test>::contains_key(alias));

			// Advance past expiration.
			set_time_sec(
				Resources::notification_expiration_time(reference.period).saturating_add(1),
			);
			assert_ok!(Resources::clear_expired_notification_sequence(
				frame_system::RawOrigin::Authorized.into(),
				stmt_account.clone(),
				reference.seq,
			));

			// Cleanup should have removed the registration.
			assert_eq!(NotificationAliasByAccount::<Test>::get(&stmt_account), None);
			assert!(!NotificationRegistrationByAlias::<Test>::contains_key(alias));
			assert_eq!(get_allowance(&stmt_account), StatementAllowance::default());
			System::assert_has_event(
				Event::<Test>::NotificationStmtUsageRemoved { account: id_to_account(310) }.into(),
			);
		});
	}

	#[test]
	fn cleanup_revokes_the_recorded_allowance_after_an_allowance_change() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::notification_period_from_timestamp(TestClock::now().as_secs());
			let reference = NotificationReference { period, seq: 0 };
			let account = id_to_account(330);
			let base = StatementAllowance { max_size: 10_000, max_count: 100 };
			increase_allowance_by(&account, base.clone());
			let granted = <Test as Config>::NotificationAllowance::get();

			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				notification_origin(33),
				reference,
				account.clone(),
			));
			assert_eq!(get_allowance(&account), base.clone().saturating_add(granted.clone()));
			let registration = NotificationRegistrationByAlias::<Test>::get(id_to_alias(33))
				.expect("registration should exist");
			assert_eq!(StatementAllowance::from(registration.allowance), granted);

			let raised =
				granted.saturating_add(StatementAllowance { max_size: 4096, max_count: 3 });
			NotificationAllowance::set(&raised);

			set_time_sec(Resources::notification_expiration_time(period).saturating_add(1));
			assert_ok!(Resources::clear_expired_notification_sequence(
				SystemOrigin::Authorized.into(),
				account.clone(),
				reference.seq,
			));

			assert_eq!(get_allowance(&account), base);
		});
	}

	#[test]
	fn cleanup_rejects_an_account_whose_registration_is_missing() {
		new_test_ext().execute_with(|| {
			let account = id_to_account(340);
			NotificationAliasByAccount::<Test>::insert(&account, id_to_alias(34));

			let refused = Resources::clear_expired_notification_sequence(
				SystemOrigin::Authorized.into(),
				account.clone(),
				0,
			)
			.expect_err("the cleanup is refused");

			assert_eq!(refused.error, Error::<Test>::InvalidNotificationSequence.into());
			assert_eq!(refused.post_info.pays_fee, Pays::Yes);
			assert_eq!(NotificationAliasByAccount::<Test>::get(&account), Some(id_to_alias(34)));
		});
	}

	#[test]
	fn cleanup_keeps_the_other_grants_of_the_account() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let now = TestClock::now().as_secs();
			let account = id_to_account(350);
			let slot_period = Resources::stmt_store_period_from_timestamp(now);
			let slot_grant = <Test as Config>::AccountsApiAllowance::get();
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(35),
				slot_period,
				0,
				account.clone(),
			));
			let period = Resources::notification_period_from_timestamp(now);
			let reference = NotificationReference { period, seq: 0 };
			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				notification_origin(35),
				reference,
				account.clone(),
			));
			let raised = <Test as Config>::NotificationAllowance::get()
				.saturating_add(StatementAllowance { max_size: 4096, max_count: 3 });
			NotificationAllowance::set(&raised);

			set_time_sec(Resources::notification_expiration_time(period).saturating_add(1));
			assert_ok!(Resources::clear_expired_notification_sequence(
				SystemOrigin::Authorized.into(),
				account.clone(),
				reference.seq,
			));

			assert_eq!(get_allowance(&account), slot_grant);
		});
	}
}

mod long_term_storage {
	use super::*;
	use crate::types::MembershipCollection;
	use indiv_support::utils::BigEndianU32;

	#[test]
	fn claim_for_people_succeeds() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			let counter = 0u8;
			let target_account = id_to_account(99);
			let origin = lts_people_origin(7);

			assert_ok!(Resources::claim_long_term_storage(
				origin,
				period,
				counter,
				target_account.clone(),
			));

			assert!(SpentLongTermStorageAliases::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(7)
			));

			System::assert_has_event(
				Event::<Test>::LongTermStorageClaimed {
					alias: id_to_alias(7),
					period,
					counter,
					account: target_account,
					collection: MembershipCollection::People,
				}
				.into(),
			);
		});
	}

	#[test]
	fn claim_for_lite_people_succeeds() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			let counter = 0u8;
			let target_account = id_to_account(99);
			let origin = lts_lite_people_origin(7);

			assert_ok!(Resources::claim_long_term_storage(
				origin,
				period,
				counter,
				target_account.clone(),
			));

			assert!(SpentLongTermStorageAliases::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(7)
			));

			System::assert_has_event(
				Event::<Test>::LongTermStorageClaimed {
					alias: id_to_alias(7),
					period,
					counter,
					account: target_account,
					collection: MembershipCollection::LitePeople,
				}
				.into(),
			);
		});
	}

	#[test]
	fn double_claim_same_period_and_counter_rejected() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			let counter = 0u8;
			let target_account = id_to_account(99);

			// First claim succeeds.
			assert_ok!(Resources::claim_long_term_storage(
				lts_people_origin(7),
				period,
				counter,
				target_account.clone(),
			));

			// The alias is now marked as spent — the extension would reject a second claim.
			assert!(SpentLongTermStorageAliases::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(7)
			));
		});
	}

	#[test]
	fn different_counter_same_period_succeeds() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());

			// Alias for counter 0 is different from alias for counter 1 (different context),
			// so we use different alias_ids to simulate this.
			assert_ok!(Resources::claim_long_term_storage(
				lts_people_origin(7),
				period,
				0,
				id_to_account(99),
			));

			// Different alias (simulating a different counter producing a different alias).
			assert_ok!(Resources::claim_long_term_storage(
				lts_people_origin(8),
				period,
				1,
				id_to_account(99),
			));

			assert!(SpentLongTermStorageAliases::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(7)
			));
			assert!(SpentLongTermStorageAliases::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(8)
			));
		});
	}

	#[test]
	fn claim_in_new_period_succeeds_after_previous() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let period_3 =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			assert_ok!(Resources::claim_long_term_storage(
				lts_people_origin(7),
				period_3,
				0,
				id_to_account(99),
			));

			// Advance to next period.
			set_time_sec(4 * day_secs + 100);
			let period_4 =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			assert_ne!(period_3, period_4);

			// Same alias_id is fine in a different period because the real alias would be
			// different (different context due to different period). We simulate this with
			// a fresh origin.
			assert_ok!(Resources::claim_long_term_storage(
				lts_people_origin(7),
				period_4,
				0,
				id_to_account(99),
			));
		});
	}

	#[test]
	fn invalid_period_rejected() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let stale_period = 0u32;
			assert!(!Resources::is_accepted_long_term_storage_period(stale_period));
		});
	}

	#[test]
	fn previous_period_accepted_within_grace_window() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			let grace_secs: u64 = <Test as Config>::LongTermStorageGraceWindow::get() as u64;

			// Set time to just after period boundary but within grace.
			set_time_sec(4 * day_secs + grace_secs / 2);

			let previous_period = 3u32;
			assert!(Resources::is_accepted_long_term_storage_period(previous_period));
		});
	}

	#[test]
	fn cleanup_expired_period_authorize_succeeds() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;

			let period = 3u32;
			SpentLongTermStorageAliases::<Test>::insert(
				BigEndianU32::from(period),
				id_to_alias(1),
				(),
			);
			SpentLongTermStorageAliases::<Test>::insert(
				BigEndianU32::from(period),
				id_to_alias(2),
				(),
			);

			// Advance time past period end + grace window.
			let grace_secs: u64 = <Test as Config>::LongTermStorageGraceWindow::get() as u64;
			set_time_sec(4 * day_secs + grace_secs + 1);

			// Verify authorization succeeds.
			let call =
				crate::Call::<Test>::clear_expired_long_term_storage_aliases { period, limit: 100 };
			let result = call.authorize(TransactionSource::External);
			assert!(result.is_some());
			assert!(result.unwrap().is_ok());
		});
	}

	#[test]
	fn cleanup_authorize_fails_when_period_not_expired() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let current_period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());

			let call = crate::Call::<Test>::clear_expired_long_term_storage_aliases {
				period: current_period,
				limit: 100,
			};
			let result = call.authorize(TransactionSource::External);
			assert_eq!(
				result,
				Some(Err(InvalidTransaction::Custom(
					crate::extension::CustomValidity::LongTermStoragePeriodNotExpired as u8
				)
				.into()))
			);
		});
	}

	#[test]
	fn cleanup_current_period_fails() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let current_period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			assert!(Resources::validate_clear_long_term_storage_period(current_period).is_err());
		});
	}

	#[test]
	fn cleanup_recent_period_within_grace_fails() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			let grace_secs: u64 = <Test as Config>::LongTermStorageGraceWindow::get() as u64;

			// We're in period 4, within grace window of period 3's end.
			set_time_sec(4 * day_secs + grace_secs / 2);

			let previous_period = 3u32;
			assert!(Resources::validate_clear_long_term_storage_period(previous_period).is_err());
		});
	}

	#[test]
	fn context_construction_is_deterministic() {
		let ctx1 = Resources::long_term_storage_context(5, 3);
		let ctx2 = Resources::long_term_storage_context(5, 3);
		assert_eq!(ctx1, ctx2);

		// Different period produces different context.
		let ctx3 = Resources::long_term_storage_context(6, 3);
		assert_ne!(ctx1, ctx3);

		// Different counter produces different context.
		let ctx4 = Resources::long_term_storage_context(5, 4);
		assert_ne!(ctx1, ctx4);
	}

	#[test]
	fn bad_origin_rejected() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());

			// Using a notification origin should fail.
			assert_noop!(
				Resources::claim_long_term_storage(
					notification_origin(7),
					period,
					0,
					id_to_account(99),
				),
				sp_runtime::DispatchError::BadOrigin
			);

			// Using a signed origin should fail.
			assert_noop!(
				Resources::claim_long_term_storage(
					RuntimeOrigin::signed(id_to_account(1)),
					period,
					0,
					id_to_account(99),
				),
				sp_runtime::DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn claim_consumes_alias_on_allocation_failure() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			let counter = 0u8;
			let target_account = id_to_account(99);

			crate::mock::BULLETIN_STORAGE_SHOULD_FAIL.with(|f| f.set(true));

			assert_ok!(Resources::claim_long_term_storage(
				lts_people_origin(7),
				period,
				counter,
				target_account.clone(),
			));

			// Alias is still marked spent so the same proof cannot be re-submitted.
			assert!(SpentLongTermStorageAliases::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(7)
			));

			System::assert_has_event(
				Event::<Test>::LongTermStorageAllocationFailed {
					alias: id_to_alias(7),
					period,
					counter,
					account: target_account,
					collection: MembershipCollection::People,
				}
				.into(),
			);

			crate::mock::BULLETIN_STORAGE_SHOULD_FAIL.with(|f| f.set(false));
		});
	}

	#[test]
	fn cleanup_authorize_rejects_when_nothing_to_clear() {
		new_test_ext().execute_with(|| {
			let day_secs: u64 = 24 * 60 * 60;
			let grace_secs: u64 = <Test as Config>::LongTermStorageGraceWindow::get() as u64;

			// Advance past period end + grace so the period-expiry check passes.
			set_time_sec(4 * day_secs + grace_secs + 1);

			// No entries inserted for the expired period.
			let period = 3u32;
			let call =
				crate::Call::<Test>::clear_expired_long_term_storage_aliases { period, limit: 100 };
			let result = call.authorize(TransactionSource::External);
			assert_eq!(
				result,
				Some(Err(InvalidTransaction::Custom(
					crate::extension::CustomValidity::NothingToClearForLongTermStoragePeriod as u8
				)
				.into()))
			);
		});
	}

	#[test]
	fn offchain_worker_submits_cleanup_for_stale_period() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let day_secs: u64 = 24 * 60 * 60;
			set_time_sec(3 * day_secs + 100);

			let period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			let counter = 0u8;
			let target_account = id_to_account(99);

			assert_ok!(Resources::claim_long_term_storage(
				lts_people_origin(7),
				period,
				counter,
				target_account.clone(),
			));

			// Run the OCW while the entry is still in its current period — it should NOT
			// submit a cleanup tx because nothing is yet clearable.
			advance_to_block(2);
			assert!(SpentLongTermStorageAliases::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(7),
			));

			// Advance past period end + grace so the OCW triggers cleanup.
			let grace_secs: u64 = <Test as Config>::LongTermStorageGraceWindow::get() as u64;
			let period_duration: u64 =
				<Test as Config>::LongTermStoragePeriodDuration::get() as u64;
			set_time_sec((period as u64 + 1) * period_duration + grace_secs + 1);
			advance_to_block(3);

			// The OCW should have submitted a cleanup tx that drained the period.
			assert!(SpentLongTermStorageAliases::<Test>::iter_key_prefix(BigEndianU32::from(
				period
			))
			.next()
			.is_none(),);
			let cleared_emitted = System::events().into_iter().any(|record| {
				matches!(
					record.event,
					RuntimeEvent::Resources(Event::LongTermStorageAliasesCleared { period: p, .. })
						if p == period
				)
			});
			assert!(
				cleared_emitted,
				"expected a LongTermStorageAliasesCleared event for the period"
			);
		});
	}
}

mod stmt_store_allowance {
	use super::*;
	use indiv_support::utils::BigEndianU32;

	#[test]
	fn claim_succeeds_and_grants_allowance() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			set_time_sec(SECONDS_PER_DAY + 100);

			let now = TestClock::now().as_secs();
			let period = Resources::stmt_store_period_from_timestamp(now);
			let seq = 0u32;
			let alias = id_to_alias(50);
			let origin = stmt_store_slot_origin(50);
			let target = id_to_account(500);

			let accounts_allowance = <Test as Config>::AccountsApiAllowance::get();

			assert_eq!(get_allowance(&target), StatementAllowance::default());

			assert_ok!(
				Resources::set_statement_store_account(origin, period, seq, target.clone(),)
			);

			assert_eq!(get_allowance(&target), accounts_allowance);
			let entry = StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), alias)
				.expect("allowance entry should exist");
			assert_eq!(entry.account_id, target);
			assert_eq!(entry.seq, seq);
			assert_eq!(
				StmtStoreAllowanceByAccount::<Test>::get(
					&target,
					(BigEndianU32::from(period), seq, alias),
				),
				Some(()),
			);

			System::assert_has_event(
				Event::<Test>::StmtStoreAllowanceSet { alias, period, seq, account: target }.into(),
			);
		});
	}

	#[test]
	fn extension_rejects_a_claim_of_an_occupied_slot() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);

			let now = TestClock::now().as_secs();
			let period = Resources::stmt_store_period_from_timestamp(now);

			// Set up a lite-people ring with one member.
			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([51u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(Members::add_members(
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				vec![member],
			));
			advance_to_block(3);
			set_time_sec(SECONDS_PER_DAY + 100);

			let context = Resources::stmt_store_slot_context(period, 0);
			let extension_version = 0u8;

			// First claim: dispatch through the extension.
			let first_call = RuntimeCall::Resources(crate::Call::set_statement_store_account {
				period,
				seq: 0,
				target_account: id_to_account(501),
			});
			let first_msg = sp_runtime::traits::TxBaseImplication((extension_version, &first_call))
				.using_encoded(sp_io::hashing::blake2_256);
			let ring_members =
				Members::ring_members(indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let (first_proof, _) =
				MockCrypto::create(commitment.clone(), &secret, &context, &first_msg)
					.expect("first proof should build");
			let first_tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterStatementStoreAllowance(
					first_proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));
			assert_ok!(first_tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				first_call.clone(),
				&first_call.get_dispatch_info(),
				0,
				extension_version,
			));

			// A later second proof for the same slot is refused.
			advance_time_sec(1000);
			let second_call = RuntimeCall::Resources(crate::Call::set_statement_store_account {
				period,
				seq: 0,
				target_account: id_to_account(502),
			});
			let second_msg =
				sp_runtime::traits::TxBaseImplication((extension_version, &second_call))
					.using_encoded(sp_io::hashing::blake2_256);
			let (second_proof, _) = MockCrypto::create(commitment, &secret, &context, &second_msg)
				.expect("second proof should build");
			let second_tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterStatementStoreAllowance(
					second_proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));

			let result = second_tx_ext.validate_only(
				SystemOrigin::None.into(),
				&second_call,
				&second_call.get_dispatch_info(),
				0,
				TransactionSource::External,
				extension_version,
			);

			assert_eq!(
				result.map(|_| ()),
				Err(crate::extension::CustomValidity::StmtStoreSlotAlreadyClaimed.into())
			);
		});
	}

	/// Claims slot `0` of the current period for `holder` under alias `alias_id` and returns
	/// the period and the alias.
	fn claim_slot_for(alias_id: u64, holder: AccountId32) -> (u32, Alias) {
		set_time_sec(SECONDS_PER_DAY + 100);
		let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
		assert_ok!(Resources::set_statement_store_account(
			stmt_store_slot_origin(alias_id),
			period,
			0,
			holder,
		));
		(period, id_to_alias(alias_id))
	}

	fn replace_call(
		period: u32,
		alias: Alias,
		new_account: AccountId32,
		since: u64,
	) -> RuntimeCall {
		RuntimeCall::Resources(crate::Call::replace_statement_store_account {
			period,
			alias,
			new_account,
			since,
		})
	}

	/// The timestamp recorded in the slot entry of `alias` in `period`.
	fn entry_since(period: u32, alias: Alias) -> u64 {
		StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), alias)
			.expect("slot is claimed")
			.since
	}

	/// The extension carrying `signer`'s signature for the call that moves the slot of `alias` in
	/// `period` to `new_account` with the witness `since`. The signed bytes are the blake2 hash of
	/// the call's base implication at extension version 0.
	fn signed_replacement(
		signer: AccountId32,
		period: u32,
		alias: Alias,
		new_account: &AccountId32,
		since: u64,
	) -> crate::extension::AsResources<Test> {
		let call = replace_call(period, alias, new_account.clone(), since);
		let msg = sp_runtime::traits::TxBaseImplication((0u8, &call))
			.using_encoded(sp_io::hashing::blake2_256);
		crate::extension::AsResources::<Test>::new(Some(
			crate::extension::AsResourcesInfo::ReplaceStatementStoreAccount(account_signature(
				signer, &msg,
			)),
		))
	}

	fn validate_resources_ext(
		tx_ext: &crate::extension::AsResources<Test>,
		call: &RuntimeCall,
	) -> Result<
		sp_runtime::transaction_validity::ValidTransaction,
		sp_runtime::transaction_validity::TransactionValidityError,
	> {
		tx_ext
			.validate_only(
				SystemOrigin::None.into(),
				call,
				&call.get_dispatch_info(),
				0,
				TransactionSource::External,
				0,
			)
			.map(|(validity, _, _)| validity)
	}

	fn next_second() {
		advance_time_sec(1);
	}

	#[test]
	fn extension_accepts_a_signed_replacement_in_a_later_second() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let holder = id_to_account(550);
			let new_account = id_to_account(551);
			let (period, alias) = claim_slot_for(55, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, new_account.clone(), since);
			let tx_ext = signed_replacement(holder.clone(), period, alias, &new_account, since);
			assert_ok!(tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				call.clone(),
				&call.get_dispatch_info(),
				0,
				0,
			));

			let accounts_allowance = <Test as Config>::AccountsApiAllowance::get();
			assert_eq!(get_allowance(&holder), StatementAllowance::default());
			assert_eq!(get_allowance(&new_account), accounts_allowance);
			let entry =
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), alias).unwrap();
			assert_eq!(entry.account_id, new_account);
			assert_eq!(entry.seq, 0);
			assert_eq!(entry.since, TestClock::now().as_secs());
			System::assert_has_event(
				Event::<Test>::StmtStoreAccountReplaced {
					alias,
					period,
					seq: 0,
					previous_account: holder,
					new_account,
				}
				.into(),
			);
		});
	}

	#[test]
	fn signed_replacement_shares_the_pool_tag_of_the_proof_claim() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			assert_ok!(Members::create_collection(
				0,
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				1,
				indiv_pallet_members::RingMode::Flexible,
				indiv_support::traits::RingExponent::R2e9,
				None,
			));
			let secret = MockCrypto::new_secret([56u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			assert_ok!(Members::add_members(
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
				vec![member],
			));
			advance_to_block(3);
			set_time_sec(SECONDS_PER_DAY + 100);
			let holder = id_to_account(560);
			let new_account = id_to_account(561);

			// The proof claim's validity, then its dispatch.
			let claim_call = RuntimeCall::Resources(crate::Call::set_statement_store_account {
				period,
				seq: 0,
				target_account: holder.clone(),
			});
			let claim_msg = sp_runtime::traits::TxBaseImplication((0u8, &claim_call))
				.using_encoded(sp_io::hashing::blake2_256);
			let ring_members =
				Members::ring_members(indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER, 0);
			let commitment = MockCrypto::open((), &member, ring_members.into_iter())
				.expect("commitment should open");
			let context = Resources::stmt_store_slot_context(period, 0);
			let (proof, alias) = MockCrypto::create(commitment, &secret, &context, &claim_msg)
				.expect("proof should build");
			let claim_tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterStatementStoreAllowance(
					proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));
			let claim_validity =
				validate_resources_ext(&claim_tx_ext, &claim_call).expect("claim is valid");
			assert_ok!(claim_tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				claim_call.clone(),
				&claim_call.get_dispatch_info(),
				0,
				0,
			));
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, new_account.clone(), since);
			let tx_ext = signed_replacement(holder, period, alias, &new_account, since);
			let validity = validate_resources_ext(&tx_ext, &call).expect("replacement is valid");
			assert_eq!(validity.provides, claim_validity.provides);
			assert_eq!(validity.priority, claim_validity.priority);
		});
	}

	#[test]
	fn extension_rejects_a_signed_replacement_in_the_same_second() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(570);
			let new_account = id_to_account(571);
			let (period, alias) = claim_slot_for(57, holder.clone());
			let since = TestClock::now().as_secs();

			let call = replace_call(period, alias, new_account.clone(), since);
			let tx_ext = signed_replacement(holder, period, alias, &new_account, since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementTooEarly.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signed_replacement_by_another_account() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(580);
			let new_account = id_to_account(581);
			let (period, alias) = claim_slot_for(58, holder);
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, new_account.clone(), since);
			let tx_ext = signed_replacement(id_to_account(582), period, alias, &new_account, since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementBadSignature.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signature_over_another_replacement() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(590);
			let new_account = id_to_account(591);
			let (period, alias) = claim_slot_for(59, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			// The signature names a different account than the call.
			let call = replace_call(period, alias, new_account, since);
			let tx_ext = signed_replacement(holder, period, alias, &id_to_account(592), since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementBadSignature.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signature_over_another_slot_or_period() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(650);
			let new_account = id_to_account(651);
			let (period, alias) = claim_slot_for(65, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();
			let call = replace_call(period, alias, new_account.clone(), since);

			// The holder signed for another alias.
			let tx_ext =
				signed_replacement(holder.clone(), period, id_to_alias(66), &new_account, since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementBadSignature.into())
			);

			// The holder signed for another period.
			let tx_ext = signed_replacement(holder, period + 1, alias, &new_account, since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementBadSignature.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signed_replacement_for_a_future_period() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(670);
			let new_account = id_to_account(671);
			let (period, alias) = claim_slot_for(67, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period + 1, alias, new_account.clone(), since);
			let tx_ext = signed_replacement(holder, period + 1, alias, &new_account, since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::InvalidStmtStorePeriod.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_register_person_signature_as_a_replacement() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(710);
			let new_account = id_to_account(711);
			let (period, alias) = claim_slot_for(71, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, new_account, since);
			let payload =
				Resources::account_signing_payload(&Resources::register_person_message(&alias));
			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::ReplaceStatementStoreAccount(account_signature(
					holder, &payload,
				)),
			));
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementBadSignature.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_replacement_signature_over_another_implication() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(730);
			let new_account = id_to_account(731);
			let (period, alias) = claim_slot_for(73, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, new_account.clone(), since);
			let msg = sp_runtime::traits::TxBaseImplication((1u8, &call))
				.using_encoded(sp_io::hashing::blake2_256);
			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::ReplaceStatementStoreAccount(account_signature(
					holder, &msg,
				)),
			));
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementBadSignature.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_replacement_with_a_stale_since_witness() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(740);
			let new_account = id_to_account(741);
			let (period, alias) = claim_slot_for(74, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, new_account.clone(), since - 1);
			let tx_ext = signed_replacement(holder, period, alias, &new_account, since - 1);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementSinceMismatch.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_replayed_replacement_signature() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(600);
			let other = id_to_account(601);
			let (period, alias) = claim_slot_for(60, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			// The holder moves the slot to `other`, then `other` moves it back.
			let call = replace_call(period, alias, other.clone(), since);
			let tx_ext = signed_replacement(holder.clone(), period, alias, &other, since);
			assert_ok!(tx_ext.clone().dispatch_transaction(
				SystemOrigin::None.into(),
				call.clone(),
				&call.get_dispatch_info(),
				0,
				0,
			));
			next_second();
			let back_since =
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), alias)
					.unwrap()
					.since;
			let back_call = replace_call(period, alias, holder.clone(), back_since);
			let back_tx_ext = signed_replacement(other, period, alias, &holder, back_since);
			assert_ok!(back_tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				back_call.clone(),
				&back_call.get_dispatch_info(),
				0,
				0,
			));
			next_second();

			// The holder's first call carries a timestamp the entry no longer has.
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementSinceMismatch.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signed_replacement_to_the_same_account() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(700);
			let (period, alias) = claim_slot_for(70, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, holder.clone(), since);
			let tx_ext = signed_replacement(holder.clone(), period, alias, &holder, since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreReplacementSameAccount.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signed_replacement_without_an_entry() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let alias = id_to_alias(61);
			let new_account = id_to_account(611);

			let call = replace_call(period, alias, new_account.clone(), 0);
			let tx_ext = signed_replacement(id_to_account(610), period, alias, &new_account, 0);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::StmtStoreEntryNotFound.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signed_replacement_for_a_previous_period() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(620);
			let new_account = id_to_account(621);
			let (period, alias) = claim_slot_for(62, holder.clone());
			let since = TestClock::now().as_secs();
			advance_time_sec(SECONDS_PER_DAY);

			let call = replace_call(period, alias, new_account.clone(), since);
			let tx_ext = signed_replacement(holder, period, alias, &new_account, since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(crate::extension::CustomValidity::InvalidStmtStorePeriod.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signed_replacement_of_another_call() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(630);
			let new_account = id_to_account(631);
			let (period, alias) = claim_slot_for(63, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = RuntimeCall::Resources(crate::Call::set_statement_store_account {
				period,
				seq: 0,
				target_account: new_account.clone(),
			});
			let tx_ext = signed_replacement(holder, period, alias, &new_account, since);
			assert_eq!(
				validate_resources_ext(&tx_ext, &call),
				Err(sp_runtime::transaction_validity::InvalidTransaction::Call.into())
			);
		});
	}

	#[test]
	fn extension_rejects_a_signed_replacement_from_a_signed_origin() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(640);
			let new_account = id_to_account(641);
			let (period, alias) = claim_slot_for(64, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, new_account.clone(), since);
			let tx_ext = signed_replacement(holder.clone(), period, alias, &new_account, since);
			let result = tx_ext.validate_only(
				RuntimeOrigin::signed(holder),
				&call,
				&call.get_dispatch_info(),
				0,
				TransactionSource::External,
				0,
			);
			assert_eq!(
				result.map(|_| ()),
				Err(sp_runtime::transaction_validity::InvalidTransaction::BadSigner.into())
			);
		});
	}

	#[test]
	fn extension_rejects_invalid_period() {
		new_test_ext().execute_with(|| {
			set_time_sec(3 * SECONDS_PER_DAY + 100);

			let stale_period =
				Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs())
					.checked_sub(2)
					.expect("must be able to go this far back");
			let context = Resources::stmt_store_slot_context(stale_period, 0);

			// Build a fake proof — the extension rejects the period before proof verification.
			let secret = MockCrypto::new_secret([52u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			let commitment = MockCrypto::open((), &member, core::iter::once(member))
				.expect("commitment should open");
			let msg = [0u8; 32];
			let (proof, _) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterStatementStoreAllowance(
					proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));
			let call = RuntimeCall::Resources(crate::Call::set_statement_store_account {
				period: stale_period,
				seq: 0,
				target_account: id_to_account(503),
			});

			let result = tx_ext.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				TransactionSource::External,
				0,
			);

			assert!(matches!(
				result,
				Err(sp_runtime::transaction_validity::TransactionValidityError::Invalid(
					sp_runtime::transaction_validity::InvalidTransaction::Custom(code),
				)) if code == crate::extension::CustomValidity::InvalidStmtStorePeriod as u8
			));
		});
	}

	#[test]
	fn extension_rejects_previous_period_for_claiming() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);

			let previous_period =
				Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs())
					.checked_sub(1)
					.expect("must be able to go this far back");
			let context = Resources::stmt_store_slot_context(previous_period, 1);

			let secret = MockCrypto::new_secret([53u8; 32]);
			let member = MockCrypto::member_from_secret(&secret);
			let commitment = MockCrypto::open((), &member, core::iter::once(member))
				.expect("commitment should open");
			let msg = [0u8; 32];
			let (proof, _) = MockCrypto::create(commitment, &secret, &context, &msg)
				.expect("proof should build");

			let tx_ext = crate::extension::AsResources::<Test>::new(Some(
				crate::extension::AsResourcesInfo::RegisterStatementStoreAllowance(
					proof,
					0,
					0,
					crate::types::MembershipCollection::LitePeople,
				),
			));
			let call = RuntimeCall::Resources(crate::Call::set_statement_store_account {
				period: previous_period,
				seq: 1,
				target_account: id_to_account(504),
			});

			let result = tx_ext.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				TransactionSource::External,
				0,
			);

			assert!(matches!(
				result,
				Err(sp_runtime::transaction_validity::TransactionValidityError::Invalid(
					sp_runtime::transaction_validity::InvalidTransaction::Custom(code),
				)) if code == crate::extension::CustomValidity::InvalidStmtStorePeriod as u8
			));
		});
	}

	#[test]
	fn cleanup_blocked_during_grace_window() {
		new_test_ext().execute_with(|| {
			let grace_secs: u64 =
				<<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			set_time_sec(SECONDS_PER_DAY + 1);

			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(54),
				period,
				0,
				id_to_account(505),
			));

			// Advance to the next period but still within the grace window.
			// Period `period` ends at `(period + 1) * SECONDS_PER_DAY`. Clearable after
			// that + grace_secs.
			let period_end = (period as u64 + 1) * SECONDS_PER_DAY;
			set_time_sec(period_end + grace_secs);

			let first_alias = id_to_alias(54);
			let call = crate::Call::<Test>::clear_expired_stmt_store_allowances {
				period,
				first_entry: first_alias,
			};
			let result = call.authorize(TransactionSource::InBlock);
			assert_eq!(
				result,
				Some(Err(InvalidTransaction::Custom(
					crate::extension::CustomValidity::InvalidExpiredStmtStoreCleanup as u8
				)
				.into()))
			);

			// Advance past the grace window — now cleanup should work.
			set_time_sec(period_end + grace_secs + 1);

			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				frame_system::RawOrigin::Authorized.into(),
				period,
				first_alias,
			));
		});
	}

	#[test]
	fn rejects_bad_origin() {
		new_test_ext().execute_with(|| {
			set_time_sec(100);
			let period = Resources::stmt_store_period_from_timestamp(100);

			assert_noop!(
				Resources::set_statement_store_account(
					RuntimeOrigin::signed(id_to_account(1)),
					period,
					0,
					id_to_account(600),
				),
				sp_runtime::DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn cleanup_removes_allowances_and_emits_event() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			set_time_sec(SECONDS_PER_DAY + 100);

			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let target_a = id_to_account(600);
			let target_b = id_to_account(601);
			let alias_a = id_to_alias(60);
			let alias_b = id_to_alias(61);

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(60),
				period,
				0,
				target_a.clone(),
			));
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(61),
				period,
				1,
				target_b.clone(),
			));

			let accounts_allowance = <Test as Config>::AccountsApiAllowance::get();
			assert_eq!(get_allowance(&target_a), accounts_allowance);
			assert_eq!(get_allowance(&target_b), accounts_allowance);

			// Advance past the period end + grace window so cleanup is allowed.
			let grace_secs: u64 =
				<<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			let period_end = (period as u64 + 1) * SECONDS_PER_DAY;
			set_time_sec(period_end + grace_secs + 1);

			// The first_entry must match the first alias in the period's iteration order.
			let first_alias =
				StatementStoreAllowances::<Test>::iter_prefix(BigEndianU32::from(period))
					.next()
					.expect("entries exist")
					.0;

			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				frame_system::RawOrigin::Authorized.into(),
				period,
				first_alias,
			));

			assert_eq!(
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), alias_a),
				None
			);
			assert_eq!(
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), alias_b),
				None
			);
			// Reverse lookups should also be cleared.
			assert!(StmtStoreAllowanceByAccount::<Test>::iter_prefix(&target_a).next().is_none());
			assert!(StmtStoreAllowanceByAccount::<Test>::iter_prefix(&target_b).next().is_none());
			assert_eq!(get_allowance(&target_a), StatementAllowance::default());
			assert_eq!(get_allowance(&target_b), StatementAllowance::default());

			System::assert_has_event(
				Event::<Test>::StmtStoreAllowancesCleared {
					period,
					first_key: first_alias,
					count: 2,
				}
				.into(),
			);
		});
	}

	#[test]
	fn cleanup_authorize_rejects_current_period() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);

			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());

			let call = crate::Call::<Test>::clear_expired_stmt_store_allowances {
				period,
				first_entry: id_to_alias(0),
			};
			let result = call.authorize(TransactionSource::InBlock);

			assert_eq!(
				result,
				Some(Err(InvalidTransaction::Custom(
					crate::extension::CustomValidity::InvalidExpiredStmtStoreCleanup as u8
				)
				.into()))
			);
		});
	}

	#[test]
	fn cleanup_authorize_rejects_external_source() {
		new_test_ext().execute_with(|| {
			let grace_secs: u64 =
				<<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			set_time_sec(SECONDS_PER_DAY + 100);

			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(80),
				period,
				0,
				id_to_account(800),
			));

			// Advance past grace — would be clearable if source were local.
			let period_end = (period as u64 + 1) * SECONDS_PER_DAY;
			set_time_sec(period_end + grace_secs + 1);

			let call = crate::Call::<Test>::clear_expired_stmt_store_allowances {
				period,
				first_entry: id_to_alias(80),
			};

			// External source is rejected with BadSigner.
			let result = call.authorize(TransactionSource::External);
			assert_eq!(result, Some(Err(InvalidTransaction::BadSigner.into())));

			// Local source should succeed.
			let result = call.authorize(TransactionSource::Local);
			assert!(result.unwrap().is_ok());
		});
	}

	#[test]
	fn offchain_worker_submits_cleanup_for_stale_period() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);

			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let target = id_to_account(700);
			let accounts_allowance = <Test as Config>::AccountsApiAllowance::get();

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(70),
				period,
				0,
				target.clone(),
			));

			// Run the OCW while the entry is still in its current period — it should NOT
			// submit a cleanup tx because nothing is yet clearable.
			advance_to_block(2);
			assert_eq!(
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), id_to_alias(70)),
				Some(crate::types::StmtStoreAllowanceEntry {
					account_id: target.clone(),
					seq: 0,
					since: TestClock::now().as_secs(),
					allowance: accounts_allowance.clone().into(),
				}),
			);
			assert_eq!(get_allowance(&target), accounts_allowance);

			// Advance past the period end + grace window so the offchain worker triggers cleanup.
			let grace_secs: u64 =
				<<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			let period_end = (period as u64 + 1) * SECONDS_PER_DAY;
			set_time_sec(period_end + grace_secs + 1);
			advance_to_block(3);

			// The offchain worker should have submitted a cleanup tx which was applied.
			assert_eq!(
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), id_to_alias(70)),
				None,
			);
			assert_eq!(get_allowance(&target), StatementAllowance::default());
		});
	}

	#[test]
	fn offchain_worker_waits_for_an_ongoing_migration() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let now = TestClock::now().as_secs();
			let period = Resources::stmt_store_period_from_timestamp(now);
			let target = id_to_account(730);
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(73),
				period,
				0,
				target.clone(),
			));
			let notification_period = Resources::notification_period_from_timestamp(now);
			let reference = NotificationReference { period: notification_period, seq: 0 };
			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				notification_origin(73),
				reference,
				target.clone(),
			));
			let grace_secs: u64 =
				<<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			let slot_expiry = (period as u64 + 1) * SECONDS_PER_DAY + grace_secs;
			let notification_expiry = Resources::notification_expiration_time(notification_period);
			set_time_sec(slot_expiry.max(notification_expiry) + 1);

			// Both entries are now clearable.
			MigrationOngoing::set(&true);
			advance_to_block(2);
			assert!(StatementStoreAllowances::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(73)
			));
			assert!(NotificationRegistrationByAlias::<Test>::contains_key(id_to_alias(73)));

			MigrationOngoing::set(&false);
			advance_to_block(3);
			assert!(!StatementStoreAllowances::<Test>::contains_key(
				BigEndianU32::from(period),
				id_to_alias(73)
			));
			assert!(!NotificationRegistrationByAlias::<Test>::contains_key(id_to_alias(73)));
		});
	}

	#[test]
	fn cleanup_revokes_the_recorded_allowance_after_an_allowance_change() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let target = id_to_account(710);
			let base = StatementAllowance { max_size: 10_000, max_count: 100 };
			increase_allowance_by(&target, base.clone());
			let granted = <Test as Config>::AccountsApiAllowance::get();

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(71),
				period,
				0,
				target.clone(),
			));
			assert_eq!(get_allowance(&target), base.clone().saturating_add(granted.clone()));
			let entry =
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), id_to_alias(71))
					.expect("allowance entry should exist");
			assert_eq!(StatementAllowance::from(entry.allowance), granted);

			let raised =
				granted.saturating_add(StatementAllowance { max_size: 4096, max_count: 3 });
			AccountsApiAllowance::set(&raised);

			let grace_secs: u64 =
				<<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			set_time_sec((period as u64 + 1) * SECONDS_PER_DAY + grace_secs + 1);
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				SystemOrigin::Authorized.into(),
				period,
				id_to_alias(71),
			));

			assert_eq!(get_allowance(&target), base);
		});
	}

	#[test]
	fn replacement_revokes_the_recorded_allowance_after_an_allowance_change() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let old_target = id_to_account(720);
			let new_target = id_to_account(721);
			let base = StatementAllowance { max_size: 10_000, max_count: 100 };
			increase_allowance_by(&old_target, base.clone());
			let granted = <Test as Config>::AccountsApiAllowance::get();

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(72),
				period,
				0,
				old_target.clone(),
			));
			assert_eq!(get_allowance(&old_target), base.clone().saturating_add(granted.clone()));

			let raised =
				granted.saturating_add(StatementAllowance { max_size: 4096, max_count: 3 });
			AccountsApiAllowance::set(&raised);

			next_second();
			assert_ok!(Resources::replace_statement_store_account(
				stmt_store_holder_origin(72),
				period,
				id_to_alias(72),
				new_target.clone(),
				entry_since(period, id_to_alias(72)),
			));

			assert_eq!(get_allowance(&old_target), base);
			assert_eq!(get_allowance(&new_target), raised);
			let entry =
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), id_to_alias(72))
					.expect("allowance entry should exist");
			assert_eq!(entry.account_id, new_target);
			assert_eq!(StatementAllowance::from(entry.allowance), raised);
		});
	}

	#[test]
	fn cleanup_revokes_each_entry_at_its_recorded_allowance() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let target = id_to_account(740);
			let base = StatementAllowance { max_size: 10_000, max_count: 100 };
			increase_allowance_by(&target, base.clone());
			let granted = <Test as Config>::AccountsApiAllowance::get();
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(74),
				period,
				0,
				target.clone(),
			));

			let raised = granted
				.clone()
				.saturating_add(StatementAllowance { max_size: 4096, max_count: 3 });
			AccountsApiAllowance::set(&raised);
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(75),
				period,
				1,
				target.clone(),
			));
			assert_eq!(
				get_allowance(&target),
				base.clone().saturating_add(granted).saturating_add(raised)
			);

			let grace_secs: u64 =
				<<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			set_time_sec((period as u64 + 1) * SECONDS_PER_DAY + grace_secs + 1);
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				SystemOrigin::Authorized.into(),
				period,
				id_to_alias(74),
			));

			assert_eq!(
				StatementStoreAllowances::<Test>::iter_prefix(BigEndianU32::from(period)).count(),
				0
			);
			assert_eq!(get_allowance(&target), base);
		});
	}

	#[test]
	fn replacement_with_the_same_account_is_rejected() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let target = id_to_account(760);
			let granted = <Test as Config>::AccountsApiAllowance::get();
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(76),
				period,
				0,
				target.clone(),
			));
			let entry =
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), id_to_alias(76))
					.expect("allowance entry should exist");
			next_second();

			assert_noop!(
				Resources::replace_statement_store_account(
					stmt_store_holder_origin(76),
					period,
					id_to_alias(76),
					target.clone(),
					entry.since,
				),
				Error::<Test>::StmtStoreReplacementSameAccount
			);
			assert_eq!(get_allowance(&target), granted);
			assert_eq!(
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), id_to_alias(76)),
				Some(entry)
			);
		});
	}

	#[test]
	fn statement_store_context_uses_allocated_people_raw_suffix() {
		new_test_ext().execute_with(|| {
			let period = 0x0102_0304u32;
			let seq = 0x05060708u32;

			assert_eq!(
				Resources::stmt_store_slot_context(period, seq),
				build_product_context(
					personhood::PRODUCT_NAME,
					&<Test as Config>::Suffix::get(),
					personhood::statement_store_slot(period, seq),
				),
			);
		});
	}

	#[test]
	fn period_from_timestamp_uses_days() {
		new_test_ext().execute_with(|| {
			assert_eq!(Resources::stmt_store_period_from_timestamp(0), 0);
			assert_eq!(Resources::stmt_store_period_from_timestamp(86_399), 0);
			assert_eq!(Resources::stmt_store_period_from_timestamp(86_400), 1);
			assert_eq!(Resources::stmt_store_period_from_timestamp(86_401), 1);
			assert_eq!(Resources::stmt_store_period_from_timestamp(2 * 86_400), 2);
		});
	}

	#[test]
	fn replacement_in_the_same_second_is_rejected() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(90),
				period,
				0,
				id_to_account(900),
			));

			// The entry was written at this timestamp.
			assert_noop!(
				Resources::replace_statement_store_account(
					stmt_store_holder_origin(90),
					period,
					id_to_alias(90),
					id_to_account(901),
					TestClock::now().as_secs(),
				),
				Error::<Test>::StmtStoreReplacementTooEarly
			);
		});
	}

	#[test]
	fn replacement_in_a_later_second_succeeds_and_swaps_allowance() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let alias = id_to_alias(91);

			let target_a = id_to_account(910);
			let target_b = id_to_account(911);

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(91),
				period,
				3,
				target_a.clone(),
			));

			let accounts_allowance = <Test as Config>::AccountsApiAllowance::get();
			assert_eq!(get_allowance(&target_a), accounts_allowance);

			next_second();
			assert_ok!(Resources::replace_statement_store_account(
				stmt_store_holder_origin(91),
				period,
				alias,
				target_b.clone(),
				entry_since(period, alias),
			));

			// Old account's allowance is revoked, new account's is granted.
			assert_eq!(get_allowance(&target_a), StatementAllowance::default());
			assert_eq!(get_allowance(&target_b), accounts_allowance);

			// Reverse lookup moves to the new account under the slot's sequence.
			assert_eq!(
				StmtStoreAllowanceByAccount::<Test>::get(
					&target_a,
					(BigEndianU32::from(period), 3u32, alias),
				),
				None,
			);
			assert_eq!(
				StmtStoreAllowanceByAccount::<Test>::get(
					&target_b,
					(BigEndianU32::from(period), 3u32, alias),
				),
				Some(()),
			);

			// The entry keeps its sequence and records the new timestamp.
			let entry =
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), alias).unwrap();
			assert_eq!(entry.account_id, target_b);
			assert_eq!(entry.seq, 3);
			assert_eq!(entry.since, TestClock::now().as_secs());
		});
	}

	#[test]
	fn claim_of_an_occupied_slot_is_rejected() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let holder = id_to_account(920);
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(92),
				period,
				0,
				holder.clone(),
			));
			next_second();

			assert_noop!(
				Resources::set_statement_store_account(
					stmt_store_slot_origin(92),
					period,
					0,
					id_to_account(921),
				),
				Error::<Test>::StmtStoreSlotAlreadyClaimed
			);
			assert_eq!(get_allowance(&holder), <Test as Config>::AccountsApiAllowance::get());
			assert_eq!(get_allowance(id_to_account(921)), StatementAllowance::default());
		});
	}

	#[test]
	fn replacement_with_a_stale_since_witness_is_rejected() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(99),
				period,
				0,
				id_to_account(990),
			));
			let since = entry_since(period, id_to_alias(99));
			next_second();

			assert_noop!(
				Resources::replace_statement_store_account(
					stmt_store_holder_origin(99),
					period,
					id_to_alias(99),
					id_to_account(991),
					since - 1,
				),
				Error::<Test>::StmtStoreReplacementSinceMismatch
			);
		});
	}

	#[test]
	fn replacement_of_a_missing_entry_is_rejected() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());

			assert_noop!(
				Resources::replace_statement_store_account(
					stmt_store_holder_origin(93),
					period,
					id_to_alias(93),
					id_to_account(930),
					0,
				),
				Error::<Test>::StmtStoreEntryNotFound
			);
		});
	}

	#[test]
	fn replacement_rejects_an_origin_for_another_alias() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(94),
				period,
				0,
				id_to_account(940),
			));
			next_second();

			assert_noop!(
				Resources::replace_statement_store_account(
					stmt_store_holder_origin(95),
					period,
					id_to_alias(94),
					id_to_account(941),
					0,
				),
				sp_runtime::DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn replacement_rejects_the_proof_origin_and_claim_rejects_the_holder_origin() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			assert_noop!(
				Resources::set_statement_store_account(
					stmt_store_holder_origin(97),
					period,
					0,
					id_to_account(970),
				),
				sp_runtime::DispatchError::BadOrigin
			);
			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(97),
				period,
				0,
				id_to_account(970),
			));
			next_second();
			assert_noop!(
				Resources::replace_statement_store_account(
					stmt_store_slot_origin(97),
					period,
					id_to_alias(97),
					id_to_account(971),
					0,
				),
				sp_runtime::DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn replacement_cannot_run_twice_in_one_block() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(980);
			let second = id_to_account(981);
			let third = id_to_account(982);
			let (period, alias) = claim_slot_for(98, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();

			let call = replace_call(period, alias, second.clone(), since);
			let tx_ext = signed_replacement(holder, period, alias, &second, since);
			assert_ok!(tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				call.clone(),
				&call.get_dispatch_info(),
				0,
				0,
			));

			// The new holder signs over the new entry timestamp in the same second.
			let again_call = replace_call(period, alias, third.clone(), TestClock::now().as_secs());
			let again_tx_ext = signed_replacement(
				second.clone(),
				period,
				alias,
				&third,
				TestClock::now().as_secs(),
			);
			assert_eq!(
				again_tx_ext
					.dispatch_transaction(
						SystemOrigin::None.into(),
						again_call.clone(),
						&again_call.get_dispatch_info(),
						0,
						0,
					)
					.map(|_| ()),
				Err(crate::extension::CustomValidity::StmtStoreReplacementTooEarly.into())
			);
			assert_eq!(get_allowance(&second), <Test as Config>::AccountsApiAllowance::get());
			assert_eq!(get_allowance(&third), StatementAllowance::default());
		});
	}

	#[test]
	fn cleanup_after_a_replacement_revokes_the_new_holder_only() {
		new_test_ext().execute_with(|| {
			let holder = id_to_account(990);
			let new_account = id_to_account(991);
			let (period, alias) = claim_slot_for(99, holder.clone());
			let since = TestClock::now().as_secs();
			next_second();
			let call = replace_call(period, alias, new_account.clone(), since);
			let tx_ext = signed_replacement(holder.clone(), period, alias, &new_account, since);
			assert_ok!(tx_ext.dispatch_transaction(
				SystemOrigin::None.into(),
				call.clone(),
				&call.get_dispatch_info(),
				0,
				0,
			));
			let base = StatementAllowance { max_size: 10_000, max_count: 100 };
			increase_allowance_by(&holder, base.clone());

			let grace = <<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			set_time_sec(u64::from(period + 1) * SECONDS_PER_DAY + grace + 1);
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				frame_system::RawOrigin::Authorized.into(),
				period,
				alias,
			));

			assert_eq!(get_allowance(&new_account), StatementAllowance::default());
			assert_eq!(get_allowance(&holder), base);
			assert_eq!(
				StatementStoreAllowances::<Test>::get(BigEndianU32::from(period), alias),
				None
			);
			assert_eq!(StmtStoreAllowanceByAccount::<Test>::iter_prefix(&holder).count(), 0);
			assert_eq!(StmtStoreAllowanceByAccount::<Test>::iter_prefix(&new_account).count(), 0);
			assert_eq!(cleared_slots(), vec![alias]);
		});
	}

	#[test]
	fn cleanup_notifies_only_the_cleared_slots() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			for id in [120u64, 121] {
				assert_ok!(Resources::set_statement_store_account(
					stmt_store_slot_origin(id),
					period,
					0,
					id_to_account(1000 + id),
				));
			}
			StmtStoreCleanupLimit::set(&1);

			let grace = <<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			set_time_sec(u64::from(period + 1) * SECONDS_PER_DAY + grace + 1);
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				frame_system::RawOrigin::Authorized.into(),
				period,
				id_to_alias(120),
			));

			let cleared = cleared_slots();
			assert_eq!(cleared.len(), 1);
			let period_key = BigEndianU32::from(period);
			let remaining = StatementStoreAllowances::<Test>::iter_prefix(period_key)
				.map(|(alias, _)| alias)
				.collect::<Vec<_>>();
			assert_eq!(remaining.len(), 1);
			assert_ne!(remaining[0], cleared[0]);
		});
	}

	#[test]
	fn cleanup_notifies_each_cleared_slot() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			for id in [120u64, 121] {
				assert_ok!(Resources::set_statement_store_account(
					stmt_store_slot_origin(id),
					period,
					0,
					id_to_account(1000 + id),
				));
			}
			assert_eq!(cleared_slots(), Vec::<Alias>::new());

			let grace = <<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			set_time_sec(u64::from(period + 1) * SECONDS_PER_DAY + grace + 1);
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				frame_system::RawOrigin::Authorized.into(),
				period,
				id_to_alias(120),
			));

			let mut cleared = cleared_slots();
			cleared.sort();
			let mut expected = vec![id_to_alias(120), id_to_alias(121)];
			expected.sort();
			assert_eq!(cleared, expected);
		});
	}

	#[test]
	fn replacement_rejects_bad_origin() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());

			assert_noop!(
				Resources::replace_statement_store_account(
					RuntimeOrigin::signed(id_to_account(1)),
					period,
					id_to_alias(96),
					id_to_account(960),
					0,
				),
				sp_runtime::DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn clearing_respects_cleanup_limit() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);

			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let limit = <<Test as Config>::StmtStoreCleanupLimit as Get<u32>>::get();
			let total = limit + 1;

			// Insert more entries than the cleanup limit.
			for i in 0..total {
				assert_ok!(Resources::set_statement_store_account(
					stmt_store_slot_origin(100 + i as u64),
					period,
					0,
					id_to_account(1000 + i as u64),
				));
			}

			let period_key = BigEndianU32::from(period);
			assert_eq!(
				StatementStoreAllowances::<Test>::iter_prefix(period_key).count(),
				total as usize,
			);

			// Advance past grace window.
			let grace_secs = <<Test as Config>::StmtStoreGraceWindow as Get<u32>>::get() as u64;
			let period_end = (period as u64 + 1) * SECONDS_PER_DAY;
			set_time_sec(period_end + grace_secs + 1);

			let first_alias =
				StatementStoreAllowances::<Test>::iter_keys().next().expect("entries exist").1;

			let last_alias =
				StatementStoreAllowances::<Test>::iter_keys().last().expect("must exist").1;

			// First clear should remove exactly `limit` entries.
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				frame_system::RawOrigin::Authorized.into(),
				period,
				first_alias,
			));

			let aliases_left: Vec<_> = StatementStoreAllowances::<Test>::iter_prefix(period_key)
				.map(|(alias, _)| alias)
				.collect();
			assert_eq!(aliases_left.len(), (total - limit) as usize);
			assert_eq!(aliases_left, vec![last_alias]);
		});
	}
}

/// The pallet reads these parameters from the runtime on every use, so a runtime may change them
/// without a migration. Each test changes one parameter while state created under the old value
/// exists and checks that both a raise and a lowering apply to the next call.
mod dynamic_parameters {
	use super::*;
	use crate::{
		extension::{AsResources, AsResourcesInfo, CustomValidity},
		types::{MembershipCollection, ProofOf},
	};
	use indiv_support::{traits::Identifier, utils::BigEndianU32};
	use sp_runtime::{traits::TxBaseImplication, transaction_validity::TransactionValidityError};

	const EXTENSION_VERSION: u8 = 0;

	type Secret = <MockCrypto as GenerateVerifiable>::Secret;

	fn identifier(collection: MembershipCollection) -> &'static Identifier {
		match collection {
			MembershipCollection::People => indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER,
			MembershipCollection::LitePeople =>
				indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER,
		}
	}

	/// Build a one-member ring for `collection` and return the member's secret.
	fn setup_ring(collection: MembershipCollection, seed: u8) -> Secret {
		assert_ok!(Members::create_collection(
			0,
			identifier(collection),
			1,
			indiv_pallet_members::RingMode::Flexible,
			indiv_support::traits::RingExponent::R2e9,
			None,
		));
		let secret = MockCrypto::new_secret([seed; 32]);
		let member = MockCrypto::member_from_secret(&secret);
		match collection {
			MembershipCollection::People => {
				assert_ok!(People::force_recognize_personhood(RuntimeOrigin::root(), vec![member]));
			},
			MembershipCollection::LitePeople => {
				assert_ok!(Members::add_members(identifier(collection), vec![member]));
			},
		}
		advance_to_block(3);
		secret
	}

	/// Validate `call` through `AsResources` with a proof built by the ring member in `context`.
	fn validate_with_proof(
		collection: MembershipCollection,
		secret: &Secret,
		context: Context,
		call: RuntimeCall,
		info: impl FnOnce(ProofOf<Test>) -> AsResourcesInfo<Test>,
	) -> Result<(), TransactionValidityError> {
		let member = MockCrypto::member_from_secret(secret);
		let msg =
			TxBaseImplication((EXTENSION_VERSION, &call)).using_encoded(sp_io::hashing::blake2_256);
		let ring_members = Members::ring_members(identifier(collection), 0);
		let commitment = MockCrypto::open((), &member, ring_members.into_iter())
			.expect("commitment should open");
		let (proof, _) =
			MockCrypto::create(commitment, secret, &context, &msg).expect("proof should build");
		AsResources::<Test>::new(Some(info(proof)))
			.validate_only(
				SystemOrigin::None.into(),
				&call,
				&call.get_dispatch_info(),
				0,
				TransactionSource::External,
				EXTENSION_VERSION,
			)
			.map(|_| ())
	}

	fn validate_stmt_store_claim(
		collection: MembershipCollection,
		secret: &Secret,
		period: u32,
		seq: u32,
	) -> Result<(), TransactionValidityError> {
		let call = RuntimeCall::Resources(crate::Call::set_statement_store_account {
			period,
			seq,
			target_account: id_to_account(500),
		});
		validate_with_proof(
			collection,
			secret,
			Resources::stmt_store_slot_context(period, seq),
			call,
			|proof| AsResourcesInfo::RegisterStatementStoreAllowance(proof, 0, 0, collection),
		)
	}

	fn validate_notification_claim(
		collection: MembershipCollection,
		secret: &Secret,
		reference: NotificationReference,
	) -> Result<(), TransactionValidityError> {
		let call =
			RuntimeCall::Resources(crate::Call::set_notification_statement_account_for_sequence {
				reference,
				account_id: id_to_account(500),
			});
		validate_with_proof(
			collection,
			secret,
			Resources::notification_context(reference),
			call,
			|proof| AsResourcesInfo::RegisterNotificationForCollection(proof, 0, 0, collection),
		)
	}

	fn validate_long_term_storage_claim(
		collection: MembershipCollection,
		secret: &Secret,
		period: u32,
		counter: u8,
	) -> Result<(), TransactionValidityError> {
		let call = RuntimeCall::Resources(crate::Call::claim_long_term_storage {
			period,
			counter,
			account_id: id_to_account(500),
		});
		validate_with_proof(
			collection,
			secret,
			Resources::long_term_storage_context(period, counter),
			call,
			|proof| AsResourcesInfo::ClaimLongTermStorage(proof, 0, 0, collection),
		)
	}

	fn assert_stmt_store_slot_bound_follows(
		collection: MembershipCollection,
		limit: u32,
		set_limit: impl Fn(u32),
	) {
		let secret = setup_ring(collection, 1);
		set_time_sec(SECONDS_PER_DAY + 100);
		let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
		let rejected = Err(CustomValidity::InvalidStmtStoreSequence.into());

		assert_ok!(validate_stmt_store_claim(collection, &secret, period, limit - 1));
		assert_eq!(validate_stmt_store_claim(collection, &secret, period, limit), rejected);

		set_limit(limit + 1);
		assert_ok!(validate_stmt_store_claim(collection, &secret, period, limit));

		set_limit(limit - 1);
		assert_eq!(validate_stmt_store_claim(collection, &secret, period, limit - 1), rejected);
		assert_ok!(validate_stmt_store_claim(collection, &secret, period, limit - 2));
	}

	#[test]
	fn stmt_store_slots_per_period_bound_follows_parameter() {
		new_test_ext().execute_with(|| {
			assert_stmt_store_slot_bound_follows(
				MembershipCollection::People,
				StmtStoreSlotsPerPeriod::get(),
				|limit| StmtStoreSlotsPerPeriod::set(&limit),
			);
		});
	}

	#[test]
	fn lite_stmt_store_slots_per_period_bound_follows_parameter() {
		new_test_ext().execute_with(|| {
			assert_stmt_store_slot_bound_follows(
				MembershipCollection::LitePeople,
				LiteStmtStoreSlotsPerPeriod::get(),
				|limit| LiteStmtStoreSlotsPerPeriod::set(&limit),
			);
		});
	}

	#[test]
	fn lowering_stmt_store_slots_per_period_keeps_existing_entries_clearable() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let period_key = BigEndianU32::from(period);
			let alias = id_to_alias(60);
			let target = id_to_account(600);
			let seq = StmtStoreSlotsPerPeriod::get() - 1;

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(60),
				period,
				seq,
				target.clone(),
			));
			assert_eq!(get_allowance(&target), AccountsApiAllowance::get());

			// The stored `seq` is now above the bound.
			StmtStoreSlotsPerPeriod::set(&1);

			let period_end = (period as u64 + 1) * SECONDS_PER_DAY;
			set_time_sec(period_end + StmtStoreGraceWindow::get() as u64 + 1);
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				SystemOrigin::Authorized.into(),
				period,
				alias,
			));

			assert_eq!(StatementStoreAllowances::<Test>::get(period_key, alias), None);
			assert_eq!(
				StmtStoreAllowanceByAccount::<Test>::get(&target, (period_key, seq, alias)),
				None,
			);
			assert_eq!(get_allowance(&target), StatementAllowance::default());
		});
	}

	#[test]
	fn stmt_store_cleanup_limit_applies_to_each_cleanup_call() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let period_key = BigEndianU32::from(period);
			let total = StmtStoreCleanupLimit::get() + 2;

			for i in 0..total {
				assert_ok!(Resources::set_statement_store_account(
					stmt_store_slot_origin(100 + i as u64),
					period,
					0,
					id_to_account(1000 + i as u64),
				));
			}
			let period_end = (period as u64 + 1) * SECONDS_PER_DAY;
			set_time_sec(period_end + StmtStoreGraceWindow::get() as u64 + 1);
			let first_alias =
				StatementStoreAllowances::<Test>::iter_keys().next().expect("entries exist").1;

			// Lowering the limit removes fewer entries per call.
			let lowered = 5;
			StmtStoreCleanupLimit::set(&lowered);
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				SystemOrigin::Authorized.into(),
				period,
				first_alias,
			));
			assert_eq!(
				StatementStoreAllowances::<Test>::iter_key_prefix(period_key).count(),
				(total - lowered) as usize,
			);

			// Raising the limit above the remaining count drains the period in one call.
			StmtStoreCleanupLimit::set(&(total * 2));
			let first_alias =
				StatementStoreAllowances::<Test>::iter_keys().next().expect("entries exist").1;
			assert_ok!(Resources::clear_expired_stmt_store_allowances(
				SystemOrigin::Authorized.into(),
				period,
				first_alias,
			));
			assert_eq!(StatementStoreAllowances::<Test>::iter_key_prefix(period_key).count(), 0);
			System::assert_has_event(
				Event::<Test>::StmtStoreAllowancesCleared {
					period,
					first_key: first_alias,
					count: total - lowered,
				}
				.into(),
			);
		});
	}

	#[test]
	fn stmt_store_grace_window_moves_the_cleanup_threshold() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::stmt_store_period_from_timestamp(TestClock::now().as_secs());
			let grace = StmtStoreGraceWindow::get() as u64;
			let period_end = (period as u64 + 1) * SECONDS_PER_DAY;

			assert_ok!(Resources::set_statement_store_account(
				stmt_store_slot_origin(60),
				period,
				0,
				id_to_account(600),
			));
			let call = crate::Call::<Test>::clear_expired_stmt_store_allowances {
				period,
				first_entry: id_to_alias(60),
			};
			let blocked = Some(Err(CustomValidity::InvalidExpiredStmtStoreCleanup.into()));

			set_time_sec(period_end + grace + 1);
			assert!(matches!(call.authorize(TransactionSource::InBlock), Some(Ok(_))));

			// Raising the window keeps the period active past the old threshold.
			StmtStoreGraceWindow::set(&(grace as u32 * 2));
			assert_eq!(call.authorize(TransactionSource::InBlock), blocked);
			set_time_sec(period_end + 2 * grace + 1);
			assert!(matches!(call.authorize(TransactionSource::InBlock), Some(Ok(_))));

			// Lowering the window makes the period clearable earlier.
			set_time_sec(period_end + grace / 2);
			assert_eq!(call.authorize(TransactionSource::InBlock), blocked);
			StmtStoreGraceWindow::set(&(grace as u32 / 4));
			assert!(matches!(call.authorize(TransactionSource::InBlock), Some(Ok(_))));
		});
	}

	#[test]
	fn notification_slots_per_period_bound_follows_parameter() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::notification_period_from_timestamp(TestClock::now().as_secs());
			let limit = NotificationSlotsPerPeriod::get();
			let register = |alias_id: u64, seq: u8| {
				Resources::set_notification_statement_account_for_sequence(
					notification_origin(alias_id),
					NotificationReference { period, seq },
					id_to_account(alias_id),
				)
			};

			assert_noop!(register(1, limit + 1), Error::<Test>::InvalidNotificationSequence);

			NotificationSlotsPerPeriod::set(&(limit + 1));
			assert_ok!(register(1, limit + 1));

			NotificationSlotsPerPeriod::set(&(limit - 1));
			assert_noop!(register(2, limit), Error::<Test>::InvalidNotificationSequence);
			assert_ok!(register(2, limit - 1));
		});
	}

	#[test]
	fn lowering_notification_slots_per_period_keeps_existing_registrations_clearable() {
		new_test_ext().execute_with(|| {
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::notification_period_from_timestamp(TestClock::now().as_secs());
			let seq = NotificationSlotsPerPeriod::get();
			let account = id_to_account(600);

			assert_ok!(Resources::set_notification_statement_account_for_sequence(
				notification_origin(60),
				NotificationReference { period, seq },
				account.clone(),
			));
			assert_eq!(get_allowance(&account), NotificationAllowance::get());

			// The stored `seq` is now above the bound.
			NotificationSlotsPerPeriod::set(&0);

			set_time_sec(Resources::notification_expiration_time(period) + 1);
			let call = crate::Call::<Test>::clear_expired_notification_sequence {
				account: account.clone(),
				seq,
			};
			assert!(matches!(call.authorize(TransactionSource::InBlock), Some(Ok(_))));
			assert_ok!(Resources::clear_expired_notification_sequence(
				SystemOrigin::Authorized.into(),
				account.clone(),
				seq,
			));
			assert_eq!(NotificationAliasByAccount::<Test>::get(&account), None);
			assert_eq!(get_allowance(&account), StatementAllowance::default());
		});
	}

	#[test]
	fn lite_notification_slots_per_period_bound_follows_parameter() {
		new_test_ext().execute_with(|| {
			let collection = MembershipCollection::LitePeople;
			let secret = setup_ring(collection, 1);
			set_time_sec(SECONDS_PER_DAY + 100);
			let period = Resources::notification_period_from_timestamp(TestClock::now().as_secs());
			let limit = LiteNotificationSlotsPerPeriod::get();
			assert!(limit < NotificationSlotsPerPeriod::get());
			let validate = |seq: u8| {
				validate_notification_claim(
					collection,
					&secret,
					NotificationReference { period, seq },
				)
			};
			let rejected = Err(CustomValidity::InvalidNotificationSequence.into());

			assert_ok!(validate(limit));
			assert_eq!(validate(limit + 1), rejected);

			LiteNotificationSlotsPerPeriod::set(&(limit + 1));
			assert_ok!(validate(limit + 1));

			LiteNotificationSlotsPerPeriod::set(&(limit - 1));
			assert_eq!(validate(limit), rejected);
			assert_ok!(validate(limit - 1));
		});
	}

	#[test]
	fn long_term_storage_claims_per_period_bound_follows_parameter() {
		new_test_ext().execute_with(|| {
			let collection = MembershipCollection::People;
			let secret = setup_ring(collection, 1);
			set_time_sec(3 * SECONDS_PER_DAY + 100);
			let period =
				Resources::long_term_storage_period_from_timestamp(TestClock::now().as_secs());
			let limit = LongTermStorageClaimsPerPeriod::get();
			let validate = |counter: u8| {
				validate_long_term_storage_claim(collection, &secret, period, counter)
			};
			let rejected = Err(CustomValidity::InvalidLongTermStorageCounter.into());

			assert_ok!(validate(limit - 1));
			assert_eq!(validate(limit), rejected);

			LongTermStorageClaimsPerPeriod::set(&(limit + 1));
			assert_ok!(validate(limit));

			LongTermStorageClaimsPerPeriod::set(&(limit - 1));
			assert_eq!(validate(limit - 1), rejected);
			assert_ok!(validate(limit - 2));
		});
	}

	#[test]
	fn long_term_storage_cleanup_limit_bounds_the_limit_argument() {
		new_test_ext().execute_with(|| {
			let period = 3u32;
			let period_key = BigEndianU32::from(period);
			SpentLongTermStorageAliases::<Test>::insert(period_key, id_to_alias(1), ());
			set_time_sec(
				(period as u64 + 1) * LongTermStoragePeriodDuration::get() as u64 +
					LongTermStorageGraceWindow::get() as u64 +
					1,
			);
			let limit = LongTermStorageCleanupLimit::get();
			let clear = |limit: u32| {
				Resources::clear_expired_long_term_storage_aliases(
					SystemOrigin::Authorized.into(),
					period,
					limit,
				)
			};

			assert_noop!(clear(limit + 1), Error::<Test>::LongTermStorageCleanupLimitExceeded);

			LongTermStorageCleanupLimit::set(&(limit + 1));
			assert_ok!(clear(limit + 1));

			LongTermStorageCleanupLimit::set(&(limit - 1));
			assert_noop!(clear(limit), Error::<Test>::LongTermStorageCleanupLimitExceeded);
			assert_ok!(clear(limit - 1));
		});
	}

	#[test]
	fn offchain_worker_submits_long_term_storage_cleanup_with_current_limit() {
		new_test_ext().execute_with(|| {
			System::set_block_number(1);
			let period = 3u32;
			let period_key = BigEndianU32::from(period);
			let total = 5u32;
			for i in 0..total {
				SpentLongTermStorageAliases::<Test>::insert(period_key, id_to_alias(i as u64), ());
			}
			set_time_sec(
				(period as u64 + 1) * LongTermStoragePeriodDuration::get() as u64 +
					LongTermStorageGraceWindow::get() as u64 +
					1,
			);

			// A lowered limit removes fewer entries per offchain-worker run.
			let lowered = 2;
			LongTermStorageCleanupLimit::set(&lowered);
			advance_to_block(2);
			assert_eq!(
				SpentLongTermStorageAliases::<Test>::iter_key_prefix(period_key).count(),
				(total - lowered) as usize,
			);

			// A raised limit drains the rest in one run.
			LongTermStorageCleanupLimit::set(&(total * 2));
			advance_to_block(3);
			assert_eq!(SpentLongTermStorageAliases::<Test>::iter_key_prefix(period_key).count(), 0);
			System::assert_has_event(
				Event::<Test>::LongTermStorageAliasesCleared { period, count: total - lowered }
					.into(),
			);
		});
	}

	#[test]
	fn allowance_view_functions_follow_their_parameters() {
		new_test_ext().execute_with(|| {
			let accounts_api = StatementAllowance { max_size: 2048, max_count: 3 };
			let notification = StatementAllowance { max_size: 256, max_count: 5 };
			AccountsApiAllowance::set(&accounts_api);
			NotificationAllowance::set(&notification);

			assert_eq!(Resources::get_accounts_api_allowance(), accounts_api);
			assert_eq!(Resources::get_notification_allowance(), notification);
		});
	}

	#[test]
	fn statement_limit_and_long_term_storage_view_functions_return_their_parameters() {
		new_test_ext().execute_with(|| {
			assert_eq!(
				Resources::get_lite_person_statement_limit(),
				StatementAllowance { max_size: 4 * 1024, max_count: 10 }
			);
			assert_eq!(
				Resources::get_person_statement_limit(),
				StatementAllowance { max_size: 16 * 1024, max_count: 50 }
			);
			assert_eq!(
				Resources::get_long_term_storage_allowance_for_people(),
				LongTermStorageAllocation { transactions: 32, bytes: 64 * 1024 * 1024 }
			);
			assert_eq!(
				Resources::get_long_term_storage_allowance_for_lite_people(),
				LongTermStorageAllocation { transactions: 8, bytes: 2 * 1024 * 1024 }
			);
		});
	}
}

/// Verify that the default mock configuration passes all integrity checks,
/// including the block-fit assertions for the OCW-submitted cleanup calls.
#[test]
fn integrity_test_passes() {
	new_test_ext().execute_with(|| {
		<crate::Pallet<Test> as Hooks<u64>>::integrity_test();
	});
}

#[test]
fn signing_context_constant_is_the_context_the_pallet_verifies() {
	// The mock's network suffix is `paseo`.
	let expected = indiv_support::context::build_product_context(
		indiv_support::context::personhood::PRODUCT_NAME,
		b"paseo",
		indiv_support::context::SIGNING,
	);

	// The published constant is the personhood signing context.
	assert_eq!(crate::Pallet::<Test>::signing_context(), expected);
	// Signed bytes are that context followed by the message.
	assert_eq!(
		crate::Pallet::<Test>::account_signing_payload(b"msg"),
		[&expected[..], b"msg"].concat()
	);
}

mod migration {
	use super::*;
	use crate::migration::v1::{v0, Cursor, RecordGrantedAllowances};
	use frame_support::{
		migrations::{SteppedMigration, SteppedMigrationError},
		traits::{GetStorageVersion, StorageVersion},
		weights::{Weight, WeightMeter},
	};
	use indiv_support::utils::BigEndianU32;

	/// The version 0 statement store entries as `(period, alias id)`. Two share a period, so the
	/// migration must resume inside a period as well as across periods.
	const V0_ENTRIES: [(u32, u64); 3] = [(1, 1), (1, 3), (2, 2)];

	fn set_up_v0() {
		seed_v0_entries();
		seed_v0_registrations();
		StorageVersion::new(0).put::<Resources>();
		assert_eq!(migrated_entries(), 0);
		assert_eq!(migrated_registrations(), 0);
	}

	fn seed_v0_entries() {
		for (period, i) in V0_ENTRIES {
			v0::StatementStoreAllowances::<Test>::insert(
				BigEndianU32::from(period),
				id_to_alias(i),
				v0::StmtStoreAllowanceEntry {
					account_id: id_to_account(100 + i),
					seq: i as u32,
					since: 10 * i,
				},
			);
		}
	}

	fn seed_v0_registrations() {
		for i in 1..=2u64 {
			v0::NotificationRegistrationByAlias::<Test>::insert(
				id_to_alias(10 + i),
				v0::NotificationRegistration {
					account_id: id_to_account(200 + i),
					reference: NotificationReference { period: i as u32, seq: i as u8 },
				},
			);
		}
	}

	/// The statement store entries that decode in the current layout.
	fn migrated_entries() -> usize {
		StatementStoreAllowances::<Test>::iter().count()
	}

	/// The notification registrations that decode in the current layout.
	fn migrated_registrations() -> usize {
		NotificationRegistrationByAlias::<Test>::iter().count()
	}

	fn stmt_step_weight() -> Weight {
		<() as WeightInfo>::migrate_stmt_store_allowance_step()
	}

	fn notification_step_weight() -> Weight {
		<() as WeightInfo>::migrate_notification_registration_step()
	}

	#[test]
	fn migration_records_the_current_allowances() {
		new_test_ext().execute_with(|| {
			set_up_v0();
			let mut meter = WeightMeter::new();

			assert_eq!(RecordGrantedAllowances::<Test>::step(None, &mut meter), Ok(None));

			assert_eq!(Resources::on_chain_storage_version(), 1);
			for (period, i) in V0_ENTRIES {
				assert_eq!(
					StatementStoreAllowances::<Test>::get(
						BigEndianU32::from(period),
						id_to_alias(i)
					),
					Some(crate::types::StmtStoreAllowanceEntry {
						account_id: id_to_account(100 + i),
						seq: i as u32,
						since: 10 * i,
						allowance: <Test as Config>::AccountsApiAllowance::get().into(),
					})
				);
			}
			for i in 1..=2u64 {
				assert_eq!(
					NotificationRegistrationByAlias::<Test>::get(id_to_alias(10 + i)),
					Some(crate::types::NotificationRegistration {
						account_id: id_to_account(200 + i),
						reference: NotificationReference { period: i as u32, seq: i as u8 },
						allowance: <Test as Config>::NotificationAllowance::get().into(),
					})
				);
			}
		});
	}

	#[test]
	fn migration_step_weight_covers_one_entry_or_registration() {
		new_test_ext().execute_with(|| {
			set_up_v0();

			// The two entries of period 1 come in hash order, so only their period is known.
			let mut meter = WeightMeter::with_limit(stmt_step_weight());
			let cursor = RecordGrantedAllowances::<Test>::step(None, &mut meter).unwrap();
			assert!(matches!(
				cursor,
				Some(Cursor::StmtStore(Some((period, _)))) if period == BigEndianU32::from(1u32)
			));
			assert_eq!(migrated_entries(), 1);

			let mut meter = WeightMeter::with_limit(stmt_step_weight());
			let cursor = RecordGrantedAllowances::<Test>::step(cursor, &mut meter).unwrap();
			assert!(matches!(
				cursor,
				Some(Cursor::StmtStore(Some((period, _)))) if period == BigEndianU32::from(1u32)
			));
			assert_eq!(migrated_entries(), 2);

			let mut meter = WeightMeter::with_limit(stmt_step_weight());
			let cursor = RecordGrantedAllowances::<Test>::step(cursor, &mut meter).unwrap();
			assert_eq!(
				cursor,
				Some(Cursor::StmtStore(Some((BigEndianU32::from(2u32), id_to_alias(2)))))
			);
			assert_eq!(migrated_entries(), 3);

			let mut meter = WeightMeter::with_limit(stmt_step_weight());
			let cursor = RecordGrantedAllowances::<Test>::step(cursor, &mut meter).unwrap();
			assert_eq!(cursor, Some(Cursor::Notification(None)));
			assert_eq!(migrated_registrations(), 0);

			let mut meter = WeightMeter::with_limit(notification_step_weight());
			let cursor = RecordGrantedAllowances::<Test>::step(cursor, &mut meter).unwrap();
			assert!(matches!(cursor, Some(Cursor::Notification(Some(_)))));
			assert_eq!(migrated_registrations(), 1);

			let mut meter = WeightMeter::with_limit(notification_step_weight());
			let cursor = RecordGrantedAllowances::<Test>::step(cursor, &mut meter).unwrap();
			assert!(matches!(cursor, Some(Cursor::Notification(Some(_)))));
			assert_eq!(migrated_registrations(), 2);
			assert_eq!(Resources::on_chain_storage_version(), 0);

			let mut meter = WeightMeter::with_limit(notification_step_weight());
			assert_eq!(RecordGrantedAllowances::<Test>::step(cursor, &mut meter), Ok(None));
			assert_eq!(Resources::on_chain_storage_version(), 1);
		});
	}

	#[test]
	fn migration_step_requires_the_weight_of_one_entry_or_registration() {
		new_test_ext().execute_with(|| {
			set_up_v0();

			let required = stmt_step_weight();
			let mut meter =
				WeightMeter::with_limit(required.saturating_sub(Weight::from_parts(1, 0)));
			assert_eq!(
				RecordGrantedAllowances::<Test>::step(None, &mut meter),
				Err(SteppedMigrationError::InsufficientWeight { required })
			);

			let required = notification_step_weight();
			let mut meter =
				WeightMeter::with_limit(required.saturating_sub(Weight::from_parts(1, 0)));
			assert_eq!(
				RecordGrantedAllowances::<Test>::step(Some(Cursor::Notification(None)), &mut meter),
				Err(SteppedMigrationError::InsufficientWeight { required })
			);
			assert_eq!(migrated_entries(), 0);
			assert_eq!(migrated_registrations(), 0);
		});
	}

	#[test]
	fn migration_completes_on_empty_maps() {
		new_test_ext().execute_with(|| {
			StorageVersion::new(0).put::<Resources>();

			let mut meter = WeightMeter::with_limit(stmt_step_weight());
			let cursor = RecordGrantedAllowances::<Test>::step(None, &mut meter).unwrap();
			assert_eq!(cursor, Some(Cursor::Notification(None)));
			assert_eq!(Resources::on_chain_storage_version(), 0);

			let mut meter = WeightMeter::with_limit(notification_step_weight());
			assert_eq!(RecordGrantedAllowances::<Test>::step(cursor, &mut meter), Ok(None));
			assert_eq!(Resources::on_chain_storage_version(), 1);
		});
	}

	#[test]
	fn migration_records_registrations_without_entries() {
		new_test_ext().execute_with(|| {
			seed_v0_registrations();
			StorageVersion::new(0).put::<Resources>();
			let mut meter = WeightMeter::new();

			assert_eq!(RecordGrantedAllowances::<Test>::step(None, &mut meter), Ok(None));

			assert_eq!(migrated_registrations(), 2);
			assert_eq!(Resources::on_chain_storage_version(), 1);
		});
	}

	#[test]
	fn migration_records_entries_without_registrations() {
		new_test_ext().execute_with(|| {
			seed_v0_entries();
			StorageVersion::new(0).put::<Resources>();
			let mut meter = WeightMeter::new();

			assert_eq!(RecordGrantedAllowances::<Test>::step(None, &mut meter), Ok(None));

			assert_eq!(migrated_entries(), V0_ENTRIES.len());
			assert_eq!(Resources::on_chain_storage_version(), 1);
		});
	}

	#[test]
	fn migration_skips_a_chain_past_version_0() {
		new_test_ext().execute_with(|| {
			set_up_v0();
			StorageVersion::new(1).put::<Resources>();
			let mut meter = WeightMeter::with_limit(stmt_step_weight());

			assert_eq!(RecordGrantedAllowances::<Test>::step(None, &mut meter), Ok(None));

			assert_eq!(meter.consumed(), Weight::zero());
			assert_eq!(migrated_entries(), 0);
			assert_eq!(migrated_registrations(), 0);
		});
	}

	/// Sets up version 0 state, takes the pre-upgrade state and runs the migration to completion.
	#[cfg(feature = "try-runtime")]
	fn migrate_with_pre_upgrade_state() -> Vec<u8> {
		set_up_v0();
		let state = RecordGrantedAllowances::<Test>::pre_upgrade().unwrap();
		let mut meter = WeightMeter::new();
		assert_eq!(RecordGrantedAllowances::<Test>::step(None, &mut meter), Ok(None));
		state
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_accept_a_complete_migration() {
		new_test_ext().execute_with(|| {
			let state = migrate_with_pre_upgrade_state();

			assert_ok!(RecordGrantedAllowances::<Test>::post_upgrade(state));
		});
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_reject_a_lost_entry() {
		new_test_ext().execute_with(|| {
			let state = migrate_with_pre_upgrade_state();
			StatementStoreAllowances::<Test>::remove(BigEndianU32::from(1u32), id_to_alias(1));

			assert_eq!(
				RecordGrantedAllowances::<Test>::post_upgrade(state),
				Err("the migration must keep every statement store allowance entry".into())
			);
		});
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_reject_a_lost_registration() {
		new_test_ext().execute_with(|| {
			let state = migrate_with_pre_upgrade_state();
			NotificationRegistrationByAlias::<Test>::remove(id_to_alias(11));

			assert_eq!(
				RecordGrantedAllowances::<Test>::post_upgrade(state),
				Err("the migration must keep every notification registration".into())
			);
		});
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_reject_an_entry_without_an_allowance() {
		new_test_ext().execute_with(|| {
			let state = migrate_with_pre_upgrade_state();
			v0::StatementStoreAllowances::<Test>::insert(
				BigEndianU32::from(1u32),
				id_to_alias(1),
				v0::StmtStoreAllowanceEntry { account_id: id_to_account(101), seq: 1, since: 10 },
			);

			assert_eq!(
				RecordGrantedAllowances::<Test>::post_upgrade(state),
				Err("a statement store allowance entry must decode with its allowance".into())
			);
		});
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_reject_a_registration_without_an_allowance() {
		new_test_ext().execute_with(|| {
			let state = migrate_with_pre_upgrade_state();
			v0::NotificationRegistrationByAlias::<Test>::insert(
				id_to_alias(11),
				v0::NotificationRegistration {
					account_id: id_to_account(201),
					reference: NotificationReference { period: 1, seq: 1 },
				},
			);

			assert_eq!(
				RecordGrantedAllowances::<Test>::post_upgrade(state),
				Err("a notification registration must decode with its allowance".into())
			);
		});
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_reject_a_changed_accounts_api_allowance() {
		new_test_ext().execute_with(|| {
			let state = migrate_with_pre_upgrade_state();
			let raised = <Test as Config>::AccountsApiAllowance::get()
				.saturating_add(StatementAllowance { max_size: 1, max_count: 1 });
			AccountsApiAllowance::set(&raised);

			assert_eq!(
				RecordGrantedAllowances::<Test>::post_upgrade(state),
				Err("a statement store allowance entry must keep its fields and record the \
				     accounts API allowance"
					.into())
			);
		});
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_reject_a_changed_notification_allowance() {
		new_test_ext().execute_with(|| {
			let state = migrate_with_pre_upgrade_state();
			let raised = <Test as Config>::NotificationAllowance::get()
				.saturating_add(StatementAllowance { max_size: 1, max_count: 1 });
			NotificationAllowance::set(&raised);

			assert_eq!(
				RecordGrantedAllowances::<Test>::post_upgrade(state),
				Err("a notification registration must keep its fields and record the \
				     notification allowance"
					.into())
			);
		});
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_reject_a_wrong_storage_version() {
		new_test_ext().execute_with(|| {
			let state = migrate_with_pre_upgrade_state();
			StorageVersion::new(0).put::<Resources>();

			assert_eq!(
				RecordGrantedAllowances::<Test>::post_upgrade(state),
				Err("the storage version must be 1 after the migration".into())
			);
		});
	}

	#[test]
	#[cfg(feature = "try-runtime")]
	fn try_runtime_checks_skip_a_migrated_chain() {
		new_test_ext().execute_with(|| {
			set_up_v0();
			StorageVersion::new(1).put::<Resources>();

			let state = RecordGrantedAllowances::<Test>::pre_upgrade().unwrap();
			let mut meter = WeightMeter::new();
			assert_eq!(RecordGrantedAllowances::<Test>::step(None, &mut meter), Ok(None));
			assert_ok!(RecordGrantedAllowances::<Test>::post_upgrade(state));

			assert_eq!(migrated_entries(), 0);
			assert_eq!(migrated_registrations(), 0);
		});
	}
}
