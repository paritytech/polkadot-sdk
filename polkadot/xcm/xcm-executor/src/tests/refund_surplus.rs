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

//! Unit tests for refunding surplus weight, through `RefundSurplus` and at the end of a message.

use xcm::prelude::*;

use super::mock::*;
use crate::XcmExecutor;

const SENDER: [u8; 32] = [0; 32];
const RECIPIENT: [u8; 32] = [1; 32];

/// Runs a message that pays `10` of `Here` into the `fees` register. The message weighs `(2, 2)`
/// and costs `4`, so `6` is left in `fees` and holding is empty.
fn executor_with_leftover_fees() -> XcmExecutor<XcmConfig> {
	add_asset(SENDER, (Here, 100u128));
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((Here, 100u128))
		.pay_fees((Here, 10u128))
		.deposit_asset(All, RECIPIENT)
		.build();
	let (mut vm, _) = instantiate_executor(SENDER, xcm.clone());
	assert!(vm.bench_process(xcm).is_ok());
	assert_eq!(get_first_fungible(vm.holding()), None);
	assert_eq!(get_first_fungible(vm.fees()).unwrap(), (Here, 6u128).into());
	vm
}

#[test]
fn implicit_refund_is_charged_the_refund_surplus_weight() {
	let mut vm = executor_with_leftover_fees();
	// Twice the `(2, 2)` a `RefundSurplus` weighs.
	vm.set_total_surplus(Weight::from_parts(4, 4));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));
	let used = outcome.weight_used();

	// The refund work is charged, so `(2, 2)` of the surplus is refunded: `4` of `Here` on top of
	// the `6` leftover fees, all trapped.
	assert_eq!(used, Weight::from_parts(8, 8));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 10u128).into()]);
}

#[test]
fn implicit_refund_is_skipped_when_the_surplus_does_not_cover_it() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(1, 1));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));
	let used = outcome.weight_used();

	// Nothing is refunded and nothing is charged.
	assert_eq!(used, Weight::from_parts(9, 9));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 6u128).into()]);
}

#[test]
fn implicit_refund_is_skipped_when_the_surplus_equals_its_weight() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(2, 2));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));
	let used = outcome.weight_used();

	assert_eq!(used, Weight::from_parts(8, 8));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 6u128).into()]);
}

#[test]
fn refund_lands_in_holding_when_it_fits() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(2, 2));

	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());

	assert_eq!(vm.total_refunded(), &Weight::from_parts(2, 2));
	// The refund of `4` and the leftover fees of `6` are both in holding.
	assert_eq!(get_first_fungible(vm.holding()).unwrap(), (Here, 10u128).into());
	assert_eq!(get_first_fungible(vm.fees()), None);
	assert_eq!(asset_list(TRAPPED_ASSETS), []);
}

#[test]
fn implicit_refund_after_explicit_refund_is_a_noop() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(4, 4));

	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(vm.total_refunded(), &Weight::from_parts(4, 4));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// The explicit refund took the whole surplus, so the end of the message neither charges nor
	// refunds again: only holding, the refund of `4` and the leftover fees of `6`, is trapped.
	assert_eq!(outcome.weight_used(), Weight::from_parts(6, 6));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 10u128).into()]);
}

#[test]
fn surplus_accrued_after_explicit_refund_is_charged_at_the_end() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(1, 1));

	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(vm.total_refunded(), &Weight::from_parts(1, 1));

	// More surplus after the explicit refund, e.g. from an error handler that never ran.
	vm.set_total_surplus(Weight::from_parts(5, 5));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// `(4, 4)` is left to refund, `(2, 2)` of it is charged and the trader refunds the `(1, 1)` it
	// has left, `1` of `Here`. Holding has the two refunds of `1` and the leftover fees of `6`.
	assert_eq!(outcome.weight_used(), Weight::from_parts(7, 7));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 8u128).into()]);
}

#[test]
fn implicit_refund_is_charged_in_every_dimension() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(6, 3));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// `(2, 2)` is charged and `(4, 1)` refunded. The trader refunds only the `(2, 1)` it has, `2`
	// of `Here`.
	assert_eq!(outcome.weight_used(), Weight::from_parts(6, 9));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 8u128).into()]);
}

/// Ends a message with `surplus`, which covers the `(2, 2)` of a `RefundSurplus` in only one
/// dimension, and checks that nothing is refunded and nothing is charged.
fn assert_implicit_refund_is_skipped(surplus: Weight) {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(surplus);

	let xcm_weight = Weight::from_parts(10, 10);
	let outcome = vm.bench_post_process(xcm_weight);
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// The refund work would not be paid for in one dimension: only the leftover fees of `6` are
	// trapped.
	assert_eq!(outcome.weight_used(), xcm_weight.saturating_sub(surplus));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 6u128).into()]);
}

#[test]
fn implicit_refund_is_skipped_when_the_surplus_does_not_cover_its_proof_size() {
	assert_implicit_refund_is_skipped(Weight::from_parts(6, 1));
}

#[test]
fn implicit_refund_is_skipped_when_the_surplus_does_not_cover_its_ref_time() {
	assert_implicit_refund_is_skipped(Weight::from_parts(1, 6));
}

#[test]
fn implicit_refund_is_charged_when_a_paid_trader_refunds_nothing() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(2, 2));

	// The trader refunds the whole `(2, 2)` it was paid for and has nothing left.
	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(vm.total_refunded(), &Weight::from_parts(2, 2));

	// More surplus after the explicit refund, e.g. from an error handler that never ran.
	vm.set_total_surplus(Weight::from_parts(5, 5));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// `(3, 3)` is left to refund. The trader is asked for `(1, 1)` and refunds nothing, but the
	// `(2, 2)` of asking it is still charged. Holding has the refund of `4` and the leftover fees
	// of `6`.
	assert_eq!(outcome.weight_used(), Weight::from_parts(7, 7));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 10u128).into()]);
}

#[test]
fn refund_holding_cannot_take_fails_and_is_left_to_the_end() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(4, 4));
	// Holding is empty and its limit zero, so a refund in `Here` cannot be added to it.
	vm.set_holding_limit(0);

	let error = vm.bench_process(Xcm(vec![RefundSurplus])).unwrap_err();

	// Nothing is refunded or trapped and the leftover fees stay in `fees`.
	assert_eq!(error.index, 0);
	assert_eq!(error.xcm_error, XcmError::HoldingWouldOverflow);
	assert_eq!(vm.total_refunded(), &Weight::zero());
	assert_eq!(asset_list(TRAPPED_ASSETS), []);
	assert_eq!(get_first_fungible(vm.fees()).unwrap(), (Here, 6u128).into());

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));

	// The end of the message refunds `(2, 2)` of the surplus, `4` of `Here`, into holding with the
	// leftover fees of `6`, and holding is trapped.
	assert_eq!(outcome.weight_used(), Weight::from_parts(8, 8));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 10u128).into()]);
}

#[test]
fn unpaid_refund_surplus_succeeds_with_holding_at_capacity() {
	let xcm =
		Xcm::<TestCall>(vec![UnpaidExecution { weight_limit: Unlimited, check_origin: None }]);
	let (mut vm, _) = instantiate_executor(SENDER, xcm.clone());
	assert!(vm.bench_process(xcm).is_ok());
	vm.set_total_surplus(Weight::from_parts(2, 2));
	vm.set_holding_limit(0);

	// Nothing was paid, so there is no refund for holding to take.
	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(vm.total_refunded(), &Weight::zero());
}

#[test]
fn leftover_fees_holding_cannot_take_fail_and_are_left_to_the_end() {
	let mut vm = executor_with_leftover_fees();
	vm.set_holding_limit(0);

	let error = vm.bench_process(Xcm(vec![RefundSurplus])).unwrap_err();

	assert_eq!(error.xcm_error, XcmError::HoldingWouldOverflow);
	assert_eq!(get_first_fungible(vm.holding()), None);
	assert_eq!(get_first_fungible(vm.fees()).unwrap(), (Here, 6u128).into());

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));

	assert_eq!(outcome.weight_used(), Weight::from_parts(10, 10));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 6u128).into()]);
}

#[test]
fn implicit_refund_is_taken_by_holding_at_capacity_and_trapped() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(4, 4));
	vm.set_holding_limit(0);

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	assert_eq!(outcome.weight_used(), Weight::from_parts(8, 8));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 10u128).into()]);
}
