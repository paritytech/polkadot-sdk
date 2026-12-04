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

// Tests for Utility Pallet

#![cfg(test)]

use super::*;

use crate as utility;
use frame_support::{
	assert_err_ignore_postinfo, assert_noop, assert_ok, derive_impl,
	dispatch::{extract_actual_weight, DispatchErrorWithPostInfo, Pays},
	parameter_types, storage,
	traits::{ConstU64, Contains},
	weights::Weight,
};
use frame_system::EnsureRoot;
use pallet_collective::{EnsureProportionAtLeast, Instance1};
use sp_runtime::{
	traits::{BadOrigin, Dispatchable},
	BuildStorage, DispatchError, TokenError,
};

type BlockNumber = u64;

// example module to test behaviors.
#[frame_support::pallet(dev_mode)]
pub mod example {
	use frame_support::{dispatch::WithPostDispatchInfo, pallet_prelude::*};
	use frame_system::pallet_prelude::*;

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	#[pallet::config]
	pub trait Config: frame_system::Config {}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		#[pallet::call_index(0)]
		#[pallet::weight(*_weight)]
		pub fn noop(_origin: OriginFor<T>, _weight: Weight) -> DispatchResult {
			Ok(())
		}

		#[pallet::call_index(1)]
		#[pallet::weight(*_start_weight)]
		pub fn foobar(
			origin: OriginFor<T>,
			err: bool,
			_start_weight: Weight,
			end_weight: Option<Weight>,
		) -> DispatchResultWithPostInfo {
			ensure_signed(origin)?;
			if err {
				let error: DispatchError = "The cake is a lie.".into();
				if let Some(weight) = end_weight {
					Err(error.with_weight(weight))
				} else {
					Err(error)?
				}
			} else {
				Ok(end_weight.into())
			}
		}

		#[pallet::call_index(2)]
		#[pallet::weight(0)]
		pub fn big_variant(_origin: OriginFor<T>, _arg: [u8; 400]) -> DispatchResult {
			Ok(())
		}

		/// Does nothing, and counts in [`super::WeighCount`] how many times it is weighed.
		#[pallet::call_index(3)]
		#[pallet::weight({
			super::WeighCount::set(super::WeighCount::get() + 1);
			Weight::from_parts(10, 0)
		})]
		pub fn counted(_origin: OriginFor<T>) -> DispatchResult {
			Ok(())
		}
	}
}

parameter_types! {
	/// How many times `example::counted` has been weighed.
	pub static WeighCount: u32 = 0;
}

mod mock_democracy {
	pub use pallet::*;
	#[frame_support::pallet(dev_mode)]
	pub mod pallet {
		use frame_support::pallet_prelude::*;
		use frame_system::pallet_prelude::*;

		#[pallet::pallet]
		pub struct Pallet<T>(_);

		#[pallet::config]
		pub trait Config: frame_system::Config + Sized {
			#[allow(deprecated)]
			type RuntimeEvent: From<Event<Self>>
				+ IsType<<Self as frame_system::Config>::RuntimeEvent>;
			type ExternalMajorityOrigin: EnsureOrigin<Self::RuntimeOrigin>;
		}

		#[pallet::call]
		impl<T: Config> Pallet<T> {
			#[pallet::call_index(3)]
			#[pallet::weight(0)]
			pub fn external_propose_majority(origin: OriginFor<T>) -> DispatchResult {
				T::ExternalMajorityOrigin::ensure_origin(origin)?;
				Self::deposit_event(Event::<T>::ExternalProposed);
				Ok(())
			}
		}

		#[pallet::event]
		#[pallet::generate_deposit(pub(super) fn deposit_event)]
		pub enum Event<T: Config> {
			ExternalProposed,
		}
	}
}

type Block = frame_system::mocking::MockBlock<Test>;

frame_support::construct_runtime!(
	pub enum Test
	{
		System: frame_system,
		Timestamp: pallet_timestamp,
		Balances: pallet_balances,
		RootTesting: pallet_root_testing,
		Council: pallet_collective::<Instance1>,
		Utility: utility,
		Example: example,
		Democracy: mock_democracy,
	}
);

parameter_types! {
	pub BlockWeights: frame_system::limits::BlockWeights =
		frame_system::limits::BlockWeights::simple_max(Weight::MAX);
}
#[derive_impl(frame_system::config_preludes::TestDefaultConfig)]
impl frame_system::Config for Test {
	type BaseCallFilter = TestBaseCallFilter;
	type BlockWeights = BlockWeights;
	type Block = Block;
	type AccountData = pallet_balances::AccountData<u64>;
}

#[derive_impl(pallet_balances::config_preludes::TestDefaultConfig)]
impl pallet_balances::Config for Test {
	type AccountStore = System;
}

impl pallet_root_testing::Config for Test {
	type RuntimeEvent = RuntimeEvent;
}

impl pallet_timestamp::Config for Test {
	type Moment = u64;
	type OnTimestampSet = ();
	type MinimumPeriod = ConstU64<3>;
	type WeightInfo = ();
}

const MOTION_DURATION_IN_BLOCKS: BlockNumber = 3;
parameter_types! {
	pub const MultisigDepositBase: u64 = 1;
	pub const MultisigDepositFactor: u64 = 1;
	pub const MaxSignatories: u32 = 3;
	pub const MotionDuration: BlockNumber = MOTION_DURATION_IN_BLOCKS;
	pub const MaxProposals: u32 = 100;
	pub const MaxMembers: u32 = 100;
	pub MaxProposalWeight: Weight = sp_runtime::Perbill::from_percent(50) * BlockWeights::get().max_block;
}

type CouncilCollective = pallet_collective::Instance1;
impl pallet_collective::Config<CouncilCollective> for Test {
	type RuntimeOrigin = RuntimeOrigin;
	type Proposal = RuntimeCall;
	type RuntimeEvent = RuntimeEvent;
	type MotionDuration = MotionDuration;
	type MaxProposals = MaxProposals;
	type MaxMembers = MaxMembers;
	type DefaultVote = pallet_collective::PrimeDefaultVote;
	type WeightInfo = ();
	type SetMembersOrigin = frame_system::EnsureRoot<Self::AccountId>;
	type MaxProposalWeight = MaxProposalWeight;
	type DisapproveOrigin = EnsureRoot<Self::AccountId>;
	type KillOrigin = EnsureRoot<Self::AccountId>;
	type Consideration = ();
}

impl example::Config for Test {}

pub struct TestBaseCallFilter;
impl Contains<RuntimeCall> for TestBaseCallFilter {
	fn contains(c: &RuntimeCall) -> bool {
		match *c {
			// Transfer works. Use `transfer_keep_alive` for a call that doesn't pass the filter.
			RuntimeCall::Balances(pallet_balances::Call::transfer_allow_death { .. }) => true,
			RuntimeCall::Utility(_) => true,
			// For benchmarking, this acts as a noop call
			RuntimeCall::System(frame_system::Call::remark { .. }) => true,
			// For tests
			RuntimeCall::Example(_) => true,
			// For council origin tests.
			RuntimeCall::Democracy(_) => true,
			_ => false,
		}
	}
}
impl mock_democracy::Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type ExternalMajorityOrigin = EnsureProportionAtLeast<u64, Instance1, 3, 4>;
}
impl Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type RuntimeCall = RuntimeCall;
	type PalletsOrigin = OriginCaller;
	type WeightInfo = ();
}

type ExampleCall = example::Call<Test>;
type UtilityCall = crate::Call<Test>;

use frame_system::Call as SystemCall;
use pallet_balances::Call as BalancesCall;
use pallet_root_testing::Call as RootTestingCall;
use pallet_timestamp::Call as TimestampCall;

pub fn new_test_ext() -> sp_io::TestExternalities {
	let mut t = frame_system::GenesisConfig::<Test>::default().build_storage().unwrap();
	pallet_balances::GenesisConfig::<Test> {
		balances: vec![(1, 10), (2, 10), (3, 10), (4, 10), (5, 2)],
		..Default::default()
	}
	.assimilate_storage(&mut t)
	.unwrap();

	pallet_collective::GenesisConfig::<Test, Instance1> {
		members: vec![1, 2, 3],
		phantom: Default::default(),
	}
	.assimilate_storage(&mut t)
	.unwrap();

	let mut ext = sp_io::TestExternalities::new(t);
	ext.execute_with(|| System::set_block_number(1));
	ext
}

fn call_transfer(dest: u64, value: u64) -> RuntimeCall {
	RuntimeCall::Balances(BalancesCall::transfer_allow_death { dest, value })
}

fn call_foobar(err: bool, start_weight: Weight, end_weight: Option<Weight>) -> RuntimeCall {
	RuntimeCall::Example(ExampleCall::foobar { err, start_weight, end_weight })
}

fn utility_events() -> Vec<Event> {
	System::events()
		.into_iter()
		.map(|r| r.event)
		.filter_map(|e| if let RuntimeEvent::Utility(inner) = e { Some(inner) } else { None })
		.collect()
}

#[test]
fn as_derivative_works() {
	new_test_ext().execute_with(|| {
		let sub_1_0 = derivative_account_id(1, 0);
		assert_ok!(Balances::transfer_allow_death(RuntimeOrigin::signed(1), sub_1_0, 5));
		assert_err_ignore_postinfo!(
			Utility::as_derivative(RuntimeOrigin::signed(1), 1, Box::new(call_transfer(6, 3)),),
			TokenError::FundsUnavailable,
		);
		assert_ok!(Utility::as_derivative(
			RuntimeOrigin::signed(1),
			0,
			Box::new(call_transfer(2, 3)),
		));
		assert_eq!(Balances::free_balance(sub_1_0), 2);
		assert_eq!(Balances::free_balance(2), 13);
	});
}

#[test]
fn as_derivative_handles_weight_refund() {
	new_test_ext().execute_with(|| {
		let start_weight = Weight::from_parts(100, 0);
		let end_weight = Weight::from_parts(75, 0);
		let diff = start_weight - end_weight;

		// Full weight when ok
		let inner_call = call_foobar(false, start_weight, None);
		let call = RuntimeCall::Utility(UtilityCall::as_derivative {
			index: 0,
			call: Box::new(inner_call),
		});
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight);

		// Refund weight when ok
		let inner_call = call_foobar(false, start_weight, Some(end_weight));
		let call = RuntimeCall::Utility(UtilityCall::as_derivative {
			index: 0,
			call: Box::new(inner_call),
		});
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		// Diff is refunded
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight - diff);

		// Full weight when err
		let inner_call = call_foobar(true, start_weight, None);
		let call = RuntimeCall::Utility(UtilityCall::as_derivative {
			index: 0,
			call: Box::new(inner_call),
		});
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_noop!(
			result,
			DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo {
					// The inner call reports no weight, so neither does this call: the weight
					// charged before dispatch stands and no weight is refunded.
					actual_weight: None,
					pays_fee: Pays::Yes,
				},
				error: DispatchError::Other("The cake is a lie."),
			}
		);
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight);

		// Refund weight when err
		let inner_call = call_foobar(true, start_weight, Some(end_weight));
		let call = RuntimeCall::Utility(UtilityCall::as_derivative {
			index: 0,
			call: Box::new(inner_call),
		});
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_noop!(
			result,
			DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo {
					// Diff is refunded
					actual_weight: Some(info.call_weight - diff),
					pays_fee: Pays::Yes,
				},
				error: DispatchError::Other("The cake is a lie."),
			}
		);
	});
}

#[test]
fn as_derivative_filters() {
	new_test_ext().execute_with(|| {
		assert_err_ignore_postinfo!(
			Utility::as_derivative(
				RuntimeOrigin::signed(1),
				1,
				Box::new(RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
					dest: 2,
					value: 1
				})),
			),
			DispatchError::from(frame_system::Error::<Test>::CallFiltered),
		);
	});
}

#[test]
fn batch_with_root_works() {
	new_test_ext().execute_with(|| {
		let k = b"a".to_vec();
		let call = RuntimeCall::System(frame_system::Call::set_storage {
			items: vec![(k.clone(), k.clone())],
		});
		assert!(!TestBaseCallFilter::contains(&call));
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_ok!(Utility::batch(
			RuntimeOrigin::root(),
			vec![
				RuntimeCall::Balances(BalancesCall::force_transfer {
					source: 1,
					dest: 2,
					value: 5
				}),
				RuntimeCall::Balances(BalancesCall::force_transfer {
					source: 1,
					dest: 2,
					value: 5
				}),
				call, // Check filters are correctly bypassed
			]
		));
		assert_eq!(Balances::free_balance(1), 0);
		assert_eq!(Balances::free_balance(2), 20);
		assert_eq!(storage::unhashed::get_raw(&k), Some(k));
	});
}

#[test]
fn batch_with_signed_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_ok!(Utility::batch(
			RuntimeOrigin::signed(1),
			vec![call_transfer(2, 5), call_transfer(2, 5)]
		),);
		assert_eq!(Balances::free_balance(1), 0);
		assert_eq!(Balances::free_balance(2), 20);
	});
}

#[test]
fn batch_with_signed_filters() {
	new_test_ext().execute_with(|| {
		assert_ok!(Utility::batch(
			RuntimeOrigin::signed(1),
			vec![RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
				dest: 2,
				value: 1
			})]
		),);
		System::assert_last_event(
			utility::Event::BatchInterrupted {
				index: 0,
				error: frame_system::Error::<Test>::CallFiltered.into(),
			}
			.into(),
		);
	});
}

#[test]
fn batch_early_exit_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_ok!(Utility::batch(
			RuntimeOrigin::signed(1),
			vec![call_transfer(2, 5), call_transfer(2, 10), call_transfer(2, 5),]
		),);
		assert_eq!(Balances::free_balance(1), 5);
		assert_eq!(Balances::free_balance(2), 15);
	});
}

#[test]
fn batch_weight_calculation_doesnt_overflow() {
	use sp_runtime::Perbill;
	new_test_ext().execute_with(|| {
		let big_call = RuntimeCall::RootTesting(RootTestingCall::fill_block {
			ratio: Perbill::from_percent(50),
		});
		assert_eq!(big_call.get_dispatch_info().call_weight, Weight::MAX / 2);

		// 3 * 50% saturates to 100%
		let batch_call = RuntimeCall::Utility(crate::Call::batch {
			calls: vec![big_call.clone(), big_call.clone(), big_call.clone()],
		});

		assert_eq!(batch_call.get_dispatch_info().call_weight, Weight::MAX);
	});
}

#[test]
fn empty_batch_is_normal_dispatch_class() {
	new_test_ext().execute_with(|| {
		let batch_call = RuntimeCall::Utility(crate::Call::batch { calls: vec![] });
		assert_eq!(
			batch_call.get_dispatch_info().class,
			frame_support::dispatch::DispatchClass::Normal
		);

		let batch_all_call = RuntimeCall::Utility(crate::Call::batch_all { calls: vec![] });
		assert_eq!(
			batch_all_call.get_dispatch_info().class,
			frame_support::dispatch::DispatchClass::Normal
		);

		let force_batch_call = RuntimeCall::Utility(crate::Call::force_batch { calls: vec![] });
		assert_eq!(
			force_batch_call.get_dispatch_info().class,
			frame_support::dispatch::DispatchClass::Normal
		);
	});
}

#[test]
fn batch_handles_weight_refund() {
	new_test_ext().execute_with(|| {
		let start_weight = Weight::from_parts(100, 0);
		let end_weight = Weight::from_parts(75, 0);
		let diff = start_weight - end_weight;
		let batch_len = 4;

		// Full weight when ok
		let inner_call = call_foobar(false, start_weight, None);
		let batch_calls = vec![inner_call; batch_len as usize];
		let call = RuntimeCall::Utility(UtilityCall::batch { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight);

		// Refund weight when ok
		let inner_call = call_foobar(false, start_weight, Some(end_weight));
		let batch_calls = vec![inner_call; batch_len as usize];
		let call = RuntimeCall::Utility(UtilityCall::batch { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		// Diff is refunded
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight - diff * batch_len);

		// Full weight when err
		let good_call = call_foobar(false, start_weight, None);
		let bad_call = call_foobar(true, start_weight, None);
		let batch_calls = vec![good_call, bad_call];
		let call = RuntimeCall::Utility(UtilityCall::batch { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		System::assert_last_event(
			utility::Event::BatchInterrupted { index: 1, error: DispatchError::Other("") }.into(),
		);
		// No weight is refunded
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight);

		// Refund weight when err
		let good_call = call_foobar(false, start_weight, Some(end_weight));
		let bad_call = call_foobar(true, start_weight, Some(end_weight));
		let batch_calls = vec![good_call, bad_call];
		let batch_len = batch_calls.len() as u64;
		let call = RuntimeCall::Utility(UtilityCall::batch { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		System::assert_last_event(
			utility::Event::BatchInterrupted { index: 1, error: DispatchError::Other("") }.into(),
		);
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight - diff * batch_len);

		// Partial batch completion
		let good_call = call_foobar(false, start_weight, Some(end_weight));
		let bad_call = call_foobar(true, start_weight, Some(end_weight));
		let batch_calls = vec![good_call, bad_call.clone(), bad_call];
		let call = RuntimeCall::Utility(UtilityCall::batch { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		System::assert_last_event(
			utility::Event::BatchInterrupted { index: 1, error: DispatchError::Other("") }.into(),
		);
		assert_eq!(
			extract_actual_weight(&result, &info),
			// Real weight is 2 calls at end_weight
			<Test as Config>::WeightInfo::batch(2) + end_weight * 2,
		);
	});
}

#[test]
fn batch_all_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_ok!(Utility::batch_all(
			RuntimeOrigin::signed(1),
			vec![call_transfer(2, 5), call_transfer(2, 5)]
		),);
		assert_eq!(Balances::free_balance(1), 0);
		assert_eq!(Balances::free_balance(2), 20);
	});
}

#[test]
fn batch_all_revert() {
	new_test_ext().execute_with(|| {
		let call = call_transfer(2, 5);
		let info = call.get_dispatch_info();

		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		let batch_all_calls = RuntimeCall::Utility(crate::Call::<Test>::batch_all {
			calls: vec![call_transfer(2, 5), call_transfer(2, 10), call_transfer(2, 5)],
		});
		assert_noop!(
			batch_all_calls.dispatch(RuntimeOrigin::signed(1)),
			DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo {
					actual_weight: Some(
						<Test as Config>::WeightInfo::batch_all(2) + info.call_weight * 2
					),
					pays_fee: Pays::Yes
				},
				error: TokenError::FundsUnavailable.into(),
			}
		);
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
	});
}

#[test]
fn batch_all_handles_weight_refund() {
	new_test_ext().execute_with(|| {
		let start_weight = Weight::from_parts(100, 0);
		let end_weight = Weight::from_parts(75, 0);
		let diff = start_weight - end_weight;
		let batch_len = 4;

		// Full weight when ok
		let inner_call = call_foobar(false, start_weight, None);
		let batch_calls = vec![inner_call; batch_len as usize];
		let call = RuntimeCall::Utility(UtilityCall::batch_all { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight);

		// Refund weight when ok
		let inner_call = call_foobar(false, start_weight, Some(end_weight));
		let batch_calls = vec![inner_call; batch_len as usize];
		let call = RuntimeCall::Utility(UtilityCall::batch_all { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_ok!(result);
		// Diff is refunded
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight - diff * batch_len);

		// Full weight when err
		let good_call = call_foobar(false, start_weight, None);
		let bad_call = call_foobar(true, start_weight, None);
		let batch_calls = vec![good_call, bad_call];
		let call = RuntimeCall::Utility(UtilityCall::batch_all { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_err_ignore_postinfo!(result, "The cake is a lie.");
		// No weight is refunded
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight);

		// Refund weight when err
		let good_call = call_foobar(false, start_weight, Some(end_weight));
		let bad_call = call_foobar(true, start_weight, Some(end_weight));
		let batch_calls = vec![good_call, bad_call];
		let batch_len = batch_calls.len() as u64;
		let call = RuntimeCall::Utility(UtilityCall::batch_all { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_err_ignore_postinfo!(result, "The cake is a lie.");
		assert_eq!(extract_actual_weight(&result, &info), info.call_weight - diff * batch_len);

		// Partial batch completion
		let good_call = call_foobar(false, start_weight, Some(end_weight));
		let bad_call = call_foobar(true, start_weight, Some(end_weight));
		let batch_calls = vec![good_call, bad_call.clone(), bad_call];
		let call = RuntimeCall::Utility(UtilityCall::batch_all { calls: batch_calls });
		let info = call.get_dispatch_info();
		let result = call.dispatch(RuntimeOrigin::signed(1));
		assert_err_ignore_postinfo!(result, "The cake is a lie.");
		assert_eq!(
			extract_actual_weight(&result, &info),
			// Real weight is 2 calls at end_weight
			<Test as Config>::WeightInfo::batch_all(2) + end_weight * 2,
		);
	});
}

#[test]
fn batch_all_does_not_nest() {
	new_test_ext().execute_with(|| {
		let batch_all = RuntimeCall::Utility(UtilityCall::batch_all {
			calls: vec![call_transfer(2, 1), call_transfer(2, 1), call_transfer(2, 1)],
		});

		let info = batch_all.get_dispatch_info();

		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		// A nested batch_all call will not pass the filter, and fail with `BadOrigin`.
		assert_noop!(
			Utility::batch_all(RuntimeOrigin::signed(1), vec![batch_all.clone()]),
			DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo {
					actual_weight: Some(
						<Test as Config>::WeightInfo::batch_all(1) + info.call_weight
					),
					pays_fee: Pays::Yes
				},
				error: frame_system::Error::<Test>::CallFiltered.into(),
			}
		);

		// And for those who want to get a little fancy, we check that the filter persists across
		// other kinds of dispatch wrapping functions... in this case
		// `batch_all(batch(batch_all(..)))`
		let batch_nested = RuntimeCall::Utility(UtilityCall::batch { calls: vec![batch_all] });
		// Batch will end with `Ok`, but does not actually execute as we can see from the event
		// and balances.
		assert_ok!(Utility::batch_all(RuntimeOrigin::signed(1), vec![batch_nested]));
		System::assert_has_event(
			utility::Event::BatchInterrupted {
				index: 0,
				error: frame_system::Error::<Test>::CallFiltered.into(),
			}
			.into(),
		);
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
	});
}

#[test]
fn batch_limit() {
	new_test_ext().execute_with(|| {
		let calls = vec![RuntimeCall::System(SystemCall::remark { remark: vec![] }); 40_000];
		assert_noop!(
			Utility::batch(RuntimeOrigin::signed(1), calls.clone()),
			Error::<Test>::TooManyCalls
		);
		assert_noop!(
			Utility::batch_all(RuntimeOrigin::signed(1), calls),
			Error::<Test>::TooManyCalls
		);
	});
}

#[test]
fn force_batch_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_ok!(Utility::force_batch(
			RuntimeOrigin::signed(1),
			vec![
				call_transfer(2, 5),
				call_foobar(true, Weight::from_parts(75, 0), None),
				call_transfer(2, 10),
				call_transfer(2, 5),
			]
		));
		System::assert_last_event(utility::Event::BatchCompletedWithErrors.into());
		System::assert_has_event(
			utility::Event::ItemFailed { error: DispatchError::Other("") }.into(),
		);
		assert_eq!(Balances::free_balance(1), 0);
		assert_eq!(Balances::free_balance(2), 20);

		assert_ok!(Utility::force_batch(
			RuntimeOrigin::signed(2),
			vec![call_transfer(1, 5), call_transfer(1, 5),]
		));
		System::assert_last_event(utility::Event::BatchCompleted.into());

		assert_ok!(Utility::force_batch(RuntimeOrigin::signed(1), vec![call_transfer(2, 50),]),);
		System::assert_last_event(utility::Event::BatchCompletedWithErrors.into());
	});
}

#[test]
fn none_origin_does_not_work() {
	new_test_ext().execute_with(|| {
		assert_noop!(Utility::force_batch(RuntimeOrigin::none(), vec![]), BadOrigin);
		assert_noop!(Utility::batch(RuntimeOrigin::none(), vec![]), BadOrigin);
		assert_noop!(Utility::batch_all(RuntimeOrigin::none(), vec![]), BadOrigin);
	})
}

#[test]
fn batch_doesnt_work_with_inherents() {
	new_test_ext().execute_with(|| {
		// fails because inherents expect the origin to be none.
		assert_ok!(Utility::batch(
			RuntimeOrigin::signed(1),
			vec![RuntimeCall::Timestamp(TimestampCall::set { now: 42 }),]
		));
		System::assert_last_event(
			utility::Event::BatchInterrupted {
				index: 0,
				error: frame_system::Error::<Test>::CallFiltered.into(),
			}
			.into(),
		);
	})
}

#[test]
fn force_batch_doesnt_work_with_inherents() {
	new_test_ext().execute_with(|| {
		// fails because inherents expect the origin to be none.
		assert_ok!(Utility::force_batch(
			RuntimeOrigin::root(),
			vec![RuntimeCall::Timestamp(TimestampCall::set { now: 42 }),]
		));
		System::assert_last_event(utility::Event::BatchCompletedWithErrors.into());
	})
}

#[test]
fn batch_all_doesnt_work_with_inherents() {
	new_test_ext().execute_with(|| {
		let batch_all = RuntimeCall::Utility(UtilityCall::batch_all {
			calls: vec![RuntimeCall::Timestamp(TimestampCall::set { now: 42 })],
		});
		let info = batch_all.get_dispatch_info();

		// fails because inherents expect the origin to be none.
		assert_noop!(
			batch_all.dispatch(RuntimeOrigin::signed(1)),
			DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo {
					actual_weight: Some(info.call_weight),
					pays_fee: Pays::Yes
				},
				error: frame_system::Error::<Test>::CallFiltered.into(),
			}
		);
	})
}

#[test]
fn batch_works_with_council_origin() {
	new_test_ext().execute_with(|| {
		let proposal = RuntimeCall::Utility(UtilityCall::batch {
			calls: vec![RuntimeCall::Democracy(mock_democracy::Call::external_propose_majority {})],
		});
		let proposal_len: u32 = proposal.using_encoded(|p| p.len() as u32);
		let proposal_weight = proposal.get_dispatch_info().call_weight;
		let hash = Council::proposal_hash(&proposal, 3);

		assert_ok!(Council::propose(
			RuntimeOrigin::signed(1),
			3,
			Box::new(proposal.clone()),
			proposal_len
		));

		assert_ok!(Council::vote(RuntimeOrigin::signed(1), hash, 0, true));
		assert_ok!(Council::vote(RuntimeOrigin::signed(2), hash, 0, true));
		assert_ok!(Council::vote(RuntimeOrigin::signed(3), hash, 0, true));

		System::set_block_number(4);
		assert_ok!(Council::close(
			RuntimeOrigin::signed(4),
			hash,
			0,
			proposal_weight,
			proposal_len
		));

		System::assert_last_event(RuntimeEvent::Council(pallet_collective::Event::Executed {
			proposal_hash: hash,
			result: Ok(()),
		}));
	})
}

#[test]
fn force_batch_works_with_council_origin() {
	new_test_ext().execute_with(|| {
		let proposal = RuntimeCall::Utility(UtilityCall::force_batch {
			calls: vec![RuntimeCall::Democracy(mock_democracy::Call::external_propose_majority {})],
		});
		let proposal_len: u32 = proposal.using_encoded(|p| p.len() as u32);
		let proposal_weight = proposal.get_dispatch_info().call_weight;
		let hash = Council::proposal_hash(&proposal, 3);

		assert_ok!(Council::propose(
			RuntimeOrigin::signed(1),
			3,
			Box::new(proposal.clone()),
			proposal_len
		));

		assert_ok!(Council::vote(RuntimeOrigin::signed(1), hash, 0, true));
		assert_ok!(Council::vote(RuntimeOrigin::signed(2), hash, 0, true));
		assert_ok!(Council::vote(RuntimeOrigin::signed(3), hash, 0, true));

		System::set_block_number(4);
		assert_ok!(Council::close(
			RuntimeOrigin::signed(4),
			hash,
			0,
			proposal_weight,
			proposal_len
		));

		System::assert_last_event(RuntimeEvent::Council(pallet_collective::Event::Executed {
			proposal_hash: hash,
			result: Ok(()),
		}));
	})
}

#[test]
fn batch_all_works_with_council_origin() {
	new_test_ext().execute_with(|| {
		assert_ok!(Utility::batch_all(
			RuntimeOrigin::from(pallet_collective::RawOrigin::Members(3, 3)),
			vec![RuntimeCall::Democracy(mock_democracy::Call::external_propose_majority {})]
		));
	})
}

#[test]
fn with_weight_works() {
	new_test_ext().execute_with(|| {
		use frame_system::WeightInfo;
		let upgrade_code_call =
			Box::new(RuntimeCall::System(frame_system::Call::set_code_without_checks {
				code: vec![],
			}));
		// Weight before is max.
		assert_eq!(
			upgrade_code_call.get_dispatch_info().call_weight,
			<Test as frame_system::Config>::SystemWeightInfo::set_code()
		);
		assert_eq!(
			upgrade_code_call.get_dispatch_info().class,
			frame_support::dispatch::DispatchClass::Operational
		);

		let with_weight_call = Call::<Test>::with_weight {
			call: upgrade_code_call,
			weight: Weight::from_parts(123, 456),
		};
		// Weight after is set by Root.
		assert_eq!(with_weight_call.get_dispatch_info().call_weight, Weight::from_parts(123, 456));
		assert_eq!(
			with_weight_call.get_dispatch_info().class,
			frame_support::dispatch::DispatchClass::Operational
		);
	})
}

#[test]
fn dispatch_as_works() {
	new_test_ext().execute_with(|| {
		Balances::force_set_balance(RuntimeOrigin::root(), 666, 100).unwrap();
		assert_eq!(Balances::free_balance(666), 100);
		assert_eq!(Balances::free_balance(777), 0);
		assert_ok!(Utility::dispatch_as(
			RuntimeOrigin::root(),
			Box::new(OriginCaller::system(frame_system::RawOrigin::Signed(666))),
			Box::new(call_transfer(777, 100))
		));
		assert_eq!(Balances::free_balance(666), 0);
		assert_eq!(Balances::free_balance(777), 100);

		System::reset_events();
		assert_ok!(Utility::dispatch_as(
			RuntimeOrigin::root(),
			Box::new(OriginCaller::system(frame_system::RawOrigin::Signed(777))),
			Box::new(RuntimeCall::Timestamp(TimestampCall::set { now: 0 }))
		));
		assert_eq!(
			utility_events(),
			vec![Event::DispatchedAs { result: Err(DispatchError::BadOrigin) }]
		);
	})
}

#[test]
fn if_else_with_root_works() {
	new_test_ext().execute_with(|| {
		let k = b"a".to_vec();
		let call = RuntimeCall::System(frame_system::Call::set_storage {
			items: vec![(k.clone(), k.clone())],
		});
		assert!(!TestBaseCallFilter::contains(&call));
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_ok!(Utility::if_else(
			RuntimeOrigin::root(),
			RuntimeCall::Balances(BalancesCall::force_transfer { source: 1, dest: 2, value: 11 })
				.into(),
			call.into(),
		));
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_eq!(storage::unhashed::get_raw(&k), Some(k));
		System::assert_last_event(
			utility::Event::IfElseFallbackCalled {
				main_error: TokenError::FundsUnavailable.into(),
			}
			.into(),
		);
	});
}

#[test]
fn if_else_with_signed_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_ok!(Utility::if_else(
			RuntimeOrigin::signed(1),
			call_transfer(2, 11).into(),
			call_transfer(2, 5).into()
		));
		assert_eq!(Balances::free_balance(1), 5);
		assert_eq!(Balances::free_balance(2), 15);

		System::assert_last_event(
			utility::Event::IfElseFallbackCalled {
				main_error: TokenError::FundsUnavailable.into(),
			}
			.into(),
		);
	});
}

#[test]
fn if_else_successful_main_call() {
	new_test_ext().execute_with(|| {
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_ok!(Utility::if_else(
			RuntimeOrigin::signed(1),
			call_transfer(2, 9).into(),
			call_transfer(2, 1).into()
		));
		assert_eq!(Balances::free_balance(1), 1);
		assert_eq!(Balances::free_balance(2), 19);

		System::assert_last_event(utility::Event::IfElseMainSuccess.into());
	})
}

#[test]
fn dispatch_as_fallible_works() {
	new_test_ext().execute_with(|| {
		Balances::force_set_balance(RuntimeOrigin::root(), 666, 100).unwrap();
		assert_eq!(Balances::free_balance(666), 100);
		assert_eq!(Balances::free_balance(777), 0);
		assert_ok!(Utility::dispatch_as_fallible(
			RuntimeOrigin::root(),
			Box::new(OriginCaller::system(frame_system::RawOrigin::Signed(666))),
			Box::new(call_transfer(777, 100))
		));
		assert_eq!(Balances::free_balance(666), 0);
		assert_eq!(Balances::free_balance(777), 100);

		assert_noop!(
			Utility::dispatch_as_fallible(
				RuntimeOrigin::root(),
				Box::new(OriginCaller::system(frame_system::RawOrigin::Signed(777))),
				Box::new(RuntimeCall::Timestamp(TimestampCall::set { now: 0 }))
			),
			DispatchError::BadOrigin,
		);
	})
}

#[test]
fn if_else_failing_fallback_call() {
	new_test_ext().execute_with(|| {
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
		assert_err_ignore_postinfo!(
			Utility::if_else(
				RuntimeOrigin::signed(1),
				call_transfer(2, 11).into(),
				call_transfer(2, 11).into()
			),
			TokenError::FundsUnavailable
		);
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);
	})
}

#[test]
fn if_else_with_nested_if_else_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(Balances::free_balance(1), 10);
		assert_eq!(Balances::free_balance(2), 10);

		let main_call = call_transfer(2, 11).into();
		let fallback_call = call_transfer(2, 5).into();

		let nested_if_else_call =
			RuntimeCall::Utility(UtilityCall::if_else { main: main_call, fallback: fallback_call })
				.into();

		// Nested `if_else` call.
		assert_ok!(Utility::if_else(
			RuntimeOrigin::signed(1),
			nested_if_else_call,
			call_transfer(2, 7).into()
		));

		// inner if_else fallback is executed.
		assert_eq!(Balances::free_balance(1), 5);
		assert_eq!(Balances::free_balance(2), 15);

		// Ensure the correct event was triggered for the main call(nested if_else).
		System::assert_last_event(utility::Event::IfElseMainSuccess.into());
	});
}

fn counted_call() -> RuntimeCall {
	RuntimeCall::Example(ExampleCall::counted {})
}

/// `call` inside `levels` nested `batch` calls of one call each.
fn nest_in_batches(levels: u32, call: RuntimeCall) -> RuntimeCall {
	(0..levels)
		.fold(call, |inner, _| RuntimeCall::Utility(UtilityCall::batch { calls: vec![inner] }))
}

/// `call` inside `levels` nested `batch_all` calls of one call each.
fn nest_in_batch_alls(levels: u32, call: RuntimeCall) -> RuntimeCall {
	(0..levels)
		.fold(call, |inner, _| RuntimeCall::Utility(UtilityCall::batch_all { calls: vec![inner] }))
}

/// `call` inside `levels` nested `as_derivative` calls.
fn nest_in_derivatives(levels: u32, call: RuntimeCall) -> RuntimeCall {
	(0..levels).fold(call, |inner, _| {
		RuntimeCall::Utility(UtilityCall::as_derivative { index: 0, call: Box::new(inner) })
	})
}

const LIMIT: u32 = frame_support::dispatch::MAX_NESTED_REWEIGHING;

fn count_events(wanted: Event) -> usize {
	utility_events().into_iter().filter(|event| *event == wanted).count()
}

#[test]
fn batches_nested_beyond_the_limit_are_dispatched() {
	new_test_ext().execute_with(|| {
		for levels in [LIMIT, LIMIT + 1, 10 * LIMIT] {
			System::reset_events();
			let call = nest_in_batches(levels, call_transfer(2, 1));
			let balance = Balances::free_balance(2);
			assert_ok!(call.dispatch(RuntimeOrigin::signed(1)));
			assert_eq!(Balances::free_balance(2), balance + 1);
			assert_eq!(count_events(Event::BatchCompleted), levels as usize);
		}
	});
}

#[test]
fn batch_alls_nested_beyond_the_limit_are_dispatched() {
	new_test_ext().execute_with(|| {
		// Root can nest `batch_all`; other origins are filtered from doing so.
		let call = nest_in_batch_alls(LIMIT + 3, counted_call());
		assert_ok!(call.dispatch(RuntimeOrigin::root()));
		assert_eq!(count_events(Event::BatchCompleted), LIMIT as usize + 3);
	});
}

#[test]
fn force_batch_and_if_else_beyond_the_limit_are_dispatched() {
	new_test_ext().execute_with(|| {
		let if_else = RuntimeCall::Utility(UtilityCall::if_else {
			main: Box::new(call_foobar(true, Weight::from_parts(100, 0), None)),
			fallback: Box::new(call_transfer(2, 1)),
		});
		let force_batch = RuntimeCall::Utility(UtilityCall::force_batch { calls: vec![if_else] });
		let call = nest_in_batches(LIMIT, force_batch);
		assert_ok!(call.dispatch(RuntimeOrigin::signed(1)));
		assert_eq!(Balances::free_balance(2), 11);
		assert_eq!(count_events(Event::BatchCompleted), LIMIT as usize + 1);
	});
}

#[test]
fn only_the_outermost_batches_weigh_the_inner_call() {
	new_test_ext().execute_with(|| {
		for levels in [1, LIMIT, LIMIT + 1, 10 * LIMIT] {
			let call = nest_in_batches(levels, counted_call());
			WeighCount::set(0);
			assert_ok!(call.dispatch(RuntimeOrigin::signed(1)));
			// Each `batch` within the limit weighs the calls below it once before dispatching
			// them. The ones beyond the limit do not weigh.
			assert_eq!(WeighCount::get(), levels.min(LIMIT));
		}
	});
}

#[test]
fn batch_beyond_the_limit_reports_no_weight_unless_the_inner_calls_do() {
	new_test_ext().execute_with(|| {
		let start_weight = Weight::from_parts(100, 0);
		let end_weight = Weight::from_parts(75, 0);
		let beyond_the_limit = |call: RuntimeCall| {
			// The outer levels use up the limit, so `call` is dispatched beyond it.
			fn nested<R>(levels: u32, f: impl FnOnce() -> R) -> R {
				if levels == 0 {
					return f();
				}
				frame_support::dispatch::with_nested_reweighing(|_| nested(levels - 1, f))
			}
			nested(LIMIT, || call.dispatch(RuntimeOrigin::signed(1)))
		};
		let batch = |calls: Vec<RuntimeCall>| RuntimeCall::Utility(UtilityCall::batch { calls });
		let batch_all =
			|calls: Vec<RuntimeCall>| RuntimeCall::Utility(UtilityCall::batch_all { calls });
		let force_batch =
			|calls: Vec<RuntimeCall>| RuntimeCall::Utility(UtilityCall::force_batch { calls });
		let reporting = |err| call_foobar(err, start_weight, Some(end_weight));
		let silent = |err| call_foobar(err, start_weight, None);

		// Every inner call reports its weight: the sum is reported as within the limit.
		for wrap in [&batch as &dyn Fn(_) -> _, &batch_all, &force_batch] {
			let calls = vec![reporting(false), reporting(false)];
			let within = wrap(calls.clone()).dispatch(RuntimeOrigin::signed(1)).unwrap();
			let beyond = beyond_the_limit(wrap(calls)).unwrap();
			assert!(within.actual_weight.is_some());
			assert_eq!(beyond.actual_weight, within.actual_weight);
		}

		// One inner call reports no weight: nothing is reported, so nothing is refunded.
		for wrap in [&batch as &dyn Fn(_) -> _, &batch_all, &force_batch] {
			let post_info = beyond_the_limit(wrap(vec![reporting(false), silent(false)])).unwrap();
			assert_eq!(post_info.actual_weight, None);
		}

		// The same when the batch is cut short by a call that reports no weight.
		let post_info = beyond_the_limit(batch(vec![silent(true), silent(false)])).unwrap();
		assert_eq!(post_info.actual_weight, None);
		let error = beyond_the_limit(batch_all(vec![silent(true), silent(false)])).unwrap_err();
		assert_eq!(error.post_info.actual_weight, None);

		// `if_else` follows the same rule for the calls it dispatched.
		let if_else = |main, fallback| {
			RuntimeCall::Utility(UtilityCall::if_else {
				main: Box::new(main),
				fallback: Box::new(fallback),
			})
		};
		let post_info = beyond_the_limit(if_else(reporting(false), silent(false))).unwrap();
		assert_eq!(
			post_info.actual_weight,
			Some(<() as WeightInfo>::if_else().saturating_add(end_weight))
		);
		let post_info = beyond_the_limit(if_else(silent(false), reporting(false))).unwrap();
		assert_eq!(post_info.actual_weight, None);
		let post_info = beyond_the_limit(if_else(reporting(true), silent(false))).unwrap();
		assert_eq!(post_info.actual_weight, None);
		let error = beyond_the_limit(if_else(silent(true), reporting(true))).unwrap_err();
		assert_eq!(error.post_info.actual_weight, None);
	});
}

#[test]
fn interrupted_batch_beyond_the_limit_is_charged_its_whole_weight() {
	new_test_ext().execute_with(|| {
		let start_weight = Weight::from_parts(100, 0);
		let interrupted = || {
			let mut calls = vec![call_foobar(true, start_weight, None)];
			calls.extend((0..10).map(|_| call_foobar(false, start_weight, None)));
			RuntimeCall::Utility(UtilityCall::batch { calls })
		};
		let charged = |call: RuntimeCall| {
			let info = call.get_dispatch_info();
			let result = call.dispatch(RuntimeOrigin::signed(1));
			(extract_actual_weight(&result, &info), info.call_weight)
		};

		// Within the limit, the calls that never ran are refunded.
		let (actual, declared) = charged(nest_in_batches(LIMIT - 1, interrupted()));
		assert!(actual.ref_time() < declared.ref_time());
		assert!(declared.ref_time() - actual.ref_time() >= 10 * start_weight.ref_time());

		// Beyond it they are not: the weight charged before dispatch stands.
		for levels in [LIMIT, LIMIT + 1, 10 * LIMIT] {
			let (actual, declared) = charged(nest_in_batches(levels, interrupted()));
			assert_eq!(actual, declared);
		}
	});
}

#[test]
fn as_derivative_does_not_weigh_the_inner_call() {
	new_test_ext().execute_with(|| {
		let call = nest_in_derivatives(20, counted_call());
		WeighCount::set(0);
		assert_ok!(call.dispatch(RuntimeOrigin::signed(1)));
		assert_eq!(WeighCount::get(), 0);

		// Nor does it count towards the limit of nested re-weighing.
		let call = nest_in_derivatives(20, nest_in_batches(LIMIT, counted_call()));
		WeighCount::set(0);
		assert_ok!(call.dispatch(RuntimeOrigin::signed(1)));
		assert_eq!(WeighCount::get(), LIMIT);
	});
}

#[test]
fn as_derivative_reports_the_inner_weight() {
	new_test_ext().execute_with(|| {
		let database_weight =
			<<Test as frame_system::Config>::DbWeight as frame_support::traits::Get<
				frame_support::weights::RuntimeDbWeight,
			>>::get();
		let own_weight =
			<() as WeightInfo>::as_derivative().saturating_add(database_weight.reads_writes(1, 1));
		let end_weight = Weight::from_parts(75, 0);
		let start_weight = Weight::from_parts(100, 0);

		// The inner call reports its weight: this call adds its own.
		let post_info = Utility::as_derivative(
			RuntimeOrigin::signed(1),
			0,
			Box::new(call_foobar(false, start_weight, Some(end_weight))),
		)
		.unwrap();
		assert_eq!(post_info.actual_weight, Some(own_weight + end_weight));

		// The inner call reports no weight: neither does this call.
		let post_info = Utility::as_derivative(
			RuntimeOrigin::signed(1),
			0,
			Box::new(call_foobar(false, start_weight, None)),
		)
		.unwrap();
		assert_eq!(post_info.actual_weight, None);
	});
}

#[test]
fn with_weight_does_not_weigh_the_inner_call() {
	new_test_ext().execute_with(|| {
		let call = RuntimeCall::Utility(UtilityCall::with_weight {
			call: Box::new(counted_call()),
			weight: Weight::from_parts(123, 456),
		});
		WeighCount::set(0);
		let info = call.get_dispatch_info();
		assert_eq!(WeighCount::get(), 0);
		assert_eq!(info.call_weight, Weight::from_parts(123, 456));
		// The class is fixed, whatever the class of the inner call.
		assert_eq!(
			counted_call().get_dispatch_info().class,
			frame_support::dispatch::DispatchClass::Normal
		);
		assert_eq!(info.class, frame_support::dispatch::DispatchClass::Operational);
	});
}
