// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Polkadot.

// Polkadot is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Polkadot is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Polkadot.  If not, see <http://www.gnu.org/licenses/>.

//! Tests that run XCM messages through the real message queue, `ProcessXcmMessage` and
//! `XcmExecutor`.

use crate::mock::*;
use codec::Encode;
use frame_support::{
	assert_ok,
	traits::{EnqueueMessage, ServiceQueues},
	weights::Weight,
	BoundedSlice,
};
use polkadot_parachain_primitives::primitives::Id as ParaId;
use sp_runtime::traits::AccountIdConversion;
use xcm::{prelude::*, VersionedXcm};
use xcm_executor::traits::WeightBounds;

const ALICE: AccountId = AccountId::new([0u8; 32]);
const BOB: AccountId = AccountId::new([1u8; 32]);
const SENDER_PARA_ID: u32 = 2000;
const INITIAL_BALANCE: u128 = 100_000;
const TRANSFER_AMOUNT: u128 = 10_000;
/// Enough weight to execute the message enqueued by [`enqueue_overweight_payment_to_bob`].
const EXECUTE_OVERWEIGHT_LIMIT: Weight = Weight::from_parts(1_000_000, 1_000_000);

fn sender_origin() -> Junction {
	Parachain(SENDER_PARA_ID)
}

fn new_test_ext() -> sp_io::TestExternalities {
	new_test_ext_with_balances(vec![
		(ALICE, INITIAL_BALANCE),
		(BOB, INITIAL_BALANCE),
		(ParaId::from(SENDER_PARA_ID).into_account_truncating(), INITIAL_BALANCE),
	])
}

/// Enqueues a message from the sender parachain that pays BOB from the parachain's sovereign
/// account, and services the queue with too little weight, so the message is marked as
/// permanently overweight.
fn enqueue_overweight_payment_to_bob() {
	let message = Xcm::<RuntimeCall>(vec![
		WithdrawAsset((Here, TRANSFER_AMOUNT).into()),
		buy_execution((Here, TRANSFER_AMOUNT)),
		DepositAsset {
			assets: AllCounted(1).into(),
			beneficiary: AccountId32 { network: None, id: BOB.into() }.into(),
		},
	]);
	let encoded = VersionedXcm::from(message).encode();
	<MessageQueue as EnqueueMessage<Junction>>::enqueue_message(
		BoundedSlice::truncate_from(&encoded[..]),
		sender_origin(),
	);

	// Each instruction weighs `BaseXcmWeight`, so this is less than the message needs.
	MessageQueue::service_queues(BaseXcmWeight::get());

	assert!(all_events().iter().any(|event| matches!(
		event,
		RuntimeEvent::MessageQueue(pallet_message_queue::Event::OverweightEnqueued { .. })
	)));
	assert_eq!(Balances::free_balance(BOB), INITIAL_BALANCE);
}

fn execute_overweight_call() -> RuntimeCall {
	RuntimeCall::MessageQueue(pallet_message_queue::Call::execute_overweight {
		message_origin: sender_origin(),
		page: 0,
		index: 0,
		weight_limit: EXECUTE_OVERWEIGHT_LIMIT,
	})
}

/// Wraps `call` in `depth` nested `XcmPallet::execute` calls, each of which `Transact`s the next.
///
/// A failed `Transact` only sets the transact status. With `expect_success`, every level also
/// expects its `Transact` to succeed, so a failure at any level fails the outermost call.
fn nest_in_execute(call: RuntimeCall, depth: u32, expect_success: bool) -> RuntimeCall {
	(0..depth).fold(call, |call, _| {
		let mut message = Xcm(vec![Transact {
			origin_kind: OriginKind::SovereignAccount,
			call: call.encode().into(),
			fallback_max_weight: None,
		}]);
		if expect_success {
			message.inner_mut().push(ExpectTransactStatus(MaybeErrorCode::Success));
		}
		let max_weight =
			<XcmConfig as xcm_executor::Config>::Weigher::weight(&mut message, Weight::MAX)
				.expect("message can be weighed; qed");
		RuntimeCall::XcmPallet(crate::Call::execute {
			message: Box::new(VersionedXcm::from(message)),
			max_weight,
		})
	})
}

fn dispatch_as_alice(
	call: RuntimeCall,
) -> sp_runtime::DispatchResultWithInfo<sp_runtime::traits::PostDispatchInfoOf<RuntimeCall>> {
	use sp_runtime::traits::Dispatchable;
	call.dispatch(RuntimeOrigin::signed(ALICE))
}

#[test]
fn overweight_message_executes_through_nested_execute() {
	new_test_ext().execute_with(|| {
		enqueue_overweight_payment_to_bob();

		assert_ok!(dispatch_as_alice(nest_in_execute(execute_overweight_call(), 1, true)));

		assert!(Balances::free_balance(BOB) > INITIAL_BALANCE);
		assert!(all_events().iter().any(|event| matches!(
			event,
			RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed {
				success: true,
				..
			})
		)));
	});
}

/// Executing an overweight message from deep enough inside nested XCM executions hits the
/// recursion limit before its first instruction runs. The message must stay in the queue
/// instead of being dropped unexecuted.
#[test]
fn recursion_limit_does_not_drop_overweight_message() {
	new_test_ext().execute_with(|| {
		enqueue_overweight_payment_to_bob();

		// The overweight message hits the recursion limit, so the innermost `execute_overweight`
		// fails. A failed `Transact` only sets the transact status, so the outer call succeeds.
		assert_ok!(dispatch_as_alice(nest_in_execute(
			execute_overweight_call(),
			xcm::RECURSION_LIMIT as u32,
			false,
		)));
		assert_eq!(Balances::free_balance(BOB), INITIAL_BALANCE);

		// The message is still in the queue and can be executed later.
		assert_ok!(MessageQueue::execute_overweight(
			RuntimeOrigin::signed(ALICE),
			sender_origin(),
			0,
			0,
			EXECUTE_OVERWEIGHT_LIMIT,
		));
		assert!(Balances::free_balance(BOB) > INITIAL_BALANCE);
	});
}

/// Hitting the recursion limit makes `execute_overweight` fail with `TemporarilyUnprocessable`.
/// The innermost execution expects exactly that error and every outer one expects success, so
/// the outer call succeeds only if `execute_overweight` failed that way.
#[test]
fn recursion_limit_makes_overweight_message_temporarily_unprocessable() {
	new_test_ext().execute_with(|| {
		enqueue_overweight_payment_to_bob();

		let expected_error: sp_runtime::DispatchError =
			pallet_message_queue::Error::<Test>::TemporarilyUnprocessable.into();
		let mut innermost = Xcm(vec![
			Transact {
				origin_kind: OriginKind::SovereignAccount,
				call: execute_overweight_call().encode().into(),
				fallback_max_weight: None,
			},
			ExpectTransactStatus(expected_error.encode().into()),
		]);
		let max_weight =
			<XcmConfig as xcm_executor::Config>::Weigher::weight(&mut innermost, Weight::MAX)
				.expect("message can be weighed; qed");
		let innermost = RuntimeCall::XcmPallet(crate::Call::execute {
			message: Box::new(VersionedXcm::from(innermost)),
			max_weight,
		});

		assert_ok!(dispatch_as_alice(nest_in_execute(
			innermost,
			xcm::RECURSION_LIMIT as u32 - 1,
			true
		)));

		// The failed `execute_overweight` dispatch also rolled back its own `ProcessingFailed`
		// event.
		assert!(!all_events().iter().any(|event| matches!(
			event,
			RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed { .. })
		)));
		assert_eq!(Balances::free_balance(BOB), INITIAL_BALANCE);

		// The message is still in the queue and can be executed later.
		assert_ok!(MessageQueue::execute_overweight(
			RuntimeOrigin::signed(ALICE),
			sender_origin(),
			0,
			0,
			EXECUTE_OVERWEIGHT_LIMIT,
		));
		assert!(Balances::free_balance(BOB) > INITIAL_BALANCE);
	});
}
