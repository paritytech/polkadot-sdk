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

//! Metered weight tests, see [`crate::metered_weight`].
//!
//! Every message weighs `(2, 2)`, costing `4` of `Here` (`ref_time * proof_size`). Each move of
//! [`metered_asset_id`] uses [`COST`], costing `9`.

use xcm::prelude::*;

use super::mock::*;
use crate::{traits::WeightBounds, ExecuteXcm, XcmExecutor};

const SENDER: [u8; 32] = [0; 32];
const RECIPIENT: [u8; 32] = [1; 32];

/// Instruction weight of any message.
const INSTRUCTIONS: Weight = Weight::from_parts(2, 2);
/// Metered weight of one withdrawal or deposit of the metered asset.
const COST: Weight = Weight::from_parts(3, 3);
/// Metered weight reserve of every message.
const RESERVE: Weight = Weight::from_parts(10, 10);

fn metered_asset(amount: u128) -> Asset {
	(metered_asset_id(), amount).into()
}

/// Gives `SENDER` `1000` of `Here` and `10` of the metered asset.
fn setup(reserve: Weight) {
	set_metered_weight_reserve(reserve);
	set_metered_asset_cost(COST);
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
fn pay_fees_message_buys_the_metered_weight_it_uses() {
	setup(RESERVE);

	let outcome = execute(paying_transfer(500));

	// Used: the instruction weight and two moves of the metered asset.
	assert_eq!(outcome, Outcome::Complete { used: INSTRUCTIONS + COST + COST });
	assert_eq!(metered_balance(RECIPIENT), 10);
	assert_eq!(here_balance(RECIPIENT), 500);
	// `PayFees` paid `4`, each move `9` for its `COST`. The rest is left.
	assert_eq!(here_balance(TRAPPED_ASSETS), 500 - 4 - 9 - 9);
}

#[test]
fn metered_weight_is_limited_by_what_the_fees_register_can_pay() {
	setup(RESERVE);

	// `25` is left after `PayFees`: it buys `(2, 2)` for `4`, less than `COST`.
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, 4u128 + 25))
		.withdraw_asset(metered_asset(10))
		.build();
	let outcome = execute(xcm);

	assert!(matches!(
		outcome,
		Outcome::Incomplete { error: InstructionError { index: 2, .. }, .. }
	));
	// Failed and rolled back, but paid: `4` for instructions, `4` for metered weight.
	assert_eq!(metered_balance(SENDER), 10);
	assert_eq!(here_balance(TRAPPED_ASSETS), 1000 - 4 - 4);
}

#[test]
fn escrow_is_forfeited_if_it_no_longer_buys_the_metered_weight_used() {
	setup(RESERVE);
	// The withdrawal makes weight 100 times more expensive while it runs.
	set_weight_price_after_metered_move(100);
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 1000u128))
		.pay_fees((Here, 500u128))
		.withdraw_asset(metered_asset(10))
		.build();

	let outcome = execute(xcm);

	// The withdrawal went through, and its weight counts.
	assert_eq!(outcome, Outcome::Complete { used: INSTRUCTIONS + COST });
	assert_eq!(metered_balance(TRAPPED_ASSETS), 10);
	// `100`, the `RESERVE` price, was held. `COST` now costs `900`, so all of it is lost.
	assert_eq!(here_balance(TRAPPED_ASSETS), 1000 - 4 - 100);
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
	assert_eq!(here_balance(RECIPIENT), 1000 - 4);
}
