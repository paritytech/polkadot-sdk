// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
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

//! Refund tests for `TakeFirstAssetTrader` with a fee that charges the max of ref time and proof
//! size, like `BlockRatioFee`.
//!
//! The refund for a surplus is `charge(weight_held) - charge(weight_held - surplus)`, not
//! `charge(surplus)`.

use crate::{test_helpers::asset_to_holding, *};
use core::cell::Cell;
use frame_support::traits::tokens::{
	DepositConsequence, Fortitude, Preservation, Provenance, WithdrawConsequence,
};
use sp_runtime::DispatchError;
use xcm_executor::traits::Error;

type TestAccountId = u32;
type TestAssetId = Location;
type TestBalance = u128;

struct TestAssets;
impl MatchesFungibles<TestAssetId, TestBalance> for TestAssets {
	fn matches_fungibles(a: &Asset) -> Result<(TestAssetId, TestBalance), Error> {
		match a {
			Asset { fun: Fungible(amount), id: AssetId(_id) } => {
				Ok((Location::new(0, [GeneralIndex(1)]), *amount))
			},
			_ => Err(Error::AssetNotHandled),
		}
	}
}
impl fungibles::Inspect<TestAccountId> for TestAssets {
	type AssetId = TestAssetId;
	type Balance = TestBalance;
	fn total_issuance(_: Self::AssetId) -> Self::Balance {
		0
	}
	fn minimum_balance(_: Self::AssetId) -> Self::Balance {
		0
	}
	fn balance(_: Self::AssetId, _: &TestAccountId) -> Self::Balance {
		0
	}
	fn total_balance(_: Self::AssetId, _: &TestAccountId) -> Self::Balance {
		0
	}
	fn reducible_balance(
		_: Self::AssetId,
		_: &TestAccountId,
		_: Preservation,
		_: Fortitude,
	) -> Self::Balance {
		0
	}
	fn can_deposit(
		_: Self::AssetId,
		_: &TestAccountId,
		_: Self::Balance,
		_: Provenance,
	) -> DepositConsequence {
		DepositConsequence::Success
	}
	fn can_withdraw(
		_: Self::AssetId,
		_: &TestAccountId,
		_: Self::Balance,
	) -> WithdrawConsequence<Self::Balance> {
		WithdrawConsequence::Success
	}
	fn asset_exists(_: Self::AssetId) -> bool {
		true
	}
}
impl fungibles::Mutate<TestAccountId> for TestAssets {}
impl fungibles::Balanced<TestAccountId> for TestAssets {
	type OnDropCredit = fungibles::DecreaseIssuance<TestAccountId, Self>;
	type OnDropDebt = fungibles::IncreaseIssuance<TestAccountId, Self>;
}
impl fungibles::Unbalanced<TestAccountId> for TestAssets {
	fn handle_dust(_: fungibles::Dust<TestAccountId, Self>) {}
	fn write_balance(
		_: Self::AssetId,
		_: &TestAccountId,
		_: Self::Balance,
	) -> Result<Option<Self::Balance>, DispatchError> {
		Ok(None)
	}
	fn set_total_issuance(_: Self::AssetId, _: Self::Balance) {}
}

/// Charges one unit per unit of the larger of the two weight dimensions.
struct MaxComponentFeeCharger;
impl ChargeWeightInFungibles<TestAccountId, TestAssets> for MaxComponentFeeCharger {
	fn charge_weight_in_fungibles(
		_: <TestAssets as fungibles::Inspect<TestAccountId>>::AssetId,
		weight: Weight,
	) -> Result<<TestAssets as fungibles::Inspect<TestAccountId>>::Balance, XcmError> {
		Ok(fee(weight))
	}
}

fn fee(weight: Weight) -> u128 {
	weight.ref_time().max(weight.proof_size()).into()
}

thread_local! {
	static KEPT_FEE: Cell<u128> = const { Cell::new(0) };
}
struct RecordKeptFee;
impl OnUnbalancedT<fungibles::Credit<TestAccountId, TestAssets>> for RecordKeptFee {
	fn on_unbalanced(credit: fungibles::Credit<TestAccountId, TestAssets>) {
		KEPT_FEE.with(|kept| kept.set(kept.get() + credit.peek()));
	}
}

type Trader = TakeFirstAssetTrader<
	TestAccountId,
	MaxComponentFeeCharger,
	TestAssets,
	TestAssets,
	RecordKeptFee,
>;

fn refunded_amount(refund: Option<AssetsInHolding>) -> u128 {
	refund
		.map(|holding| {
			holding.fungible_assets_iter().fold(0, |total, asset| match asset.fun {
				Fungible(amount) => total + amount,
				_ => total,
			})
		})
		.unwrap_or(0)
}

/// Buys `bought` paying exactly its fee, refunds each new surplus in turn and returns the
/// amount refunded for each of them along with the fee kept by the trader once dropped.
///
/// Surplus is offered like `XcmExecutor::refund_surplus` does: each time, all the surplus not yet
/// refunded is offered, so a surplus refunded with nothing is offered again with the next one.
/// Any refund counts the whole surplus offered as refunded, as the executor accrues all of it to
/// `total_refunded`.
fn buy_then_refund(bought: Weight, surpluses: &[Weight]) -> (Vec<u128>, u128) {
	KEPT_FEE.with(|kept| kept.set(0));
	let context = XcmContext { origin: None, message_id: XcmHash::default(), topic: None };
	let mut trader = <Trader as WeightTrader>::new();
	let payment = asset_to_holding((Here, fee(bought)).into());
	let change = trader.buy_weight(bought, payment, &context).unwrap();
	assert!(change.is_empty());
	let mut not_refunded = Weight::zero();
	let refunds = surpluses
		.iter()
		.map(|surplus| {
			not_refunded = not_refunded.saturating_add(*surplus);
			let refund = trader.refund_weight(not_refunded, &context);
			if refund.is_some() {
				not_refunded = Weight::zero();
			}
			let refund = refunded_amount(refund);
			assert_eq!(
				trader.fee_held.as_ref().map_or(0, |credit| credit.peek()),
				fee(trader.weight_held),
			);
			refund
		})
		.collect();
	drop(trader);
	(refunds, KEPT_FEE.with(|kept| kept.get()))
}

#[test]
fn ref_time_only_surplus_does_not_refund_proof_size_fee() {
	// Refunding `fee(surplus)` would give back 90 or 100 of the 100 paid and leave the
	// proof size used almost or fully free.
	for surplus in [Weight::from_parts(90, 0), Weight::from_parts(100, 0)] {
		let (refunds, kept) = buy_then_refund(Weight::from_parts(100, 60), &[surplus]);
		assert_eq!(refunds, vec![40], "surplus {surplus:?}");
		assert_eq!(kept, 60, "surplus {surplus:?}");
	}
}

#[test]
fn surplus_keeps_fee_of_weight_kept() {
	let bought = Weight::from_parts(100, 60);
	for (surplus, expected_refund) in [
		(Weight::from_parts(0, 60), 0),
		(Weight::from_parts(30, 0), 30),
		(Weight::from_parts(40, 0), 40),
		(Weight::from_parts(41, 0), 40),
		(Weight::from_parts(50, 50), 50),
		(Weight::from_parts(80, 10), 50),
		(Weight::from_parts(100, 60), 100),
		(Weight::from_parts(1_000, 0), 40),
		(Weight::from_parts(1_000, 1_000), 100),
	] {
		let (refunds, kept) = buy_then_refund(bought, &[surplus]);
		assert_eq!(refunds, vec![expected_refund], "surplus {surplus:?}");
		assert_eq!(kept, fee(bought) - expected_refund, "surplus {surplus:?}");
	}
}

#[test]
fn successive_refunds_keep_fee_of_weight_kept() {
	let (refunds, kept) = buy_then_refund(
		Weight::from_parts(100, 60),
		&[
			Weight::from_parts(40, 0),
			Weight::from_parts(0, 30),
			Weight::from_parts(30, 0),
			Weight::from_parts(0, 30),
			Weight::from_parts(30, 0),
		],
	);
	assert_eq!(refunds, vec![40, 0, 30, 0, 30]);
	assert_eq!(kept, 0);
}

#[test]
fn splitting_surplus_refunds_the_same_as_refunding_it_at_once() {
	let bought = Weight::from_parts(100, 60);
	let splits: &[&[Weight]] = &[
		&[Weight::from_parts(90, 0)],
		&[Weight::from_parts(10, 0); 9],
		&[Weight::from_parts(30, 20), Weight::from_parts(60, 0), Weight::from_parts(0, 10)],
		&[Weight::from_parts(0, 60), Weight::from_parts(90, 0)],
	];
	for split in splits {
		let total_surplus = split.iter().fold(Weight::zero(), |total, surplus| total + *surplus);
		let (refunds, kept) = buy_then_refund(bought, split);
		let refunded: u128 = refunds.iter().sum();
		assert_eq!(refunded, fee(bought) - fee(bought - total_surplus), "{split:?}");
		assert_eq!(kept, fee(bought - total_surplus), "{split:?}");
	}
}

#[test]
fn ref_time_only_refunds_worth_nothing_do_not_release_ref_time() {
	KEPT_FEE.with(|kept| kept.set(0));
	let context = XcmContext { origin: None, message_id: XcmHash::default(), topic: None };
	let mut trader = <Trader as WeightTrader>::new();
	// Proof size sets the fee (100); 90 of it is padding that is never used.
	let bought = Weight::from_parts(60, 100);
	let change = trader.buy_weight(bought, asset_to_holding((Here, fee(bought)).into()), &context);
	assert!(change.unwrap().is_empty());
	// A ref time only surplus is worth nothing while proof size sets the fee. The executor offers
	// it again on every `RefundSurplus`, as nothing was refunded for it.
	for _ in 0..3 {
		assert!(trader.refund_weight(Weight::from_parts(20, 0), &context).is_none());
		assert_eq!(trader.weight_held, bought);
	}
	// The proof size padding is released along with the ref time surplus offered again. The
	// weight kept is (40, 10), so its fee (40) is kept.
	let refund = trader.refund_weight(Weight::from_parts(20, 90), &context);
	assert_eq!(refunded_amount(refund), 60);
	assert_eq!(trader.weight_held, Weight::from_parts(40, 10));
	drop(trader);
	assert_eq!(KEPT_FEE.with(|kept| kept.get()), fee(Weight::from_parts(40, 10)));
}
