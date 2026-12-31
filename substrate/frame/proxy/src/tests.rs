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

// Tests for Proxy Pallet

#![cfg(test)]

use super::*;
use crate as proxy;
use alloc::{vec, vec::Vec};
use frame::testing_prelude::*;

type Block = frame_system::mocking::MockBlock<Test>;

// Mock pallet to control the post-dispatch info of inner calls.
#[frame::pallet(dev_mode)]
pub mod mock_pallet {
	use frame::prelude::*;

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	#[pallet::config]
	pub trait Config: frame_system::Config {}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		#[pallet::call_index(0)]
		#[pallet::weight(*declared_weight)]
		pub fn succeed(
			origin: OriginFor<T>,
			declared_weight: Weight,
			actual_weight: Option<Weight>,
		) -> DispatchResultWithPostInfo {
			ensure_signed(origin)?;
			let _ = declared_weight; // No need to check the weight witness.
			Ok(actual_weight.into())
		}

		#[pallet::call_index(1)]
		#[pallet::weight(*declared_weight)]
		pub fn fail(
			origin: OriginFor<T>,
			declared_weight: Weight,
			actual_weight: Option<Weight>,
		) -> DispatchResultWithPostInfo {
			ensure_signed(origin)?;
			let _ = declared_weight; // No need to check the weight witness.
			Err(DispatchErrorWithPostInfo {
				post_info: actual_weight.into(),
				error: DispatchError::Other("inner call failed"),
			})
		}

		#[pallet::call_index(2)]
		#[pallet::weight(Weight::zero())]
		pub fn pays_no(origin: OriginFor<T>) -> DispatchResultWithPostInfo {
			ensure_signed(origin)?;
			Ok(Pays::No.into())
		}
	}
}

construct_runtime!(
	pub struct Test {
		System: frame_system,
		Balances: pallet_balances,
		Proxy: proxy,
		Utility: pallet_utility,
		MockPallet: mock_pallet,
	}
);

#[derive_impl(frame_system::config_preludes::TestDefaultConfig)]
impl frame_system::Config for Test {
	type Block = Block;
	type BaseCallFilter = BaseFilter;
	type AccountData = pallet_balances::AccountData<u64>;
}

#[derive_impl(pallet_balances::config_preludes::TestDefaultConfig)]
impl pallet_balances::Config for Test {
	type ReserveIdentifier = [u8; 8];
	type AccountStore = System;
}

impl pallet_utility::Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type RuntimeCall = RuntimeCall;
	type PalletsOrigin = OriginCaller;
	type WeightInfo = ();
}

impl mock_pallet::Config for Test {}

#[derive(
	Copy,
	Clone,
	Eq,
	PartialEq,
	Ord,
	PartialOrd,
	Encode,
	Decode,
	DecodeWithMemTracking,
	Debug,
	MaxEncodedLen,
	scale_info::TypeInfo,
)]
pub enum ProxyType {
	Any,
	JustTransfer,
	JustUtility,
}
impl Default for ProxyType {
	fn default() -> Self {
		Self::Any
	}
}
impl frame::traits::InstanceFilter<RuntimeCall> for ProxyType {
	fn filter(&self, c: &RuntimeCall) -> bool {
		match self {
			ProxyType::Any => true,
			ProxyType::JustTransfer => {
				matches!(
					c,
					RuntimeCall::Balances(pallet_balances::Call::transfer_allow_death { .. })
				)
			},
			ProxyType::JustUtility => matches!(c, RuntimeCall::Utility { .. }),
		}
	}
	fn is_superset(&self, o: &Self) -> bool {
		self == &ProxyType::Any || self == o
	}
}
pub struct BaseFilter;
impl Contains<RuntimeCall> for BaseFilter {
	fn contains(c: &RuntimeCall) -> bool {
		match *c {
			// Remark is used as a no-op call in the benchmarking
			RuntimeCall::System(SystemCall::remark { .. }) => true,
			RuntimeCall::System(_) => false,
			_ => true,
		}
	}
}

parameter_types! {
	pub static ProxyDepositBase: u64 = 1;
	pub static ProxyDepositFactor: u64 = 1;
	pub static AnnouncementDepositBase: u64 = 1;
	pub static AnnouncementDepositFactor: u64 = 1;
}

impl Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type RuntimeCall = RuntimeCall;
	type Currency = Balances;
	type ProxyType = ProxyType;
	type ProxyDepositBase = ProxyDepositBase;
	type ProxyDepositFactor = ProxyDepositFactor;
	type MaxProxies = ConstU32<4>;
	type WeightInfo = ();
	type CallHasher = BlakeTwo256;
	type MaxPending = ConstU32<2>;
	type AnnouncementDepositBase = AnnouncementDepositBase;
	type AnnouncementDepositFactor = AnnouncementDepositFactor;
	type BlockNumberProvider = frame_system::Pallet<Test>;
}

use super::{Call as ProxyCall, Event as ProxyEvent};
use frame_system::Call as SystemCall;
use pallet_balances::{Call as BalancesCall, Error as BalancesError, Event as BalancesEvent};
use pallet_utility::{Call as UtilityCall, Event as UtilityEvent};

type SystemError = frame_system::Error<Test>;
type MockPalletCall = mock_pallet::Call<Test>;

/// Declared weight of the inner call.
const DECLARED_WEIGHT: Weight = Weight::from_parts(100, 100);
/// Weight the inner call reports as actually used.
const ACTUAL_WEIGHT: Weight = Weight::from_parts(75, 50);

pub fn new_test_ext() -> TestState {
	let mut t = frame_system::GenesisConfig::<Test>::default().build_storage().unwrap();
	pallet_balances::GenesisConfig::<Test> {
		balances: vec![(1, 10), (2, 10), (3, 10), (4, 10), (5, 3)],
		..Default::default()
	}
	.assimilate_storage(&mut t)
	.unwrap();
	let mut ext = TestState::new(t);
	ext.execute_with(|| System::set_block_number(1));
	ext
}

/// Run `test` in a fresh externality, then assert the pallet invariants hold.
fn new_test_ext_and_execute(test: impl FnOnce()) {
	new_test_ext().execute_with(|| {
		test();
		Proxy::do_try_state().expect("All invariants must hold after each test");
	});
}

/// [`new_test_ext_and_execute`] for tests ending with a stale `Proxies` deposit, which the hook
/// only warns about: one left behind by a `*Deposit*` parameter change, or by the deduplication
/// [`crate::migrations::MigrateV0ToV1`] performs without repricing.
///
/// Neither premise behind the `fuzzing` gate on that check holds in such a test, so that one error
/// is tolerated. Every other invariant is still asserted under both features.
fn new_test_ext_and_execute_with_stale_deposit(test: impl FnOnce()) {
	#[cfg(not(feature = "fuzzing"))]
	new_test_ext_and_execute(test);

	#[cfg(feature = "fuzzing")]
	new_test_ext().execute_with(|| {
		test();
		if let Err(e) = Proxy::do_try_state() {
			assert_eq!(
				e,
				TryRuntimeError::Other("Proxies deposit does not match the current parameters"),
				"All invariants but the stale deposit must hold after each test"
			);
		}
	});
}

fn last_events(n: usize) -> Vec<RuntimeEvent> {
	frame_system::Pallet::<Test>::events()
		.into_iter()
		.rev()
		.take(n)
		.rev()
		.map(|e| e.event)
		.collect()
}

fn expect_events(e: Vec<RuntimeEvent>) {
	assert_eq!(last_events(e.len()), e);
}

fn call_transfer(dest: u64, value: u64) -> RuntimeCall {
	RuntimeCall::Balances(BalancesCall::transfer_allow_death { dest, value })
}

fn call_succeed(declared_weight: Weight, actual_weight: Option<Weight>) -> RuntimeCall {
	RuntimeCall::MockPallet(MockPalletCall::succeed { declared_weight, actual_weight })
}

fn call_fail(declared_weight: Weight, actual_weight: Option<Weight>) -> RuntimeCall {
	RuntimeCall::MockPallet(MockPalletCall::fail { declared_weight, actual_weight })
}

fn call_pays_no() -> RuntimeCall {
	RuntimeCall::MockPallet(MockPalletCall::pays_no {})
}

fn call_proxy(real: u64, call: RuntimeCall) -> RuntimeCall {
	RuntimeCall::Proxy(ProxyCall::proxy {
		real,
		force_proxy_type: None,
		call: Box::new(call.into()),
	})
}

/// Announces `call` from `delegate` and returns the `proxy_announced` call executing it.
fn announce_call(delegate: u64, real: u64, call: RuntimeCall) -> RuntimeCall {
	assert_ok!(Proxy::announce(RuntimeOrigin::signed(delegate), real, BlakeTwo256::hash_of(&call)));
	RuntimeCall::Proxy(ProxyCall::proxy_announced {
		delegate,
		real,
		force_proxy_type: None,
		call: Box::new(call.into()),
	})
}

#[test]
fn announcement_works() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 1));
		System::assert_last_event(
			ProxyEvent::ProxyAdded {
				delegator: 1,
				delegatee: 3,
				proxy_type: ProxyType::Any,
				delay: 1,
			}
			.into(),
		);
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(2), 3, ProxyType::Any, 1));
		assert_eq!(Balances::reserved_balance(3), 0);

		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 1, [1; 32].into()));
		let announcements = Announcements::<Test>::get(3);
		assert_eq!(
			announcements.0,
			vec![Announcement { real: 1, call_hash: [1; 32].into(), height: 1 }]
		);
		assert_eq!(Balances::reserved_balance(3), announcements.1);

		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 2, [2; 32].into()));
		let announcements = Announcements::<Test>::get(3);
		assert_eq!(
			announcements.0,
			vec![
				Announcement { real: 1, call_hash: [1; 32].into(), height: 1 },
				Announcement { real: 2, call_hash: [2; 32].into(), height: 1 },
			]
		);
		assert_eq!(Balances::reserved_balance(3), announcements.1);

		assert_noop!(
			Proxy::announce(RuntimeOrigin::signed(3), 2, [3; 32].into()),
			Error::<Test>::TooMany
		);
	});
}

#[test]
fn remove_announcement_works() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 1));
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(2), 3, ProxyType::Any, 1));
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 1, [1; 32].into()));
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 2, [2; 32].into()));
		let e = Error::<Test>::NotFound;
		assert_noop!(Proxy::remove_announcement(RuntimeOrigin::signed(3), 1, [0; 32].into()), e);
		assert_ok!(Proxy::remove_announcement(RuntimeOrigin::signed(3), 1, [1; 32].into()));
		let announcements = Announcements::<Test>::get(3);
		assert_eq!(
			announcements.0,
			vec![Announcement { real: 2, call_hash: [2; 32].into(), height: 1 }]
		);
		assert_eq!(Balances::reserved_balance(3), announcements.1);
	});
}

#[test]
fn reject_announcement_works() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 1));
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(2), 3, ProxyType::Any, 1));
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 1, [1; 32].into()));
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 2, [2; 32].into()));
		let e = Error::<Test>::NotFound;
		assert_noop!(Proxy::reject_announcement(RuntimeOrigin::signed(1), 3, [0; 32].into()), e);
		let e = Error::<Test>::NotFound;
		assert_noop!(Proxy::reject_announcement(RuntimeOrigin::signed(4), 3, [1; 32].into()), e);
		assert_ok!(Proxy::reject_announcement(RuntimeOrigin::signed(1), 3, [1; 32].into()));
		let announcements = Announcements::<Test>::get(3);
		assert_eq!(
			announcements.0,
			vec![Announcement { real: 2, call_hash: [2; 32].into(), height: 1 }]
		);
		assert_eq!(Balances::reserved_balance(3), announcements.1);
	});
}

#[test]
fn announcer_must_be_proxy() {
	new_test_ext_and_execute(|| {
		assert_noop!(
			Proxy::announce(RuntimeOrigin::signed(2), 1, H256::zero()),
			Error::<Test>::NotProxy
		);
	});
}

#[test]
fn calling_proxy_doesnt_remove_announcement() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));

		let call = Box::new(call_transfer(6, 1));
		let call_hash = BlakeTwo256::hash_of(&call);

		assert_ok!(Proxy::announce(RuntimeOrigin::signed(2), 1, call_hash));
		assert_ok!(Proxy::proxy(RuntimeOrigin::signed(2), 1, None, Box::new((*call).into())));

		// The announcement is not removed by calling proxy.
		let announcements = Announcements::<Test>::get(2);
		assert_eq!(announcements.0, vec![Announcement { real: 1, call_hash, height: 1 }]);
	});
}

#[test]
fn delayed_requires_pre_announcement() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 1));
		let call = Box::new(call_transfer(6, 1));
		let e = Error::<Test>::Unannounced;
		assert_noop!(
			Proxy::proxy(RuntimeOrigin::signed(2), 1, None, Box::new((*call.clone()).into())),
			e
		);
		let e = Error::<Test>::Unannounced;
		assert_noop!(
			Proxy::proxy_announced(
				RuntimeOrigin::signed(0),
				2,
				1,
				None,
				Box::new((*call.clone()).into())
			),
			e
		);
		let call_hash = BlakeTwo256::hash_of(&call);
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(2), 1, call_hash));
		frame_system::Pallet::<Test>::set_block_number(2);
		assert_ok!(Proxy::proxy_announced(
			RuntimeOrigin::signed(0),
			2,
			1,
			None,
			Box::new((*call.clone()).into())
		));
	});
}

#[test]
fn proxy_announced_removes_announcement_and_returns_deposit() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 1));
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(2), 3, ProxyType::Any, 1));
		let call = Box::new(call_transfer(6, 1));
		let call_hash = BlakeTwo256::hash_of(&call);
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 1, call_hash));
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 2, call_hash));
		// Too early to execute announced call
		let e = Error::<Test>::Unannounced;
		assert_noop!(
			Proxy::proxy_announced(
				RuntimeOrigin::signed(0),
				3,
				1,
				None,
				Box::new((*call.clone()).into())
			),
			e
		);

		frame_system::Pallet::<Test>::set_block_number(2);
		assert_ok!(Proxy::proxy_announced(
			RuntimeOrigin::signed(0),
			3,
			1,
			None,
			Box::new((*call.clone()).into())
		));
		let announcements = Announcements::<Test>::get(3);
		assert_eq!(announcements.0, vec![Announcement { real: 2, call_hash, height: 1 }]);
		assert_eq!(Balances::reserved_balance(3), announcements.1);
	});
}

#[test]
fn filtering_works() {
	new_test_ext_and_execute(|| {
		Balances::make_free_balance_be(&1, 1000);
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::JustTransfer, 0));
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 4, ProxyType::JustUtility, 0));

		let call = Box::new(call_transfer(6, 1));
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(2),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(3),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(4),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);

		let derivative_id = pallet_utility::derivative_account_id(1, 0);
		Balances::make_free_balance_be(&derivative_id, 1000);
		let inner = Box::new(call_transfer(6, 1));

		let call = Box::new(RuntimeCall::Utility(UtilityCall::as_derivative {
			index: 0,
			call: Box::new((*inner.clone()).into()),
		}));
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(2),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(3),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(4),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);

		let call =
			Box::new(RuntimeCall::Utility(UtilityCall::batch { calls: vec![(*inner).into()] }));
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(2),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		expect_events(vec![
			UtilityEvent::BatchCompleted.into(),
			ProxyEvent::ProxyExecuted { result: Ok(()) }.into(),
		]);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(3),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(4),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		expect_events(vec![
			UtilityEvent::BatchInterrupted { index: 0, error: SystemError::CallFiltered.into() }
				.into(),
			ProxyEvent::ProxyExecuted { result: Ok(()) }.into(),
		]);

		let inner = Box::new(RuntimeCall::Proxy(ProxyCall::new_call_variant_add_proxy(
			5,
			ProxyType::Any,
			0,
		)));
		let call =
			Box::new(RuntimeCall::Utility(UtilityCall::batch { calls: vec![(*inner).into()] }));
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(2),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		expect_events(vec![
			UtilityEvent::BatchCompleted.into(),
			ProxyEvent::ProxyExecuted { result: Ok(()) }.into(),
		]);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(3),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(4),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		expect_events(vec![
			UtilityEvent::BatchInterrupted { index: 0, error: SystemError::CallFiltered.into() }
				.into(),
			ProxyEvent::ProxyExecuted { result: Ok(()) }.into(),
		]);

		let call = Box::new(RuntimeCall::Proxy(ProxyCall::remove_proxies {}));
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(3),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(4),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(2),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		expect_events(vec![
			BalancesEvent::<Test>::Unreserved { who: 1, amount: 5 }.into(),
			ProxyEvent::ProxyRemoved {
				delegator: 1,
				delegatee: 2,
				proxy_type: ProxyType::Any,
				delay: 0,
			}
			.into(),
			ProxyEvent::ProxyRemoved {
				delegator: 1,
				delegatee: 3,
				proxy_type: ProxyType::JustTransfer,
				delay: 0,
			}
			.into(),
			ProxyEvent::ProxyRemoved {
				delegator: 1,
				delegatee: 4,
				proxy_type: ProxyType::JustUtility,
				delay: 0,
			}
			.into(),
			ProxyEvent::ProxyRemoved {
				delegator: 1,
				delegatee: 5,
				proxy_type: ProxyType::Any,
				delay: 0,
			}
			.into(),
			ProxyEvent::ProxyExecuted { result: Ok(()) }.into(),
		]);
	});
}

#[test]
fn add_remove_proxies_works() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
		assert_noop!(
			Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0),
			Error::<Test>::Duplicate
		);
		assert_eq!(Balances::reserved_balance(1), 2);
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::JustTransfer, 0));
		assert_eq!(Balances::reserved_balance(1), 3);
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0));
		assert_eq!(Balances::reserved_balance(1), 4);
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 4, ProxyType::JustUtility, 0));
		assert_eq!(Balances::reserved_balance(1), 5);
		assert_noop!(
			Proxy::add_proxy(RuntimeOrigin::signed(1), 4, ProxyType::Any, 0),
			Error::<Test>::TooMany
		);
		assert_noop!(
			Proxy::remove_proxy(RuntimeOrigin::signed(1), 3, ProxyType::JustTransfer, 0),
			Error::<Test>::NotFound
		);
		assert_ok!(Proxy::remove_proxy(RuntimeOrigin::signed(1), 4, ProxyType::JustUtility, 0));
		System::assert_last_event(
			ProxyEvent::ProxyRemoved {
				delegator: 1,
				delegatee: 4,
				proxy_type: ProxyType::JustUtility,
				delay: 0,
			}
			.into(),
		);
		assert_eq!(Balances::reserved_balance(1), 4);
		assert_ok!(Proxy::remove_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0));
		assert_eq!(Balances::reserved_balance(1), 3);
		System::assert_last_event(
			ProxyEvent::ProxyRemoved {
				delegator: 1,
				delegatee: 3,
				proxy_type: ProxyType::Any,
				delay: 0,
			}
			.into(),
		);
		assert_ok!(Proxy::remove_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
		assert_eq!(Balances::reserved_balance(1), 2);
		System::assert_last_event(
			ProxyEvent::ProxyRemoved {
				delegator: 1,
				delegatee: 2,
				proxy_type: ProxyType::Any,
				delay: 0,
			}
			.into(),
		);
		assert_ok!(Proxy::remove_proxy(RuntimeOrigin::signed(1), 2, ProxyType::JustTransfer, 0));
		assert_eq!(Balances::reserved_balance(1), 0);
		System::assert_last_event(
			ProxyEvent::ProxyRemoved {
				delegator: 1,
				delegatee: 2,
				proxy_type: ProxyType::JustTransfer,
				delay: 0,
			}
			.into(),
		);
		assert_noop!(
			Proxy::add_proxy(RuntimeOrigin::signed(1), 1, ProxyType::Any, 0),
			Error::<Test>::NoSelfProxy
		);
	});
}

#[test]
fn cannot_add_proxy_without_balance() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(5), 3, ProxyType::Any, 0));
		assert_eq!(Balances::reserved_balance(5), 2);
		assert_noop!(
			Proxy::add_proxy(RuntimeOrigin::signed(5), 4, ProxyType::Any, 0),
			DispatchError::ConsumerRemaining,
		);
	});
}

#[test]
fn proxying_works() {
	new_test_ext_and_execute(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::JustTransfer, 0));
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0));

		let call = Box::new(call_transfer(6, 1));
		assert_noop!(
			Proxy::proxy(RuntimeOrigin::signed(4), 1, None, Box::new((*call.clone()).into())),
			Error::<Test>::NotProxy
		);
		assert_noop!(
			Proxy::proxy(
				RuntimeOrigin::signed(2),
				1,
				Some(ProxyType::Any),
				Box::new((*call.clone()).into())
			),
			Error::<Test>::NotProxy
		);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(2),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(Balances::free_balance(6), 1);

		let call = Box::new(RuntimeCall::System(SystemCall::set_code { code: vec![] }));
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(3),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);

		let call = Box::new(RuntimeCall::Balances(BalancesCall::transfer_keep_alive {
			dest: 6,
			value: 1,
		}));
		assert_ok!(RuntimeCall::Proxy(super::Call::new_call_variant_proxy(
			1,
			None,
			Box::new((*call.clone()).into())
		))
		.dispatch(RuntimeOrigin::signed(2)));
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(SystemError::CallFiltered.into()) }.into(),
		);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(3),
			1,
			None,
			Box::new((*call.clone()).into())
		));
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(Balances::free_balance(6), 2);
	});
}

#[test]
fn proxying_charges_full_weight() {
	new_test_ext().execute_with(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));

		let call = call_proxy(1, call_succeed(DECLARED_WEIGHT, None));
		let info = call.get_dispatch_info();
		let post_info = call.dispatch(RuntimeOrigin::signed(2)).unwrap();
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(post_info.calc_actual_weight(&info), info.call_weight);

		let call = call_proxy(1, call_fail(DECLARED_WEIGHT, None));
		let info = call.get_dispatch_info();
		let post_info = call.dispatch(RuntimeOrigin::signed(2)).unwrap();
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(DispatchError::Other("")) }.into(),
		);
		assert_eq!(post_info.calc_actual_weight(&info), info.call_weight);
	});
}

#[test]
fn proxying_refunds_unused_weight() {
	new_test_ext().execute_with(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));

		let call = call_proxy(1, call_succeed(DECLARED_WEIGHT, Some(ACTUAL_WEIGHT)));
		let info = call.get_dispatch_info();
		let post_info = call.dispatch(RuntimeOrigin::signed(2)).unwrap();
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(
			post_info.calc_actual_weight(&info),
			info.call_weight - DECLARED_WEIGHT + ACTUAL_WEIGHT
		);

		let call = call_proxy(1, call_fail(DECLARED_WEIGHT, Some(ACTUAL_WEIGHT)));
		let info = call.get_dispatch_info();
		let post_info = call.dispatch(RuntimeOrigin::signed(2)).unwrap();
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(DispatchError::Other("")) }.into(),
		);
		assert_eq!(
			post_info.calc_actual_weight(&info),
			info.call_weight - DECLARED_WEIGHT + ACTUAL_WEIGHT
		);
	});
}

#[test]
fn proxying_doesnt_inherit_pays_no() {
	new_test_ext().execute_with(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));

		let call = call_proxy(1, call_pays_no());
		let post_info = call.dispatch(RuntimeOrigin::signed(2)).unwrap();
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(post_info.pays_fee, Pays::Yes);
	});
}

#[test]
fn proxy_announced_charges_full_weight() {
	new_test_ext().execute_with(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));

		let call = announce_call(2, 1, call_succeed(DECLARED_WEIGHT, None));
		let info = call.get_dispatch_info();
		let post_info = call.dispatch(RuntimeOrigin::signed(0)).unwrap();
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(post_info.calc_actual_weight(&info), info.call_weight);

		let call = announce_call(2, 1, call_fail(DECLARED_WEIGHT, None));
		let info = call.get_dispatch_info();
		let post_info = call.dispatch(RuntimeOrigin::signed(0)).unwrap();
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(DispatchError::Other("")) }.into(),
		);
		assert_eq!(post_info.calc_actual_weight(&info), info.call_weight);
	});
}

#[test]
fn proxy_announced_refunds_unused_weight() {
	new_test_ext().execute_with(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));

		let call = announce_call(2, 1, call_succeed(DECLARED_WEIGHT, Some(ACTUAL_WEIGHT)));
		let info = call.get_dispatch_info();
		let post_info = call.dispatch(RuntimeOrigin::signed(0)).unwrap();
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(
			post_info.calc_actual_weight(&info),
			info.call_weight - DECLARED_WEIGHT + ACTUAL_WEIGHT
		);

		let call = announce_call(2, 1, call_fail(DECLARED_WEIGHT, Some(ACTUAL_WEIGHT)));
		let info = call.get_dispatch_info();
		let post_info = call.dispatch(RuntimeOrigin::signed(0)).unwrap();
		System::assert_last_event(
			ProxyEvent::ProxyExecuted { result: Err(DispatchError::Other("")) }.into(),
		);
		assert_eq!(
			post_info.calc_actual_weight(&info),
			info.call_weight - DECLARED_WEIGHT + ACTUAL_WEIGHT
		);
	});
}

#[test]
fn proxy_announced_doesnt_inherit_pays_no() {
	new_test_ext().execute_with(|| {
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));

		let call = announce_call(2, 1, call_pays_no());
		let post_info = call.dispatch(RuntimeOrigin::signed(0)).unwrap();
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(post_info.pays_fee, Pays::Yes);
	});
}

#[test]
fn pure_works() {
	new_test_ext_and_execute(|| {
		Balances::make_free_balance_be(&1, 11); // An extra one for the ED.
		assert_ok!(Proxy::create_pure(RuntimeOrigin::signed(1), ProxyType::Any, 0, 0));
		let anon = Proxy::pure_account(&1, &ProxyType::Any, 0, None);
		System::assert_last_event(
			ProxyEvent::PureCreated {
				pure: anon,
				who: 1,
				proxy_type: ProxyType::Any,
				disambiguation_index: 0,
				at: <Test as Config>::BlockNumberProvider::current_block_number(),
				extrinsic_index: System::extrinsic_index().unwrap(),
			}
			.into(),
		);

		// other calls to pure allowed as long as they're not exactly the same.
		assert_ok!(Proxy::create_pure(RuntimeOrigin::signed(1), ProxyType::JustTransfer, 0, 0));
		assert_ok!(Proxy::create_pure(RuntimeOrigin::signed(1), ProxyType::Any, 0, 1));
		let anon2 = Proxy::pure_account(&2, &ProxyType::Any, 0, None);
		assert_ok!(Proxy::create_pure(RuntimeOrigin::signed(2), ProxyType::Any, 0, 0));
		assert_noop!(
			Proxy::create_pure(RuntimeOrigin::signed(1), ProxyType::Any, 0, 0),
			Error::<Test>::Duplicate
		);
		System::set_extrinsic_index(1);
		assert_ok!(Proxy::create_pure(RuntimeOrigin::signed(1), ProxyType::Any, 0, 0));
		System::set_extrinsic_index(0);
		System::set_block_number(2);
		assert_ok!(Proxy::create_pure(RuntimeOrigin::signed(1), ProxyType::Any, 0, 0));

		let call = Box::new(call_transfer(6, 1));
		assert_ok!(Balances::transfer_allow_death(RuntimeOrigin::signed(3), anon, 5));
		assert_eq!(Balances::free_balance(6), 0);
		assert_ok!(Proxy::proxy(RuntimeOrigin::signed(1), anon, None, Box::new((*call).into())));
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Ok(()) }.into());
		assert_eq!(Balances::free_balance(6), 1);

		let call = Box::new(RuntimeCall::Proxy(ProxyCall::new_call_variant_kill_pure(
			1,
			ProxyType::Any,
			0,
			1,
			0,
		)));
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(2),
			anon2,
			None,
			Box::new((*call.clone()).into())
		));
		let de: DispatchError = DispatchError::from(Error::<Test>::NoPermission).stripped();
		System::assert_last_event(ProxyEvent::ProxyExecuted { result: Err(de) }.into());
		assert_noop!(
			Proxy::kill_pure(RuntimeOrigin::signed(1), 1, ProxyType::Any, 0, 1, 0),
			Error::<Test>::NoPermission
		);
		assert_eq!(Balances::free_balance(1), 1);
		assert_ok!(Proxy::proxy(
			RuntimeOrigin::signed(1),
			anon,
			None,
			Box::new((*call.clone()).into())
		));
		assert_eq!(Balances::free_balance(1), 3);
		assert_noop!(
			Proxy::proxy(RuntimeOrigin::signed(1), anon, None, Box::new((*call.clone()).into())),
			Error::<Test>::NotProxy
		);

		// Actually kill the pure proxy.
		assert_ok!(Proxy::kill_pure(RuntimeOrigin::signed(anon), 1, ProxyType::Any, 0, 1, 0));
		System::assert_last_event(
			ProxyEvent::PureKilled {
				pure: anon,
				spawner: 1,
				proxy_type: ProxyType::Any,
				disambiguation_index: 0,
			}
			.into(),
		);
	});
}

#[test]
fn poke_deposit_works_for_proxy_deposits() {
	new_test_ext_and_execute(|| {
		// Add a proxy and check initial deposit
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
		assert_eq!(Balances::reserved_balance(1), 2); // Base(1) + Factor(1) * 1

		// Change the proxy deposit base to trigger deposit update
		ProxyDepositBase::set(2);
		let result = Proxy::poke_deposit(RuntimeOrigin::signed(1));
		assert_ok!(result.as_ref());
		assert_eq!(result.unwrap().pays_fee, Pays::No);
		assert_eq!(Balances::reserved_balance(1), 3); // New Base(2) + Factor(1) * 1
		System::assert_last_event(
			ProxyEvent::DepositPoked {
				who: 1,
				kind: DepositKind::Proxies,
				old_deposit: 2,
				new_deposit: 3,
			}
			.into(),
		);
		assert!(System::events()
			.iter()
			.any(|record| matches!(record.event, RuntimeEvent::Proxy(Event::DepositPoked { .. }))));
	});
}

#[test]
fn poke_deposit_works_for_announcement_deposits() {
	new_test_ext_and_execute(|| {
		// Setup proxy and make announcement
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 1));
		assert_eq!(Balances::reserved_balance(1), 2); // Base(1) + Factor(1) * 1
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 1, [1; 32].into()));
		let announcements = Announcements::<Test>::get(3);
		assert_eq!(
			announcements.0,
			vec![Announcement { real: 1, call_hash: [1; 32].into(), height: 1 }]
		);
		assert_eq!(Balances::reserved_balance(3), announcements.1);
		let initial_deposit = Balances::reserved_balance(3);

		// Change announcement deposit base to trigger update
		AnnouncementDepositBase::set(2);
		let result = Proxy::poke_deposit(RuntimeOrigin::signed(3));
		assert_ok!(result.as_ref());
		assert_eq!(result.unwrap().pays_fee, Pays::No);
		let new_deposit = initial_deposit.saturating_add(1); // Base increased by 1
		assert_eq!(Balances::reserved_balance(3), new_deposit);
		System::assert_last_event(
			ProxyEvent::DepositPoked {
				who: 3,
				kind: DepositKind::Announcements,
				old_deposit: initial_deposit,
				new_deposit,
			}
			.into(),
		);
		assert!(System::events()
			.iter()
			.any(|record| matches!(record.event, RuntimeEvent::Proxy(Event::DepositPoked { .. }))));
	});
}

#[test]
fn poke_deposit_charges_fee_when_deposit_unchanged() {
	new_test_ext_and_execute(|| {
		// Add a proxy and check initial deposit
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0));
		assert_eq!(Balances::reserved_balance(1), 2); // Base(1) + Factor(1) * 1

		// Poke the deposit without changing deposit required and check fee
		let result = Proxy::poke_deposit(RuntimeOrigin::signed(1));
		assert_ok!(result.as_ref());
		assert_eq!(result.unwrap().pays_fee, Pays::Yes); // Pays fee
		assert_eq!(Balances::reserved_balance(1), 2); // No change

		// No event emitted
		assert!(!System::events()
			.iter()
			.any(|record| matches!(record.event, RuntimeEvent::Proxy(Event::DepositPoked { .. }))));

		// Add an announcement and check initial deposit
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(3), 1, [1; 32].into()));
		let announcements = Announcements::<Test>::get(3);
		assert_eq!(
			announcements.0,
			vec![Announcement { real: 1, call_hash: [1; 32].into(), height: 1 }]
		);
		assert_eq!(Balances::reserved_balance(3), announcements.1);
		let initial_deposit = Balances::reserved_balance(3);

		// Poke the deposit without changing deposit required and check fee
		let result = Proxy::poke_deposit(RuntimeOrigin::signed(3));
		assert_ok!(result.as_ref());
		assert_eq!(result.unwrap().pays_fee, Pays::Yes); // Pays fee
		assert_eq!(Balances::reserved_balance(3), initial_deposit); // No change

		// No event emitted
		assert!(!System::events()
			.iter()
			.any(|record| matches!(record.event, RuntimeEvent::Proxy(Event::DepositPoked { .. }))));
	});
}

#[test]
fn poke_deposit_handles_insufficient_balance() {
	// Ends stale by design: account 5 cannot afford the raised base, so its deposit stays behind.
	new_test_ext_and_execute_with_stale_deposit(|| {
		// Setup with account that has minimal balance
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(5), 3, ProxyType::Any, 0));
		let initial_deposit = Balances::reserved_balance(5);

		// Change deposit base to require more than available balance
		ProxyDepositBase::set(10);

		// Poking should fail due to insufficient balance
		assert_noop!(
			Proxy::poke_deposit(RuntimeOrigin::signed(5)),
			BalancesError::<Test, _>::InsufficientBalance,
		);

		// Original deposit should remain unchanged
		assert_eq!(Balances::reserved_balance(5), initial_deposit);
	});
}

#[test]
fn poke_deposit_updates_both_proxy_and_announcement_deposits() {
	// Ends stale by design: only account 2 pokes, so account 1's entry keeps the older price.
	new_test_ext_and_execute_with_stale_deposit(|| {
		// Setup both proxy and announcement for the same account
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
		assert_eq!(Balances::reserved_balance(1), 2); // Base(1) + Factor(1) * 1
		assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(2), 3, ProxyType::Any, 1));
		assert_eq!(Balances::reserved_balance(2), 2); // Base(1) + Factor(1) * 1
		assert_ok!(Proxy::announce(RuntimeOrigin::signed(2), 1, [1; 32].into()));
		let announcements = Announcements::<Test>::get(2);
		assert_eq!(
			announcements.0,
			vec![Announcement { real: 1, call_hash: [1; 32].into(), height: 1 }]
		);
		assert_eq!(announcements.1, 2); // Base(1) + Factor(1) * 1

		// Record initial deposits
		let initial_proxy_deposit = Proxies::<Test>::get(2).1;
		let initial_announcement_deposit = Announcements::<Test>::get(2).1;

		// Total reserved = deposit for proxy + deposit for announcement
		assert_eq!(
			Balances::reserved_balance(2),
			initial_proxy_deposit.saturating_add(initial_announcement_deposit)
		);

		// Change both deposit requirements
		ProxyDepositBase::set(2);
		AnnouncementDepositBase::set(2);

		// Poke deposits - should update both deposits and emit two events
		let result = Proxy::poke_deposit(RuntimeOrigin::signed(2));
		assert_ok!(result.as_ref());
		assert_eq!(result.unwrap().pays_fee, Pays::No);

		// Check both deposits were updated
		let (_, new_proxy_deposit) = Proxies::<Test>::get(2);
		let (_, new_announcement_deposit) = Announcements::<Test>::get(2);
		assert_eq!(new_proxy_deposit, 3); // Base(2) + Factor(1) * 1
		assert_eq!(new_announcement_deposit, 3); // Base(2) + Factor(1) * 1
		assert_eq!(
			Balances::reserved_balance(2),
			new_proxy_deposit.saturating_add(new_announcement_deposit)
		);

		// Verify both events were emitted in the correct order
		let events = System::events();
		let relevant_events: Vec<_> = events
			.iter()
			.filter(|record| {
				matches!(record.event, RuntimeEvent::Proxy(ProxyEvent::DepositPoked { .. }))
			})
			.collect();

		assert_eq!(relevant_events.len(), 2);

		// First event should be for Proxies
		assert_eq!(
			relevant_events[0].event,
			ProxyEvent::DepositPoked {
				who: 2,
				kind: DepositKind::Proxies,
				old_deposit: initial_proxy_deposit,
				new_deposit: new_proxy_deposit,
			}
			.into()
		);

		// Second event should be for Announcements
		assert_eq!(
			relevant_events[1].event,
			ProxyEvent::DepositPoked {
				who: 2,
				kind: DepositKind::Announcements,
				old_deposit: initial_announcement_deposit,
				new_deposit: new_announcement_deposit,
			}
			.into()
		);

		// Poking again should charge fee as nothing changes
		let result = Proxy::poke_deposit(RuntimeOrigin::signed(2));
		assert_ok!(result.as_ref());
		assert_eq!(result.unwrap().pays_fee, Pays::Yes);

		// Verify deposits remained the same
		assert_eq!(Proxies::<Test>::get(2).1, new_proxy_deposit);
		assert_eq!(Announcements::<Test>::get(2).1, new_announcement_deposit);
		assert_eq!(
			Balances::reserved_balance(2),
			new_proxy_deposit.saturating_add(new_announcement_deposit)
		);
	});
}

#[test]
fn poke_deposit_fails_for_unsigned_origin() {
	new_test_ext_and_execute(|| {
		assert_noop!(Proxy::poke_deposit(RuntimeOrigin::none()), DispatchError::BadOrigin,);
	});
}

mod try_state {
	use super::*;

	type ProxiesValue =
		(BoundedVec<ProxyDefinition<u64, ProxyType, u64>, <Test as Config>::MaxProxies>, u64);
	type AnnouncementsValue =
		(BoundedVec<Announcement<u64, CallHashOf<Test>, u64>, <Test as Config>::MaxPending>, u64);

	#[test]
	fn passes_on_genesis_state() {
		new_test_ext().execute_with(|| {
			assert_ok!(Proxy::do_try_state());
		});
	}

	#[test]
	fn passes_with_pure_proxy_and_announcement() {
		// Exercises the trickiest legitimate case: a pure proxy's deposit is held by its
		// spawner, not by the pure account itself, which must not trip the deposit check.
		new_test_ext_and_execute(|| {
			assert_ok!(Proxy::create_pure(RuntimeOrigin::signed(1), ProxyType::Any, 0, 0));
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
			assert_ok!(Proxy::announce(RuntimeOrigin::signed(2), 1, [1; 32].into()));
		});
	}

	#[test]
	fn detects_empty_proxies_entry() {
		new_test_ext().execute_with(|| {
			let value: ProxiesValue = (vec![].try_into().unwrap(), 0);
			Proxies::<Test>::insert(1, value);
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other("Proxies entry must never be empty")
			);
		});
	}

	#[test]
	fn detects_unsorted_proxies_entry() {
		new_test_ext().execute_with(|| {
			let higher = ProxyDefinition { delegate: 3, proxy_type: ProxyType::Any, delay: 0 };
			let lower = ProxyDefinition { delegate: 2, proxy_type: ProxyType::Any, delay: 0 };
			let value: ProxiesValue = (vec![higher, lower].try_into().unwrap(), 0);
			Proxies::<Test>::insert(1, value);
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other("Proxies must be strictly sorted and duplicate-free")
			);
		});
	}

	#[test]
	fn detects_duplicate_proxies_entry() {
		new_test_ext().execute_with(|| {
			let def = ProxyDefinition { delegate: 2, proxy_type: ProxyType::Any, delay: 0 };
			let value: ProxiesValue = (vec![def, def].try_into().unwrap(), 0);
			Proxies::<Test>::insert(1, value);
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other("Proxies must be strictly sorted and duplicate-free")
			);
		});
	}

	#[test]
	fn detects_self_proxy() {
		new_test_ext().execute_with(|| {
			let def = ProxyDefinition { delegate: 1, proxy_type: ProxyType::Any, delay: 0 };
			let value: ProxiesValue = (vec![def].try_into().unwrap(), 0);
			Proxies::<Test>::insert(1, value);
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other(
					"Proxies entry must not list the key account as its own delegate"
				)
			);
		});
	}

	#[test]
	fn proxies_deposit_shortfall_only_warns() {
		// Mirrors an untouched pure proxy: a deposit is recorded but nothing is reserved on
		// the key account itself. This must not fail the check, only warn.
		new_test_ext().execute_with(|| {
			let def = ProxyDefinition { delegate: 2, proxy_type: ProxyType::Any, delay: 0 };
			let value: ProxiesValue = (vec![def].try_into().unwrap(), 2);
			Proxies::<Test>::insert(1, value);
			assert_ok!(Proxy::do_try_state());
		});
	}

	#[test]
	fn detects_proxies_deposit_disagreeing_with_formula() {
		// A deposit that is fully reserved but no longer priced by the current parameters, as
		// left behind by a governance change until the account calls `poke_deposit`. Legal on a
		// live chain, hence a warning; a hard error under `fuzzing`, where parameters are fixed.
		new_test_ext().execute_with(|| {
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
			// One proxy priced at `ProxyDepositBase + ProxyDepositFactor`, fully reserved.
			assert_eq!(Proxies::<Test>::get(1).1, 2);
			assert_eq!(Balances::reserved_balance(1), 2);

			// Governance drops the per-proxy factor: the entry now prices at 1, not 2.
			ProxyDepositFactor::set(0);
			assert_eq!(Proxy::deposit(1), 1);
			assert_eq!(Proxies::<Test>::get(1).1, 2);

			#[cfg(not(feature = "fuzzing"))]
			assert_ok!(Proxy::do_try_state());
			#[cfg(feature = "fuzzing")]
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other("Proxies deposit does not match the current parameters")
			);
		});
	}

	#[test]
	fn detects_empty_announcements_entry() {
		new_test_ext().execute_with(|| {
			let value: AnnouncementsValue = (vec![].try_into().unwrap(), 0);
			Announcements::<Test>::insert(1, value);
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other("Announcements entry must never be empty")
			);
		});
	}

	#[test]
	fn detects_decreasing_announcement_heights() {
		new_test_ext().execute_with(|| {
			let later = Announcement { real: 2, call_hash: [1; 32].into(), height: 5 };
			let earlier = Announcement { real: 2, call_hash: [2; 32].into(), height: 4 };
			let value: AnnouncementsValue = (vec![later, earlier].try_into().unwrap(), 0);
			Announcements::<Test>::insert(1, value);
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other("Announcements heights must be non-decreasing")
			);
		});
	}

	#[test]
	fn detects_self_announcement() {
		new_test_ext().execute_with(|| {
			let ann = Announcement { real: 1, call_hash: [1; 32].into(), height: 1 };
			let value: AnnouncementsValue = (vec![ann].try_into().unwrap(), 0);
			Announcements::<Test>::insert(1, value);
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other(
					"Announcements entry must not name the key account as `real`"
				)
			);
		});
	}

	#[test]
	fn detects_future_announcement_height() {
		new_test_ext().execute_with(|| {
			// `new_test_ext` starts at block 1.
			let ann = Announcement { real: 2, call_hash: [1; 32].into(), height: 100 };
			let value: AnnouncementsValue = (vec![ann].try_into().unwrap(), 0);
			Announcements::<Test>::insert(1, value);
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other(
					"Announcements entry has a height later than the current block"
				)
			);
		});
	}

	#[test]
	fn announcement_deposit_shortfall_only_warns() {
		// Mirrors the 14 announcements the Westend relay chain carries for announcers that were
		// moved to Asset Hub with their balances: a deposit recorded with no reserve left to back
		// it. State this pallet never wrote, hence a warning; a hard error under `fuzzing`, where
		// every entry comes from an extrinsic that reserves what it records.
		new_test_ext().execute_with(|| {
			let ann = Announcement { real: 2, call_hash: [1; 32].into(), height: 1 };
			// Nothing is reserved on account 1, but a deposit is recorded.
			let value: AnnouncementsValue = (vec![ann].try_into().unwrap(), 2);
			Announcements::<Test>::insert(1, value);

			#[cfg(not(feature = "fuzzing"))]
			assert_ok!(Proxy::do_try_state());
			#[cfg(feature = "fuzzing")]
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other(
					"Announcements deposit exceeds the key account's reserved balance"
				)
			);
		});
	}

	#[test]
	fn detects_announcement_deposit_disagreeing_with_formula() {
		// The `Announcements` mirror of `detects_proxies_deposit_disagreeing_with_formula`: fully
		// reserved, but no longer what the current parameters price the entry at.
		new_test_ext().execute_with(|| {
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
			assert_ok!(Proxy::announce(RuntimeOrigin::signed(2), 1, [1; 32].into()));
			// One announcement priced at `AnnouncementDepositBase + AnnouncementDepositFactor`,
			// fully reserved.
			assert_eq!(Announcements::<Test>::get(2).1, 2);
			assert_eq!(Balances::reserved_balance(2), 2);

			// Governance drops the per-announcement factor: the entry now prices at 1, not 2.
			AnnouncementDepositFactor::set(0);
			assert_eq!(Announcements::<Test>::get(2).1, 2);

			#[cfg(not(feature = "fuzzing"))]
			assert_ok!(Proxy::do_try_state());
			#[cfg(feature = "fuzzing")]
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other(
					"Announcements deposit does not match the current parameters"
				)
			);
		});
	}

	#[test]
	fn detects_reserve_shared_between_both_deposits() {
		// Account 2 has an entry in both maps, each deposit covered by the reserve on its own,
		// but the two together are not: the same units back both claims. Checks 4 and 10 read one
		// map each and pass; only the cross-map check sees it.
		new_test_ext().execute_with(|| {
			// Account 2 delegates to 3, and announces for 1, who delegates to it.
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(2), 3, ProxyType::Any, 0));
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
			assert_ok!(Proxy::announce(RuntimeOrigin::signed(2), 1, [1; 32].into()));
			// Both entries priced at 2, and both are genuinely reserved.
			assert_eq!(Proxies::<Test>::get(2).1, 2);
			assert_eq!(Announcements::<Test>::get(2).1, 2);
			assert_eq!(Balances::reserved_balance(2), 4);

			// Release half the reserve, leaving 2 to cover a sum of 4.
			Balances::unreserve(&2, 2);
			assert_eq!(Balances::reserved_balance(2), 2);

			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other("Reserve does not cover the sum of both deposits")
			);
		});
	}

	#[test]
	fn pure_proxy_reserve_shortfall_skips_the_sum_check() {
		// The guard on the cross-map check: a pure proxy's `Proxies` deposit is reserved on its
		// spawner, so the key account's own reserve covers neither that deposit nor the sum. Only
		// check 4's warning applies, and the sum check must stay silent.
		new_test_ext().execute_with(|| {
			// Account 2 announces for 1, reserving its announcement deposit of 2 on itself.
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
			assert_ok!(Proxy::announce(RuntimeOrigin::signed(2), 1, [1; 32].into()));
			assert_eq!(Announcements::<Test>::get(2).1, 2);
			assert_eq!(Balances::reserved_balance(2), 2);

			// It also holds a `Proxies` entry whose deposit exceeds that reserve, as a pure
			// proxy's does, its deposit being reserved on the spawner instead.
			let proxy_def = ProxyDefinition { delegate: 3, proxy_type: ProxyType::Any, delay: 0 };
			let proxies: ProxiesValue = (vec![proxy_def].try_into().unwrap(), 3);
			Proxies::<Test>::insert(2, proxies);

			// Uncovered `Proxies` deposit: check 4 warns and the sum check is skipped, rather
			// than the pair failing this legal state.
			#[cfg(not(feature = "fuzzing"))]
			assert_ok!(Proxy::do_try_state());
			// Under `fuzzing` the fabricated deposit of 3 trips check 5 first, and the sum check
			// is still not what fires.
			#[cfg(feature = "fuzzing")]
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other("Proxies deposit does not match the current parameters")
			);
		});
	}

	#[test]
	fn announcement_reserve_shortfall_skips_the_sum_check() {
		// The `Announcements` half of the guard on the cross-map check: an uncovered announcement
		// deposit says nothing about a sum, so only check 10's warning applies. Guarding on check 4
		// alone was not enough, a reaped account reading `0 >= 0` there.
		new_test_ext().execute_with(|| {
			// Account 2 delegates to 3, reserving its `Proxies` deposit of 2 on itself.
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(2), 3, ProxyType::Any, 0));
			assert_eq!(Proxies::<Test>::get(2).1, 2);
			assert_eq!(Balances::reserved_balance(2), 2);

			// It also holds two announcements priced at 3, with nothing left to reserve for them.
			let pending = vec![
				Announcement { real: 1, call_hash: [1; 32].into(), height: 1 },
				Announcement { real: 3, call_hash: [2; 32].into(), height: 1 },
			];
			let announcements: AnnouncementsValue = (pending.try_into().unwrap(), 3);
			Announcements::<Test>::insert(2, announcements);

			// Uncovered `Announcements` deposit: check 10 warns and the sum check is skipped.
			#[cfg(not(feature = "fuzzing"))]
			assert_ok!(Proxy::do_try_state());
			// Under `fuzzing` check 10 is the hard error, and the sum check is still not what
			// fires.
			#[cfg(feature = "fuzzing")]
			assert_eq!(
				Proxy::do_try_state().unwrap_err(),
				TryRuntimeError::Other(
					"Announcements deposit exceeds the key account's reserved balance"
				)
			);
		});
	}
}

mod migration {
	use super::*;
	use crate::migrations::MigrateV0ToV1;
	use frame::{
		deps::frame_support::{
			migrations::{SteppedMigration, SteppedMigrationError},
			weights::WeightMeter,
		},
		traits::GetStorageVersion,
	};

	type ProxiesValue =
		(BoundedVec<ProxyDefinition<u64, ProxyType, u64>, <Test as Config>::MaxProxies>, u64);

	type MigrationCursor = <MigrateV0ToV1<Test> as SteppedMigration>::Cursor;

	fn def(delegate: u64) -> ProxyDefinition<u64, ProxyType, u64> {
		ProxyDefinition { delegate, proxy_type: ProxyType::Any, delay: 0 }
	}

	/// Writes a `Proxies` entry verbatim, as only broken state or a migration can.
	fn insert_proxies(
		delegator: u64,
		proxies: Vec<ProxyDefinition<u64, ProxyType, u64>>,
		deposit: u64,
	) {
		let value: ProxiesValue = (proxies.try_into().unwrap(), deposit);
		Proxies::<Test>::insert(delegator, value);
	}

	/// The weight one step of the migration charges per `Proxies` entry.
	fn step_weight() -> Weight {
		<<Test as Config>::WeightInfo as WeightInfo>::migrate_v0_to_v1_step()
	}

	/// Steps the migration to completion against an unlimited budget, the single-block case.
	fn run_migration() {
		assert_eq!(run_migration_from(None, WeightMeter::new), 1);
	}

	/// Steps the migration from `cursor` to completion, building a fresh meter per step with
	/// `meter`, and returns the number of steps it took.
	fn run_migration_from(
		mut cursor: Option<MigrationCursor>,
		meter: impl Fn() -> WeightMeter,
	) -> u32 {
		for steps in 1.. {
			match MigrateV0ToV1::<Test>::step(cursor, &mut meter()) {
				Ok(None) => return steps,
				Ok(Some(next)) => cursor = Some(next),
				Err(e) => panic!("migration step failed: {:?}", e),
			}
		}
		unreachable!()
	}

	/// The storage version is unset before the migration, which is what version 0 means here.
	fn assert_unmigrated() {
		assert_eq!(Proxy::on_chain_storage_version(), 0);
	}

	fn assert_migrated() {
		assert_eq!(Proxy::on_chain_storage_version(), 1);
		assert_eq!(Proxy::in_code_storage_version(), 1);
	}

	#[test]
	fn sorts_an_unsorted_entry() {
		new_test_ext_and_execute(|| {
			// Two delegates in the wrong order, priced correctly for a list of two.
			insert_proxies(1, vec![def(3), def(2)], Proxy::deposit(2));
			assert_unmigrated();

			run_migration();

			let (proxies, deposit) = Proxies::<Test>::get(1);
			assert_eq!(proxies.to_vec(), vec![def(2), def(3)]);
			assert_eq!(deposit, Proxy::deposit(2));
			assert_migrated();
		});
	}

	#[test]
	fn removes_exact_duplicates() {
		// A deduplicated list prices below its stored deposit, which only `poke_deposit` corrects.
		new_test_ext_and_execute_with_stale_deposit(|| {
			insert_proxies(1, vec![def(2), def(2)], Proxy::deposit(2));

			run_migration();

			let (proxies, deposit) = Proxies::<Test>::get(1);
			assert_eq!(proxies.to_vec(), vec![def(2)]);
			// Untouched, and now above what one proxy prices at.
			assert_eq!(deposit, Proxy::deposit(2));
			assert!(deposit > Proxy::deposit(1));
			assert_migrated();
		});
	}

	#[test]
	fn sorts_and_deduplicates_together() {
		new_test_ext_and_execute_with_stale_deposit(|| {
			// An unsorted list that also repeats its first delegate.
			insert_proxies(1, vec![def(4), def(2), def(4), def(3)], Proxy::deposit(4));

			run_migration();

			assert_eq!(Proxies::<Test>::get(1).0.to_vec(), vec![def(2), def(3), def(4)]);
			assert_migrated();
		});
	}

	#[test]
	fn leaves_a_sorted_entry_untouched() {
		new_test_ext_and_execute(|| {
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0));
			let before = Proxies::<Test>::get(1);

			run_migration();

			assert_eq!(Proxies::<Test>::get(1), before);
			assert_migrated();
		});
	}

	#[test]
	fn is_idempotent() {
		new_test_ext_and_execute(|| {
			insert_proxies(1, vec![def(3), def(2)], Proxy::deposit(2));

			run_migration();
			assert_migrated();

			// The second run is a noop: the version gate has already moved past it, so the first
			// step ends the migration without touching storage.
			let _guard = frame::deps::frame_support::StorageNoopGuard::new();
			let mut meter = WeightMeter::new();
			assert_eq!(MigrateV0ToV1::<Test>::step(None, &mut meter), Ok(None));
			assert!(meter.consumed().is_zero());
		});
	}

	#[test]
	fn repairs_a_broken_entry_for_its_owner() {
		// The fault this migration exists for: `binary_search` against an unsorted list leaves the
		// owner unable to remove a proxy, and free to add a duplicate of it.
		new_test_ext_and_execute_with_stale_deposit(|| {
			insert_proxies(1, vec![def(3), def(2)], Proxy::deposit(2));

			// `def(3)` is present, yet the search walks past it.
			assert_noop!(
				Proxy::remove_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0),
				Error::<Test>::NotFound
			);
			// And re-adding it succeeds instead of failing with `Duplicate`.
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0));
			assert_eq!(Proxies::<Test>::get(1).0.to_vec(), vec![def(3), def(2), def(3)]);

			run_migration();

			// The duplicate is gone and both operations behave again.
			assert_eq!(Proxies::<Test>::get(1).0.to_vec(), vec![def(2), def(3)]);
			assert_noop!(
				Proxy::add_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0),
				Error::<Test>::Duplicate
			);
			assert_ok!(Proxy::remove_proxy(RuntimeOrigin::signed(1), 3, ProxyType::Any, 0));
			assert_eq!(Proxies::<Test>::get(1).0.to_vec(), vec![def(2)]);
		});
	}

	#[test]
	fn walks_every_entry() {
		new_test_ext_and_execute_with_stale_deposit(|| {
			insert_proxies(1, vec![def(3), def(2)], Proxy::deposit(2));
			insert_proxies(2, vec![def(3), def(3)], Proxy::deposit(2));
			insert_proxies(3, vec![def(4)], Proxy::deposit(1));

			run_migration();

			assert_eq!(Proxies::<Test>::get(1).0.to_vec(), vec![def(2), def(3)]);
			assert_eq!(Proxies::<Test>::get(2).0.to_vec(), vec![def(3)]);
			assert_eq!(Proxies::<Test>::get(3).0.to_vec(), vec![def(4)]);
			assert_migrated();
		});
	}

	#[test]
	fn leaves_announcements_alone() {
		new_test_ext_and_execute(|| {
			assert_ok!(Proxy::add_proxy(RuntimeOrigin::signed(1), 2, ProxyType::Any, 0));
			assert_ok!(Proxy::announce(RuntimeOrigin::signed(2), 1, [1; 32].into()));
			let before = Announcements::<Test>::get(2);

			run_migration();

			assert_eq!(Announcements::<Test>::get(2), before);
		});
	}

	#[cfg(feature = "try-runtime")]
	#[test]
	fn try_runtime_checks_pass() {
		new_test_ext_and_execute_with_stale_deposit(|| {
			insert_proxies(1, vec![def(4), def(2), def(4), def(3)], Proxy::deposit(4));
			insert_proxies(2, vec![def(3)], Proxy::deposit(1));

			let state = MigrateV0ToV1::<Test>::pre_upgrade().unwrap();
			run_migration();
			assert_ok!(MigrateV0ToV1::<Test>::post_upgrade(state));
		});
	}

	#[test]
	fn resumes_across_steps() {
		new_test_ext_and_execute_with_stale_deposit(|| {
			insert_proxies(1, vec![def(3), def(2)], Proxy::deposit(2));
			insert_proxies(2, vec![def(3), def(3)], Proxy::deposit(2));
			insert_proxies(3, vec![def(5), def(4)], Proxy::deposit(2));

			// A budget of exactly one entry, so each step repairs one and hands back a cursor.
			// Three entries plus the step that finds the map exhausted.
			assert_eq!(run_migration_from(None, || WeightMeter::with_limit(step_weight())), 4);

			assert_eq!(Proxies::<Test>::get(1).0.to_vec(), vec![def(2), def(3)]);
			assert_eq!(Proxies::<Test>::get(2).0.to_vec(), vec![def(3)]);
			assert_eq!(Proxies::<Test>::get(3).0.to_vec(), vec![def(4), def(5)]);
			assert_migrated();
		});
	}

	#[test]
	fn leaves_the_version_at_zero_until_the_last_entry() {
		new_test_ext_and_execute(|| {
			insert_proxies(1, vec![def(3), def(2)], Proxy::deposit(2));
			insert_proxies(2, vec![def(5), def(4)], Proxy::deposit(2));

			let mut meter = WeightMeter::with_limit(step_weight());
			let cursor = MigrateV0ToV1::<Test>::step(None, &mut meter).unwrap();

			// One entry done, the map not yet walked to its end.
			assert!(cursor.is_some());
			assert_unmigrated();

			// Only once the walk resumes and runs out of keys does the version move.
			run_migration_from(cursor, || WeightMeter::with_limit(step_weight()));
			assert_migrated();
		});
	}

	#[test]
	fn rejects_a_budget_below_one_entry() {
		new_test_ext_and_execute(|| {
			insert_proxies(1, vec![def(3), def(2)], Proxy::deposit(2));

			let mut meter =
				WeightMeter::with_limit(step_weight().saturating_sub(Weight::from_parts(1, 0)));
			assert_eq!(
				MigrateV0ToV1::<Test>::step(None, &mut meter),
				Err(SteppedMigrationError::InsufficientWeight { required: step_weight() })
			);

			// Nothing was repaired and no weight was consumed.
			assert_eq!(Proxies::<Test>::get(1).0.to_vec(), vec![def(3), def(2)]);
			assert!(meter.consumed().is_zero());
			assert_unmigrated();

			// The runner retries in the next block, against a budget that fits.
			run_migration();
			assert_eq!(Proxies::<Test>::get(1).0.to_vec(), vec![def(2), def(3)]);
			assert_migrated();
		});
	}

	#[test]
	fn migrates_an_empty_map() {
		new_test_ext_and_execute(|| {
			assert_eq!(Proxies::<Test>::iter().count(), 0);
			assert_unmigrated();

			run_migration();

			assert_migrated();
		});
	}
}
