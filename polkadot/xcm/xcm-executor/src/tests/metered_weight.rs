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

//! Metered weight tests, see [`TransactAsset::metered_weight_limit`](crate::traits::TransactAsset).
//!
//! Weight costs `ref_time + proof_size` of `Here`, see [`price`]. Every message weighs
//! [`INSTRUCTIONS`]. Each move of [`metered_asset_id`] uses [`COST`] and may use up to [`LIMIT`].
//! Each purchase of metered weight from the fees register uses [`PURCHASE`] on top.

use xcm::prelude::*;

use super::mock::*;
use crate::{traits::WeightBounds, ExecuteXcm, XcmExecutor};

const SENDER: [u8; 32] = [0; 32];
const RECIPIENT: [u8; 32] = [1; 32];

/// Instruction weight of any message.
const INSTRUCTIONS: Weight = Weight::from_parts(2, 2);
/// Metered weight of one withdrawal or deposit of the metered asset.
const COST: Weight = Weight::from_parts(3, 3);
/// Max metered weight of one withdrawal or deposit of the metered asset.
const LIMIT: Weight = Weight::from_parts(4, 4);
/// Metered weight of the trader's work for one purchase of metered weight: the weight
/// `TestWeigher` gives `PayFees` plus the one it gives `RefundSurplus`.
const PURCHASE: Weight = Weight::from_parts(4, 4);
/// Metered weight reserve of every message.
const RESERVE: Weight = Weight::from_parts(20, 20);

/// What `weight` costs in `Here`, see `set_linear_weight_price`.
fn price(weight: Weight) -> u128 {
	(weight.ref_time() + weight.proof_size()).into()
}

fn metered_asset(amount: u128) -> Asset {
	(metered_asset_id(), amount).into()
}

/// Gives `SENDER` `1000` of `Here` and `10` of the metered asset.
fn setup(reserve: Weight) {
	set_linear_weight_price();
	set_metered_weight_reserve(reserve);
	set_metered_asset_cost(COST, LIMIT);
	add_asset(SENDER, (Here, 1000u128));
	add_asset(SENDER, metered_asset(10));
}

/// Executes `xcm` as `SENDER`, without weight credit.
fn execute(xcm: Xcm<TestCall>) -> Outcome {
	XcmExecutor::<XcmConfig>::prepare_and_execute(
		SENDER,
		xcm,
		&mut [0; 32],
		Weight::MAX,
		Weight::zero(),
	)
}

fn here_balance(who: [u8; 32]) -> u128 {
	asset_list(who)
		.into_iter()
		.find_map(|asset| match (asset.id == AssetId(Here.into()), asset.fun) {
			(true, Fungible(amount)) => Some(amount),
			_ => None,
		})
		.unwrap_or(0)
}

fn metered_balance(who: [u8; 32]) -> u128 {
	asset_list(who)
		.into_iter()
		.find_map(|asset| match (asset.id == metered_asset_id(), asset.fun) {
			(true, Fungible(amount)) => Some(amount),
			_ => None,
		})
		.unwrap_or(0)
}

/// `withdraw 1000 Here; pay fees; withdraw metered asset; deposit all`.
fn paying_transfer(fees: u128) -> Xcm<TestCall> {
	Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, fees))
		.withdraw_asset(metered_asset(10))
		.deposit_asset(All, RECIPIENT)
		.build()
}

/// `withdraw metered asset; deposit all`, which pays for nothing itself.
fn unpaid_transfer() -> Xcm<TestCall> {
	Xcm::<TestCall>::builder_unsafe()
		.withdraw_asset(metered_asset(10))
		.deposit_asset(All, RECIPIENT)
		.build()
}

#[test]
fn message_weight_includes_the_reserve() {
	setup(RESERVE);
	let weight_of = |limit| {
		XcmExecutor::<XcmConfig>::prepare(unpaid_transfer(), limit).map(|pre| {
			use xcm::latest::PreparedMessage;
			pre.weight_of()
		})
	};
	assert_eq!(weight_of(Weight::MAX).unwrap(), INSTRUCTIONS + RESERVE);
	// Both have to fit in the weight limit.
	assert!(weight_of(INSTRUCTIONS + RESERVE).is_ok());
	assert!(weight_of(INSTRUCTIONS + RESERVE - Weight::from_parts(1, 0)).is_err());
	assert!(weight_of(RESERVE - Weight::from_parts(0, 1)).is_err());
	// The weigher still reports the instruction weight only.
	assert_eq!(TestWeigher::weight(&mut unpaid_transfer(), Weight::MAX).unwrap(), INSTRUCTIONS);
}

#[test]
fn pay_fees_message_pays_for_the_metered_weight_it_uses() {
	setup(RESERVE);

	let outcome = execute(paying_transfer(500));

	// Used: the instruction weight, and a purchase and a move for each of the two instructions
	// that move the metered asset.
	let metered = (PURCHASE + COST) * 2;
	assert_eq!(outcome, Outcome::Complete { used: INSTRUCTIONS + metered });
	assert_eq!(metered_balance(RECIPIENT), 10);
	assert_eq!(here_balance(RECIPIENT), 500);
	// `PayFees` paid for the instructions. Each move bought its limit and got the unused part
	// back.
	assert_eq!(here_balance(TRAPPED_ASSETS), 500 - price(INSTRUCTIONS) - price(metered));
}

#[test]
fn purchase_weight_has_to_fit_in_the_reserve() {
	// Enough for the withdrawal and its purchase. Less than `PURCHASE` is left for the deposit.
	let reserve = PURCHASE + COST + PURCHASE - Weight::from_parts(1, 1);
	setup(reserve);

	let outcome = execute(paying_transfer(500));

	// Nothing is bought for the deposit, so it has no metered weight.
	assert_eq!(
		outcome,
		Outcome::Incomplete {
			used: INSTRUCTIONS + PURCHASE + COST,
			error: InstructionError {
				index: 3,
				error: XcmError::FailedToTransactAsset("out of metered weight"),
			},
		}
	);
	assert_eq!(metered_balance(RECIPIENT), 0);
	let paid = price(INSTRUCTIONS) + price(PURCHASE + COST);
	assert_eq!(here_balance(TRAPPED_ASSETS), 1000 - paid);
}

#[test]
fn metered_weight_is_limited_by_what_the_fees_register_can_pay() {
	setup(RESERVE);

	// The withdrawal wants `PURCHASE + LIMIT`. The fees left after `PayFees` pay for the purchase
	// and for a budget just below `COST`.
	let budget = COST - Weight::from_parts(1, 1);
	let affordable = PURCHASE + budget;
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, price(INSTRUCTIONS) + price(affordable)))
		.withdraw_asset(metered_asset(10))
		.build();
	let outcome = execute(xcm);

	// The withdrawal used its whole budget and failed.
	assert_eq!(
		outcome,
		Outcome::Incomplete {
			used: INSTRUCTIONS + affordable,
			error: InstructionError {
				index: 2,
				error: XcmError::FailedToTransactAsset("out of metered weight"),
			},
		}
	);
	// Failed and rolled back, but paid.
	assert_eq!(metered_balance(SENDER), 10);
	assert_eq!(here_balance(TRAPPED_ASSETS), 1000 - price(INSTRUCTIONS) - price(affordable));
}

#[test]
fn metered_weight_is_paid_for_before_it_is_used() {
	setup(RESERVE);
	// The withdrawal makes weight unaffordable: later purchases fail.
	set_fail_buy_weight_after_metered_move();
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, 500u128))
		.withdraw_asset(metered_asset(10))
		.build();

	let outcome = execute(xcm);

	let metered = PURCHASE + COST;
	assert_eq!(outcome, Outcome::Complete { used: INSTRUCTIONS + metered });
	assert_eq!(metered_balance(TRAPPED_ASSETS), 10);
	// The withdrawal bought its limit first, so what it used is paid and the rest refunded.
	assert_eq!(here_balance(TRAPPED_ASSETS), 1000 - price(INSTRUCTIONS) - price(metered));
}

#[test]
fn one_move_uses_at_most_the_limit_of_its_asset() {
	setup(RESERVE);
	// More than `LIMIT`, within `RESERVE`.
	set_metered_asset_cost(Weight::from_parts(5, 5), LIMIT);
	let xcm = Xcm::<TestCall>::builder_unsafe().withdraw_asset(metered_asset(10)).build();

	let outcome = execute(xcm);

	assert_eq!(
		outcome,
		Outcome::Incomplete {
			used: INSTRUCTIONS + LIMIT,
			error: InstructionError {
				index: 0,
				error: XcmError::FailedToTransactAsset("out of metered weight"),
			},
		}
	);
	assert_eq!(metered_balance(SENDER), 10);
}

#[test]
fn pay_fees_message_has_no_metered_weight_before_paying() {
	setup(RESERVE);
	let xcm = Xcm::<TestCall>::builder_unsafe()
		.withdraw_asset(metered_asset(10))
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, 500u128))
		.deposit_asset(All, RECIPIENT)
		.build();

	let outcome = execute(xcm);

	assert!(matches!(
		outcome,
		Outcome::Incomplete { error: InstructionError { index: 0, .. }, .. }
	));
	assert_eq!(metered_balance(SENDER), 10);
	assert_eq!(here_balance(SENDER), 1000);
}

#[test]
fn claiming_uses_metered_weight_that_the_message_pays_for() {
	setup(RESERVE);
	add_asset(TRAPPED_ASSETS, metered_asset(10));
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, 500u128))
		.claim_asset(metered_asset(10), Here)
		.deposit_asset(All, RECIPIENT)
		.build();

	let outcome = execute(xcm);

	// The claim and the deposit each used a purchase and `COST`.
	let metered = (PURCHASE + COST) * 2;
	assert_eq!(outcome, Outcome::Complete { used: INSTRUCTIONS + metered });
	assert_eq!(metered_balance(RECIPIENT), 10);
	assert_eq!(metered_balance(TRAPPED_ASSETS), 0);
	// What is left of the fees is trapped.
	assert_eq!(here_balance(TRAPPED_ASSETS), 500 - price(INSTRUCTIONS) - price(metered));
}

#[test]
fn claiming_has_no_metered_weight_before_paying() {
	setup(RESERVE);
	add_asset(TRAPPED_ASSETS, metered_asset(10));
	let xcm = Xcm::<TestCall>::builder_unsafe()
		.claim_asset(metered_asset(10), Here)
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, 500u128))
		.deposit_asset(All, RECIPIENT)
		.build();

	let outcome = execute(xcm);

	assert!(matches!(
		outcome,
		Outcome::Incomplete {
			error: InstructionError { index: 0, error: XcmError::UnknownClaim },
			..
		}
	));
	assert_eq!(metered_balance(TRAPPED_ASSETS), 10);
	assert_eq!(here_balance(SENDER), 1000);
}

#[test]
fn buy_execution_message_has_no_metered_weight() {
	setup(RESERVE);
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 1000u128))
		.buy_execution((Here, 500u128), Unlimited)
		.withdraw_asset(metered_asset(10))
		.deposit_asset(All, RECIPIENT)
		.build();

	let outcome = execute(xcm);

	assert!(matches!(
		outcome,
		Outcome::Incomplete { error: InstructionError { index: 2, .. }, .. }
	));
	assert_eq!(metered_balance(SENDER), 10);
}

#[test]
fn message_that_pays_for_nothing_uses_the_reserve_without_buying_it() {
	setup(RESERVE);

	let outcome = execute(unpaid_transfer());

	assert_eq!(outcome, Outcome::Complete { used: INSTRUCTIONS + COST + COST });
	assert_eq!(metered_balance(RECIPIENT), 10);
	assert_eq!(here_balance(SENDER), 1000);
}

#[test]
fn metered_weight_is_limited_by_the_reserve() {
	// Enough for the withdrawal, but not for the deposit after it.
	let reserve = Weight::from_parts(5, 5);
	setup(reserve);

	let outcome = execute(unpaid_transfer());

	// The failed deposit used the rest of the reserve.
	assert_eq!(
		outcome,
		Outcome::Incomplete {
			used: INSTRUCTIONS + reserve,
			error: InstructionError {
				index: 1,
				error: XcmError::FailedToTransactAsset("out of metered weight"),
			},
		}
	);
	assert_eq!(metered_balance(RECIPIENT), 0);
}

#[test]
fn message_without_reserve_has_no_metered_weight() {
	setup(Weight::zero());

	let outcome = execute(unpaid_transfer());

	assert!(matches!(
		outcome,
		Outcome::Incomplete { error: InstructionError { index: 0, .. }, .. }
	));
	assert_eq!(metered_balance(SENDER), 10);
}

#[test]
fn unused_reserve_is_not_refunded_as_surplus() {
	setup(RESERVE);
	// Moving `Here` uses no metered weight.
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, 500u128))
		.refund_surplus()
		.deposit_asset(All, RECIPIENT)
		.build();

	let outcome = execute(xcm);

	assert_eq!(outcome, Outcome::Complete { used: INSTRUCTIONS });
	// Only the instruction price is gone: the reserve was never bought, so nothing to refund.
	assert_eq!(here_balance(RECIPIENT), 1000 - price(INSTRUCTIONS));
}
