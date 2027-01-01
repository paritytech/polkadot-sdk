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

//! Assets pallet benchmarking.

#![cfg(feature = "runtime-benchmarks")]

use super::*;
use alloc::vec;
use frame_benchmarking::{
	v1::{
		account, benchmarks_instance_pallet, whitelist_account, whitelisted_caller, BenchmarkError,
	},
	BenchmarkResult,
};
use frame_support::traits::{EnsureOrigin, Get, UnfilteredDispatchable};
use frame_system::RawOrigin as SystemOrigin;
use sp_runtime::{traits::Bounded, Weight};

use crate::Pallet as Assets;

const SEED: u32 = 0;
const MIN_BALANCE: u32 = 1;

fn default_asset_id<T: Config<I>, I: 'static>() -> T::AssetIdParameter {
	T::BenchmarkHelper::create_asset_id_parameter(0)
}

fn create_default_asset<T: Config<I>, I: 'static>(
	is_sufficient: bool,
) -> (T::AssetIdParameter, T::AccountId, AccountIdLookupOf<T>) {
	let asset_id = default_asset_id::<T, I>();
	let caller: T::AccountId = whitelisted_caller();
	let caller_lookup = T::Lookup::unlookup(caller.clone());
	let root = SystemOrigin::Root.into();
	assert!(Assets::<T, I>::force_create(
		root,
		asset_id.clone(),
		caller_lookup.clone(),
		is_sufficient,
		MIN_BALANCE.into(),
	)
	.is_ok());
	(asset_id, caller, caller_lookup)
}

fn create_default_reserves<T: Config<I>, I: 'static>(
	count: u32,
) -> (T::AssetIdParameter, T::AccountId, Vec<T::ReserveData>) {
	// create asset
	let (asset_id, caller, _) = create_default_asset::<T, I>(true);
	// build max number of reserves
	let mut reserves = Vec::<T::ReserveData>::new();
	for i in 0..count {
		reserves.push(T::BenchmarkHelper::create_reserve_id_parameter(i));
	}
	(asset_id, caller, reserves)
}

pub fn create_default_minted_asset<T: Config<I>, I: 'static>(
	is_sufficient: bool,
	amount: T::Balance,
) -> (T::AssetIdParameter, T::AccountId, AccountIdLookupOf<T>) {
	let (asset_id, caller, caller_lookup) = create_default_asset::<T, I>(is_sufficient);
	if !is_sufficient {
		T::Currency::make_free_balance_be(&caller, T::Currency::minimum_balance());
	}
	assert!(Assets::<T, I>::mint(
		SystemOrigin::Signed(caller.clone()).into(),
		asset_id.clone(),
		caller_lookup.clone(),
		amount,
	)
	.is_ok());
	(asset_id, caller, caller_lookup)
}

fn swap_is_sufficient<T: Config<I>, I: 'static>(s: &mut bool) {
	let asset_id = default_asset_id::<T, I>();
	Asset::<T, I>::mutate(&asset_id.into(), |maybe_a| {
		if let Some(ref mut a) = maybe_a {
			core::mem::swap(s, &mut a.is_sufficient)
		}
	});
}

fn add_sufficients<T: Config<I>, I: 'static>(minter: T::AccountId, n: u32) {
	let asset_id = default_asset_id::<T, I>();
	let origin = SystemOrigin::Signed(minter);
	let mut s = true;
	swap_is_sufficient::<T, I>(&mut s);
	for i in 0..n {
		let target = account("sufficient", i, SEED);
		let target_lookup = T::Lookup::unlookup(target);
		assert!(Assets::<T, I>::mint(
			origin.clone().into(),
			asset_id.clone(),
			target_lookup,
			100u32.into(),
		)
		.is_ok());
	}
	swap_is_sufficient::<T, I>(&mut s);
}

/// Blocks `target` as `freezer`, which places the freezer deposit, then hands the freezer role back
/// to `owner`. The deposit then sits on an account that is not whitelisted, as it does when the
/// freezer was rotated or the admin thaws.
fn block_as<T: Config<I>, I: 'static>(
	owner: &T::AccountId,
	freezer: T::AccountId,
	target: T::AccountId,
) {
	let asset_id = default_asset_id::<T, I>();
	let owner_lookup = T::Lookup::unlookup(owner.clone());
	let set_freezer = |freezer: AccountIdLookupOf<T>| {
		assert!(Assets::<T, I>::set_team(
			SystemOrigin::Signed(owner.clone()).into(),
			asset_id.clone(),
			owner_lookup.clone(),
			owner_lookup.clone(),
			freezer,
		)
		.is_ok());
	};
	fund_account_deposits::<T, I>(&freezer, 1);
	set_freezer(T::Lookup::unlookup(freezer.clone()));
	assert!(Assets::<T, I>::block(
		SystemOrigin::Signed(freezer).into(),
		asset_id.clone(),
		T::Lookup::unlookup(target),
	)
	.is_ok());
	set_freezer(owner_lookup.clone());
}

/// Creates `n` blocked accounts with a freezer deposit each, of the kind that costs the most to
/// destroy, as every frozen or blocked account is charged for one of these.
///
/// They hold their own deposit and are blocked by their own freezer, so destroying them releases
/// two deposits per account to two distinct accounts.
///
/// When `AssetAccountDeposit` is zero, releasing a deposit writes nothing and the costliest account
/// is one whose system account is reaped instead: they are those of `add_sufficients`, blocked.
/// `block` takes no freezer deposit for them, so it is placed directly, for its removal to be
/// measured as well.
fn add_blocked_accounts<T: Config<I>, I: 'static>(owner: T::AccountId, n: u32) {
	let asset_id = default_asset_id::<T, I>();
	if T::AssetAccountDeposit::get().is_zero() {
		add_sufficients::<T, I>(owner.clone(), n);
		for i in 0..n {
			let target: T::AccountId = account("sufficient", i, SEED);
			assert!(Assets::<T, I>::block(
				SystemOrigin::Signed(owner.clone()).into(),
				asset_id.clone(),
				T::Lookup::unlookup(target.clone()),
			)
			.is_ok());
			assert!(Assets::<T, I>::take_freezer_deposit(
				&asset_id.clone().into(),
				&target,
				&owner
			)
			.is_ok());
		}
		return;
	}
	for i in 0..n {
		let target: T::AccountId = account("blocked", i, SEED);
		fund_account_deposits::<T, I>(&target, 1);
		assert!(Assets::<T, I>::touch(
			SystemOrigin::Signed(target.clone()).into(),
			asset_id.clone()
		)
		.is_ok());
		block_as::<T, I>(&owner, account("freezer", i, SEED), target);
	}
}

fn live_sufficients<T: Config<I>, I: 'static>(n: u32) -> u32 {
	(0..n)
		.filter(|i| frame_system::Pallet::<T>::account_exists(&account("sufficient", *i, SEED)))
		.count() as u32
}

fn add_approvals<T: Config<I>, I: 'static>(minter: T::AccountId, n: u32) {
	let asset_id = default_asset_id::<T, I>();
	let _ = T::Currency::deposit_creating(
		&minter,
		T::ApprovalDeposit::get() * n.into() + T::Currency::minimum_balance(),
	);
	let minter_lookup = T::Lookup::unlookup(minter.clone());
	let origin = SystemOrigin::Signed(minter);
	Assets::<T, I>::mint(
		origin.clone().into(),
		asset_id.clone(),
		minter_lookup,
		(100 * (n + 1)).into(),
	)
	.unwrap();
	let enough = T::Currency::minimum_balance();
	for i in 0..n {
		let target = account("approval", i, SEED);
		T::Currency::make_free_balance_be(&target, enough);
		let target_lookup = T::Lookup::unlookup(target);
		Assets::<T, I>::approve_transfer(
			origin.clone().into(),
			asset_id.clone(),
			target_lookup,
			100u32.into(),
		)
		.unwrap();
	}
}

fn fund_account_deposits<T: Config<I>, I: 'static>(who: &T::AccountId, n: u32) {
	T::Currency::make_free_balance_be(
		who,
		T::AssetAccountDeposit::get() * n.into() + T::Currency::minimum_balance(),
	);
}

/// Adds `n` approvals for the default asset, each one from a distinct owner.
fn add_approvals_from_distinct_owners<T: Config<I>, I: 'static>(n: u32) {
	let asset_id = default_asset_id::<T, I>();
	let delegate: T::AccountId = account("delegate", 0, SEED);
	let delegate_lookup = T::Lookup::unlookup(delegate);
	let min_balance = T::Currency::minimum_balance();
	let funds = T::ApprovalDeposit::get() + min_balance;
	for i in 0..n {
		let owner: T::AccountId = account("approval_owner", i, SEED);
		T::Currency::make_free_balance_be(&owner, funds);
		Assets::<T, I>::approve_transfer(
			SystemOrigin::Signed(owner).into(),
			asset_id.clone(),
			delegate_lookup.clone(),
			100u32.into(),
		)
		.unwrap();
	}
}

fn assert_last_event<T: Config<I>, I: 'static>(generic_event: <T as Config<I>>::RuntimeEvent) {
	frame_system::Pallet::<T>::assert_last_event(generic_event.into());
}

fn assert_event<T: Config<I>, I: 'static>(generic_event: <T as Config<I>>::RuntimeEvent) {
	frame_system::Pallet::<T>::assert_has_event(generic_event.into());
}

benchmarks_instance_pallet! {
	create {
		let asset_id = default_asset_id::<T, I>();
		let origin = T::CreateOrigin::try_successful_origin(&asset_id.clone().into())
			.map_err(|_| BenchmarkError::Weightless)?;
		let caller = T::CreateOrigin::ensure_origin(origin.clone(), &asset_id.clone().into()).unwrap();
		let caller_lookup = T::Lookup::unlookup(caller.clone());
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());
		// Set `NextAssetId` so the `AutoIncAssetId` write is measured.
		let next_id: T::AssetId = asset_id.clone().into();
		NextAssetId::<T, I>::put(next_id);
	}: _<T::RuntimeOrigin>(origin, asset_id.clone(), caller_lookup, 1u32.into())
	verify {
		assert_last_event::<T, I>(Event::Created { asset_id: asset_id.into(), creator: caller.clone(), owner: caller }.into());
	}

	force_create {
		let asset_id = default_asset_id::<T, I>();
		let caller: T::AccountId = whitelisted_caller();
		let caller_lookup = T::Lookup::unlookup(caller.clone());
		// Set `NextAssetId` so the `AutoIncAssetId` write is measured.
		let next_id: T::AssetId = asset_id.clone().into();
		NextAssetId::<T, I>::put(next_id);
	}: _(SystemOrigin::Root, asset_id.clone(), caller_lookup, true, 1u32.into())
	verify {
		assert_last_event::<T, I>(Event::ForceCreated { asset_id: asset_id.into(), owner: caller }.into());
	}

	start_destroy {
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, 100u32.into());
		Assets::<T, I>::freeze_asset(
			SystemOrigin::Signed(caller.clone()).into(),
			asset_id.clone(),
		)?;
	}:_(SystemOrigin::Signed(caller), asset_id.clone())
	verify {
		assert_last_event::<T, I>(Event::DestructionStarted { asset_id: asset_id.into() }.into());
	}

	destroy_accounts {
		let c in 0 .. T::RemoveItemsLimit::get();
		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		add_sufficients::<T, I>(caller.clone(), c);
		Assets::<T, I>::freeze_asset(
			SystemOrigin::Signed(caller.clone()).into(),
			asset_id.clone(),
		)?;
		Assets::<T,I>::start_destroy(SystemOrigin::Signed(caller.clone()).into(), asset_id.clone())?;
	}:_(SystemOrigin::Signed(caller), asset_id.clone())
	verify {
		assert_last_event::<T, I>(Event::AccountsDestroyed {
			asset_id: asset_id.into(),
			accounts_destroyed: c,
			accounts_remaining: 0,
		}.into());
		for i in 0..c {
			let target: T::AccountId = account("sufficient", i, SEED);
			assert!(!frame_system::Pallet::<T>::account_exists(&target));
		}
	}

	destroy_blocked_accounts {
		let c in 0 .. T::RemoveItemsLimit::get();
		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		add_blocked_accounts::<T, I>(caller.clone(), c);
		let to_reap = if T::AssetAccountDeposit::get().is_zero() { c } else { 0 };
		assert_eq!(live_sufficients::<T, I>(c), to_reap);
		Assets::<T, I>::freeze_asset(
			SystemOrigin::Signed(caller.clone()).into(),
			asset_id.clone(),
		)?;
		Assets::<T,I>::start_destroy(SystemOrigin::Signed(caller.clone()).into(), asset_id.clone())?;
		assert_eq!(FreezerDeposits::<T, I>::iter_prefix(asset_id.clone().into()).count() as u32, c);
	}: destroy_accounts(SystemOrigin::Signed(caller.clone()), asset_id.clone())
	verify {
		assert_last_event::<T, I>(Event::AccountsDestroyed {
			asset_id: asset_id.clone().into(),
			accounts_destroyed: c,
			accounts_remaining: 0,
		}.into());
		assert!(FreezerDeposits::<T, I>::iter_prefix(asset_id.into()).next().is_none());
		assert_eq!(live_sufficients::<T, I>(c), 0);
	}

	destroy_approvals {
		let a in 0 .. T::RemoveItemsLimit::get();
		let (asset_id, caller, _) = create_default_minted_asset::<T, I>(true, 100u32.into());
		add_approvals_from_distinct_owners::<T, I>(a);
		Assets::<T, I>::freeze_asset(
			SystemOrigin::Signed(caller.clone()).into(),
			asset_id.clone(),
		)?;
		Assets::<T,I>::start_destroy(SystemOrigin::Signed(caller.clone()).into(), asset_id.clone())?;
	}:_(SystemOrigin::Signed(caller), asset_id.clone())
	verify {
		assert_last_event::<T, I>(Event::ApprovalsDestroyed {
			asset_id: asset_id.into(),
			approvals_destroyed: a,
			approvals_remaining: 0,
		}.into());
	}

	finish_destroy {
		let (asset_id, caller, caller_lookup) = create_default_asset::<T, I>(true);
		Assets::<T, I>::freeze_asset(
			SystemOrigin::Signed(caller.clone()).into(),
			asset_id.clone(),
		)?;
		Assets::<T,I>::start_destroy(SystemOrigin::Signed(caller.clone()).into(), asset_id.clone())?;
	}:_(SystemOrigin::Signed(caller), asset_id.clone())
	verify {
		assert_last_event::<T, I>(Event::Destroyed {
			asset_id: asset_id.into(),
		}.into()
		);
	}

	mint {
		let (asset_id, caller, caller_lookup) = create_default_asset::<T, I>(true);
		let amount = T::Balance::from(100u32);
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), caller_lookup, amount)
	verify {
		assert_event::<T, I>(Event::Issued { asset_id: asset_id.into(), owner: caller, amount }.into());
	}

	burn {
		let amount = T::Balance::from(100u32);
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, amount);
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), caller_lookup, amount)
	verify {
		assert_event::<T, I>(Event::Burned { asset_id: asset_id.into(), owner: caller, balance: amount }.into());
	}

	transfer {
		let amount = T::Balance::from(100u32);
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, amount);
		let target: T::AccountId = account("target", 0, SEED);
		let target_lookup = T::Lookup::unlookup(target.clone());
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), target_lookup, amount)
	verify {
		assert_event::<T, I>(Event::Transferred { asset_id: asset_id.into(), from: caller, to: target, amount }.into());
	}

	transfer_keep_alive {
		let mint_amount = T::Balance::from(200u32);
		let amount = T::Balance::from(100u32);
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, mint_amount);
		let target: T::AccountId = account("target", 0, SEED);
		let target_lookup = T::Lookup::unlookup(target.clone());
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), target_lookup, amount)
	verify {
		assert!(frame_system::Pallet::<T>::account_exists(&caller));
		assert_event::<T, I>(Event::Transferred { asset_id: asset_id.into(), from: caller, to: target, amount }.into());
	}

	force_transfer {
		let amount = T::Balance::from(100u32);
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, amount);
		let target: T::AccountId = account("target", 0, SEED);
		let target_lookup = T::Lookup::unlookup(target.clone());
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), caller_lookup, target_lookup, amount)
	verify {
		assert_event::<T, I>(
			Event::Transferred { asset_id: asset_id.into(), from: caller, to: target, amount }.into()
		);
	}

	freeze {
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(false, 100u32.into());
		fund_account_deposits::<T, I>(&caller, 1);
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), caller_lookup)
	verify {
		assert!(FreezerDeposits::<T, I>::contains_key(asset_id.clone().into(), &caller));
		assert_last_event::<T, I>(Event::Frozen { asset_id: asset_id.into(), who: caller }.into());
	}

	thaw {
		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		let target: T::AccountId = account("target", 0, SEED);
		let target_lookup = T::Lookup::unlookup(target.clone());
		fund_account_deposits::<T, I>(&target, 1);
		Assets::<T, I>::touch(SystemOrigin::Signed(target.clone()).into(), asset_id.clone())?;
		let freezer: T::AccountId = account("freezer", 0, SEED);
		block_as::<T, I>(&caller, freezer.clone(), target.clone());
		Assets::<T, I>::refund(SystemOrigin::Signed(target.clone()).into(), asset_id.clone(), true)?;
		assert_eq!(
			FreezerDeposits::<T, I>::get(asset_id.clone().into(), &target).map(|(d, _)| d),
			Some(freezer.clone())
		);
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), target_lookup)
	verify {
		assert!(!Account::<T, I>::contains_key(asset_id.clone().into(), &target));
		assert!(T::Currency::reserved_balance(&freezer).is_zero());
		assert_last_event::<T, I>(Event::Thawed { asset_id: asset_id.into(), who: target }.into());
	}

	freeze_asset {
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, 100u32.into());
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone())
	verify {
		assert_last_event::<T, I>(Event::AssetFrozen { asset_id: asset_id.into() }.into());
	}

	thaw_asset {
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, 100u32.into());
		Assets::<T, I>::freeze_asset(
			SystemOrigin::Signed(caller.clone()).into(),
			asset_id.clone(),
		)?;
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone())
	verify {
		assert_last_event::<T, I>(Event::AssetThawed { asset_id: asset_id.into() }.into());
	}

	transfer_ownership {
		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		let target: T::AccountId = account("target", 0, SEED);
		let target_lookup = T::Lookup::unlookup(target.clone());
	}: _(SystemOrigin::Signed(caller), asset_id.clone(), target_lookup)
	verify {
		assert_last_event::<T, I>(Event::OwnerChanged { asset_id: asset_id.into(), owner: target }.into());
	}

	set_team {
		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		let target0 = T::Lookup::unlookup(account("target", 0, SEED));
		let target1 = T::Lookup::unlookup(account("target", 1, SEED));
		let target2 = T::Lookup::unlookup(account("target", 2, SEED));
	}: _(SystemOrigin::Signed(caller), asset_id.clone(), target0, target1, target2)
	verify {
		assert_last_event::<T, I>(Event::TeamChanged {
			asset_id: asset_id.into(),
			issuer: account("target", 0, SEED),
			admin: account("target", 1, SEED),
			freezer: account("target", 2, SEED),
		}.into());
	}

	set_reserves {
		let n in 0 .. MAX_RESERVES;
		let (asset_id, caller, reserves) = create_default_reserves::<T, I>(n);
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());
		let bounded_reserves = reserves.clone().try_into().unwrap();
	}: _(SystemOrigin::Signed(caller), asset_id.clone(), bounded_reserves)
	verify {
		let expected_event = if reserves.is_empty() {
			Event::ReservesRemoved { asset_id: asset_id.into() }
		} else {
			Event::ReservesUpdated { asset_id: asset_id.into(), reserves: reserves }
		};
		assert_last_event::<T, I>(expected_event.into());
	}

	set_metadata {
		let n in 0 .. T::StringLimit::get();
		let s in 0 .. T::StringLimit::get();

		let name = vec![0u8; n as usize];
		let symbol = vec![0u8; s as usize];
		let decimals = 12;

		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());
	}: _(SystemOrigin::Signed(caller), asset_id.clone(), name.clone(), symbol.clone(), decimals)
	verify {
		assert_last_event::<T, I>(Event::MetadataSet { asset_id: asset_id.into(), name, symbol, decimals, is_frozen: false }.into());
	}

	clear_metadata {
		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());
		let dummy = vec![0u8; T::StringLimit::get() as usize];
		let origin = SystemOrigin::Signed(caller.clone()).into();
		Assets::<T, I>::set_metadata(origin, asset_id.clone(), dummy.clone(), dummy, 12)?;
	}: _(SystemOrigin::Signed(caller), asset_id.clone())
	verify {
		assert_last_event::<T, I>(Event::MetadataCleared { asset_id: asset_id.into() }.into());
	}

	force_set_metadata {
		let n in 0 .. T::StringLimit::get();
		let s in 0 .. T::StringLimit::get();

		let name = vec![0u8; n as usize];
		let symbol = vec![0u8; s as usize];
		let decimals = 12;

		let (asset_id, _, _) = create_default_asset::<T, I>(true);

		let origin =
			T::ForceOrigin::try_successful_origin().map_err(|_| BenchmarkError::Weightless)?;
		let call = Call::<T, I>::force_set_metadata {
			id: asset_id.clone(),
			name: name.clone(),
			symbol: symbol.clone(),
			decimals,
			is_frozen: false,
		};
	}: { call.dispatch_bypass_filter(origin)? }
	verify {
		assert_last_event::<T, I>(Event::MetadataSet { asset_id: asset_id.into(), name, symbol, decimals, is_frozen: false }.into());
	}

	force_clear_metadata {
		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());
		let dummy = vec![0u8; T::StringLimit::get() as usize];
		let origin = SystemOrigin::Signed(caller).into();
		Assets::<T, I>::set_metadata(origin, asset_id.clone(), dummy.clone(), dummy, 12)?;

		let origin =
			T::ForceOrigin::try_successful_origin().map_err(|_| BenchmarkError::Weightless)?;
		let call = Call::<T, I>::force_clear_metadata { id: asset_id.clone() };
	}: { call.dispatch_bypass_filter(origin)? }
	verify {
		assert_last_event::<T, I>(Event::MetadataCleared { asset_id: asset_id.into() }.into());
	}

	force_asset_status {
		let (asset_id, caller, caller_lookup) = create_default_asset::<T, I>(true);

		let origin =
			T::ForceOrigin::try_successful_origin().map_err(|_| BenchmarkError::Weightless)?;
		let call = Call::<T, I>::force_asset_status {
			id: asset_id.clone(),
			owner: caller_lookup.clone(),
			issuer: caller_lookup.clone(),
			admin: caller_lookup.clone(),
			freezer: caller_lookup,
			min_balance: 100u32.into(),
			is_sufficient: true,
			is_frozen: false,
		};
	}: { call.dispatch_bypass_filter(origin)? }
	verify {
		assert_last_event::<T, I>(Event::AssetStatusChanged { asset_id: asset_id.into() }.into());
	}

	approve_transfer {
		let (asset_id, caller, _) = create_default_minted_asset::<T, I>(true, 100u32.into());
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());

		let delegate: T::AccountId = account("delegate", 0, SEED);
		let delegate_lookup = T::Lookup::unlookup(delegate.clone());
		let amount = 100u32.into();
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), delegate_lookup, amount)
	verify {
		assert_last_event::<T, I>(Event::ApprovedTransfer { asset_id: asset_id.into(), source: caller, delegate, amount }.into());
	}

	transfer_approved {
		let (asset_id, owner, owner_lookup) = create_default_minted_asset::<T, I>(true, 100u32.into());
		T::Currency::make_free_balance_be(&owner, DepositBalanceOf::<T, I>::max_value());

		let delegate: T::AccountId = account("delegate", 0, SEED);
		whitelist_account!(delegate);
		let delegate_lookup = T::Lookup::unlookup(delegate.clone());
		let amount = 100u32.into();
		let origin = SystemOrigin::Signed(owner.clone()).into();
		Assets::<T, I>::approve_transfer(origin, asset_id.clone(), delegate_lookup, amount)?;

		let dest: T::AccountId = account("dest", 0, SEED);
		let dest_lookup = T::Lookup::unlookup(dest.clone());
	}: _(SystemOrigin::Signed(delegate.clone()), asset_id.clone(), owner_lookup, dest_lookup, amount)
	verify {
		assert!(T::Currency::reserved_balance(&owner).is_zero());
		assert_event::<T, I>(Event::Transferred { asset_id: asset_id.into(), from: owner, to: dest, amount }.into());
	}

	cancel_approval {
		let (asset_id, caller, _) = create_default_minted_asset::<T, I>(true, 100u32.into());
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());

		let delegate: T::AccountId = account("delegate", 0, SEED);
		let delegate_lookup = T::Lookup::unlookup(delegate.clone());
		let amount = 100u32.into();
		let origin = SystemOrigin::Signed(caller.clone()).into();
		Assets::<T, I>::approve_transfer(origin, asset_id.clone(), delegate_lookup.clone(), amount)?;
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), delegate_lookup)
	verify {
		assert_last_event::<T, I>(Event::ApprovalCancelled { asset_id: asset_id.into(), owner: caller, delegate }.into());
	}

	force_cancel_approval {
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, 100u32.into());
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());

		let delegate: T::AccountId = account("delegate", 0, SEED);
		let delegate_lookup = T::Lookup::unlookup(delegate.clone());
		let amount = 100u32.into();
		let origin = SystemOrigin::Signed(caller.clone()).into();
		Assets::<T, I>::approve_transfer(origin, asset_id.clone(), delegate_lookup.clone(), amount)?;
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), caller_lookup, delegate_lookup)
	verify {
		assert_last_event::<T, I>(Event::ApprovalCancelled { asset_id: asset_id.into(), owner: caller, delegate }.into());
	}

	set_min_balance {
		let (asset_id, caller, caller_lookup) = create_default_asset::<T, I>(false);
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), 50u32.into())
	verify {
		assert_last_event::<T, I>(Event::AssetMinBalanceChanged { asset_id: asset_id.into(), new_min_balance: 50u32.into() }.into());
	}

	touch {
		let (asset_id, asset_owner, asset_owner_lookup) = create_default_asset::<T, I>(false);
		let new_account: T::AccountId = account("newaccount", 1, SEED);
		T::Currency::make_free_balance_be(&new_account, DepositBalanceOf::<T, I>::max_value());
		assert_ne!(asset_owner, new_account);
		assert!(!Account::<T, I>::contains_key(asset_id.clone().into(), &new_account));
	}: _(SystemOrigin::Signed(new_account.clone()), asset_id.clone())
	verify {
		assert!(Account::<T, I>::contains_key(asset_id.into(), &new_account));
	}

	touch_other {
		let (asset_id, asset_owner, asset_owner_lookup) = create_default_asset::<T, I>(false);
		let new_account: T::AccountId = account("newaccount", 1, SEED);
		let new_account_lookup = T::Lookup::unlookup(new_account.clone());
		T::Currency::make_free_balance_be(&asset_owner, DepositBalanceOf::<T, I>::max_value());
		assert_ne!(asset_owner, new_account);
		assert!(!Account::<T, I>::contains_key(asset_id.clone().into(), &new_account));
	}: _(SystemOrigin::Signed(asset_owner.clone()), asset_id.clone(), new_account_lookup)
	verify {
		assert!(Account::<T, I>::contains_key(asset_id.into(), &new_account));
	}

	refund {
		let (asset_id, asset_owner, asset_owner_lookup) = create_default_asset::<T, I>(false);
		let new_account: T::AccountId = account("newaccount", 1, SEED);
		T::Currency::make_free_balance_be(&new_account, DepositBalanceOf::<T, I>::max_value());
		assert_ne!(asset_owner, new_account);
		assert!(Assets::<T, I>::touch(
			SystemOrigin::Signed(new_account.clone()).into(),
			asset_id.clone()
		).is_ok());
		// `touch` should reserve balance of the caller according to the `AssetAccountDeposit` amount...
		assert_eq!(T::Currency::reserved_balance(&new_account), T::AssetAccountDeposit::get());
		// ...and also create an `Account` entry.
		assert!(Account::<T, I>::contains_key(asset_id.clone().into(), &new_account));
		// Blocked without a freezer deposit: `refund` looks one up and still removes the account.
		Account::<T, I>::mutate(asset_id.clone().into(), &new_account, |maybe_account| {
			if let Some(account) = maybe_account {
				account.status = AccountStatus::Blocked;
			}
		});
	}: _(SystemOrigin::Signed(new_account.clone()), asset_id.clone(), true)
	verify {
		// `refund`ing should of course repatriate the reserve
		assert!(T::Currency::reserved_balance(&new_account).is_zero());
		assert!(!Account::<T, I>::contains_key(asset_id.into(), &new_account));
	}

	refund_other {
		let (asset_id, asset_owner, asset_owner_lookup) = create_default_asset::<T, I>(false);
		let new_account: T::AccountId = account("newaccount", 1, SEED);
		let new_account_lookup = T::Lookup::unlookup(new_account.clone());
		T::Currency::make_free_balance_be(&asset_owner, DepositBalanceOf::<T, I>::max_value());
		assert_ne!(asset_owner, new_account);
		assert!(Assets::<T, I>::touch_other(
			SystemOrigin::Signed(asset_owner.clone()).into(),
			asset_id.clone(),
			new_account_lookup.clone()
		).is_ok());
		// `touch` should reserve balance of the caller according to the `AssetAccountDeposit` amount...
		assert_eq!(T::Currency::reserved_balance(&asset_owner), T::AssetAccountDeposit::get());
		assert!(Account::<T, I>::contains_key(asset_id.clone().into(), &new_account));
	}: _(SystemOrigin::Signed(asset_owner.clone()), asset_id, new_account_lookup.clone())
	verify {
		// this should repatriate the reserved balance of the freezer
		assert!(T::Currency::reserved_balance(&asset_owner).is_zero());
	}

	block {
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(false, 100u32.into());
		fund_account_deposits::<T, I>(&caller, 1);
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), caller_lookup)
	verify {
		assert!(FreezerDeposits::<T, I>::contains_key(asset_id.clone().into(), &caller));
		assert_last_event::<T, I>(Event::Blocked { asset_id: asset_id.into(), who: caller }.into());
	}

	transfer_all {
		let amount = T::Balance::from(2 * MIN_BALANCE);
		let (asset_id, caller, caller_lookup) = create_default_minted_asset::<T, I>(true, amount);
		let target: T::AccountId = account("target", 0, SEED);
		let target_lookup = T::Lookup::unlookup(target.clone());
	}: _(SystemOrigin::Signed(caller.clone()), asset_id.clone(), target_lookup, false)
	verify {
		assert_event::<T, I>(Event::Transferred { asset_id: asset_id.into(), from: caller, to: target, amount }.into());
	}

	total_issuance {
		use frame_support::traits::fungibles::Inspect;
		let (asset_id, _, _) = create_default_minted_asset::<T, I>(true, 100u32.into());
		let amount;
	}: {
		amount = Pallet::<T, I>::total_issuance(asset_id.into());
	} verify {
		assert_eq!(amount, 100u32.into());
	}

	balance {
		use frame_support::traits::fungibles::Inspect;
		let (asset_id, caller, _) = create_default_minted_asset::<T, I>(true, 100u32.into());
		let amount;
	}: {
		amount = <Pallet<T, I> as Inspect<_>>::total_balance(asset_id.into(), &caller);
	} verify {
		assert_eq!(amount, 100u32.into());
	}

	allowance {
		use frame_support::traits::fungibles::approvals::Inspect;
		let (asset_id, caller, _) = create_default_minted_asset::<T, I>(true, 100u32.into());
		add_approvals::<T, I>(caller.clone(), 1);
		let delegate: T::AccountId = account("approval", 0, SEED);
		let amount;
	}: {
		amount = Pallet::<T, I>::allowance(asset_id.into(), &caller, &delegate);
	} verify {
		assert_eq!(amount, 100u32.into());
	}

	migration_v2_foreign_asset_set_reserve_weight {
		let (id, _, _) = create_default_asset::<T, I>(true);
		let id: <T as pallet::Config<I>>::AssetId = id.into();
		let reserve = T::BenchmarkHelper::create_reserve_id_parameter(42);
	}: {
		let asset_id = Asset::<T, I>::iter_keys().next()
			.ok_or_else(|| BenchmarkError::Override(BenchmarkResult::from_weight(Weight::MAX)))?;
		assert_eq!(id, asset_id);
		let bounded_reserves = vec![reserve.clone()].try_into().unwrap();
		Pallet::<T, I>::unchecked_update_reserves(asset_id, bounded_reserves).unwrap();
	}
	verify {
		assert_eq!(Reserves::<T, I>::get(id)[0], reserve);
	}

	get_metadata {
		let (asset_id, caller, _) = create_default_asset::<T, I>(true);
		T::Currency::make_free_balance_be(&caller, DepositBalanceOf::<T, I>::max_value());
		let name_bytes = vec![0u8; T::StringLimit::get() as usize];
		let symbol_bytes = vec![0u8; T::StringLimit::get() as usize];
		let origin = SystemOrigin::Signed(caller).into();
		Assets::<T, I>::set_metadata(origin, asset_id.clone(), name_bytes.clone(), symbol_bytes.clone(), 12)?;
	}: {
		let _ = Pallet::<T, I>::get_metadata(asset_id.clone().into());
	} verify {
		let metadata = Pallet::<T, I>::get_metadata(asset_id.into());
		assert!(metadata.is_some());
		let metadata = metadata.unwrap();
		assert_eq!(metadata.name.to_vec(), name_bytes);
		assert_eq!(metadata.symbol.to_vec(), symbol_bytes);
		assert_eq!(metadata.decimals, 12);
	}

	impl_benchmark_test_suite!(Assets, crate::mock::new_test_ext(), crate::mock::Test)
}

#[cfg(test)]
mod tests {
	use super::Assets;
	use crate::mock::{new_test_ext, AssetAccountDeposit, Test};
	use frame_support::assert_ok;

	#[test]
	fn destroy_blocked_accounts_without_an_account_deposit() {
		new_test_ext().execute_with(|| {
			AssetAccountDeposit::set(0);
			assert_ok!(Assets::<Test>::test_benchmark_destroy_blocked_accounts());
		});
	}
}
