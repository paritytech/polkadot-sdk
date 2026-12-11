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

use codec::{Decode, Encode};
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
fn implicit_refund_refunds_the_whole_surplus() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(2, 2));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// The whole surplus is refunded, as the message already paid for the refund work: `4` of
	// `Here` on top of the `6` leftover fees, all trapped.
	assert_eq!(outcome.weight_used(), Weight::from_parts(8, 8));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 10u128).into()]);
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
	vm.set_total_surplus(Weight::from_parts(2, 2));

	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(vm.total_refunded(), &Weight::from_parts(2, 2));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// The explicit refund took the whole surplus, so the end of the message does not refund
	// again: only holding, the refund of `4` and the leftover fees of `6`, is trapped.
	assert_eq!(outcome.weight_used(), Weight::from_parts(8, 8));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 10u128).into()]);
}

#[test]
fn surplus_accrued_after_explicit_refund_is_refunded_at_the_end() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(1, 1));

	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(vm.total_refunded(), &Weight::from_parts(1, 1));

	// More surplus after the explicit refund, e.g. from an error handler that never ran.
	vm.set_total_surplus(Weight::from_parts(2, 2));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// The `(1, 1)` left is refunded too. Holding has the two refunds of `1` and the leftover
	// fees of `6`.
	assert_eq!(outcome.weight_used(), Weight::from_parts(8, 8));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 8u128).into()]);
}

#[test]
fn refund_holding_cannot_take_stays_in_fees_and_is_trapped_on_its_own() {
	let mut vm = executor_with_leftover_fees();
	vm.set_total_surplus(Weight::from_parts(2, 2));
	// Holding is empty and its limit zero, so a refund in `Here` cannot be added to it.
	vm.set_holding_limit(0);

	// The instruction succeeds, but the refund of `4` joins the leftover fees of `6` in `fees`
	// and not in holding.
	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(vm.total_refunded(), &Weight::from_parts(2, 2));
	assert_eq!(get_first_fungible(vm.holding()), None);
	assert_eq!(get_first_fungible(vm.fees()).unwrap(), (Here, 10u128).into());
	assert_eq!(asset_list(TRAPPED_ASSETS), []);

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));

	// Holding still has no room, so they are trapped on their own.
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
fn leftover_fees_holding_cannot_take_stay_in_fees_and_are_trapped_on_their_own() {
	let mut vm = executor_with_leftover_fees();
	vm.set_holding_limit(0);

	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(get_first_fungible(vm.holding()), None);
	assert_eq!(get_first_fungible(vm.fees()).unwrap(), (Here, 6u128).into());

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));

	assert_eq!(outcome.weight_used(), Weight::from_parts(10, 10));
	assert_eq!(asset_list(TRAPPED_ASSETS), [(Here, 6u128).into()]);
}

/// Withdraws `assets` from the sender into holding.
fn withdraw_into_holding(vm: &mut XcmExecutor<XcmConfig>, assets: Vec<Asset>) {
	for asset in &assets {
		add_asset(SENDER, asset.clone());
	}
	assert!(vm.bench_process(Xcm(vec![WithdrawAsset(assets.into())])).is_ok());
}

/// The assets of a register, in order.
fn asset_list_of(assets: &crate::AssetsInHolding) -> Vec<Asset> {
	assets.assets_iter().collect()
}

/// `count` assets other than `Here`.
fn other_assets(count: u128) -> Vec<Asset> {
	(1..=count).map(|index| (GeneralIndex(index), 10u128).into()).collect()
}

/// Asserts that a `ClaimAsset` can name every trapped batch.
fn assert_trapped_batches_are_claimable() {
	for batch in trapped_asset_batches() {
		let encoded = Assets::from(batch).encode();
		assert!(Assets::decode(&mut &encoded[..]).is_ok());
	}
}

#[test]
fn leftover_fees_already_in_holding_need_no_free_slot() {
	let mut vm = executor_with_leftover_fees();
	withdraw_into_holding(&mut vm, vec![(Here, 5u128).into()]);
	vm.set_total_surplus(Weight::from_parts(2, 2));
	// Holding has `Here` and a single free slot, which is kept for the refund.
	vm.set_holding_limit(1);

	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());

	// The `5` in holding, the refund of `4` and the leftover fees of `6`.
	assert_eq!(get_first_fungible(vm.holding()).unwrap(), (Here, 15u128).into());
	assert_eq!(get_first_fungible(vm.fees()), None);
}

#[test]
fn leftover_fees_new_to_holding_need_a_free_slot() {
	let mut vm = executor_with_leftover_fees();
	withdraw_into_holding(&mut vm, other_assets(2));
	// Holding is at capacity with two assets other than `Here`.
	vm.set_holding_limit(1);

	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());

	// The leftover fees stay in `fees`.
	assert_eq!(vm.holding().len(), 2);
	assert_eq!(get_first_fungible(vm.fees()).unwrap(), (Here, 6u128).into());
}

#[test]
fn refund_and_fees_holding_cannot_take_are_trapped_on_their_own() {
	let mut vm = executor_with_leftover_fees();
	// Holding is at capacity with 20 assets other than `Here`, the most a `ClaimAsset` can name.
	let others = other_assets(20);
	withdraw_into_holding(&mut vm, others.clone());
	vm.set_total_surplus(Weight::from_parts(2, 2));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	// The refund of `4` and the leftover fees of `6` leave the trapped holding as it was.
	assert_eq!(outcome.weight_used(), Weight::from_parts(8, 8));
	assert_eq!(trapped_asset_batches(), [others, vec![(Here, 10u128).into()]]);
	assert_trapped_batches_are_claimable();
}

#[test]
fn refund_and_fees_join_the_holding_trap_when_they_fit() {
	let mut vm = executor_with_leftover_fees();
	// Holding has one free slot.
	withdraw_into_holding(&mut vm, other_assets(19));
	vm.set_total_surplus(Weight::from_parts(2, 2));

	let outcome = vm.bench_post_process(Weight::from_parts(10, 10));
	assert!(matches!(outcome, Outcome::Complete { .. }));

	let batches = trapped_asset_batches();
	assert_eq!(batches.len(), 1);
	assert_eq!(batches[0].len(), 20);
	assert!(batches[0].contains(&(Here, 10u128).into()));
	assert_trapped_batches_are_claimable();
}

/// A `ReportError` to the parent, which charges a delivery fee of `1` of `Here`.
fn report_error() -> Xcm<TestCall> {
	let response_info =
		QueryResponseInfo { destination: Parent.into(), query_id: 0, max_weight: Weight::zero() };
	Xcm(vec![ReportError(response_info)])
}

/// Makes `RefundSurplus` refund `(2, 2)` of weight with holding empty and without room, so that
/// the refund stays in `fees`. Holding gets its room back afterwards.
fn refund_into_fees(vm: &mut XcmExecutor<XcmConfig>) {
	assert_eq!(vm.holding().len(), 0);
	vm.set_total_surplus(Weight::from_parts(2, 2));
	vm.set_holding_limit(0);
	assert!(vm.bench_process(Xcm(vec![RefundSurplus])).is_ok());
	assert_eq!(vm.total_refunded(), &Weight::from_parts(2, 2));
	assert_eq!(vm.holding().len(), 0);
	vm.set_holding_limit(MaxAssetsIntoHolding::get() as usize);
}

#[test]
fn refund_in_fees_after_buy_execution_does_not_pay_delivery_fees() {
	add_asset(SENDER, (Here, 4u128));
	// The `4` withdrawn is all spent on the weight of `(2, 2)`, so holding ends up empty.
	let xcm = Xcm::<TestCall>(vec![
		WithdrawAsset((Here, 4u128).into()),
		BuyExecution {
			fees: (Here, 4u128).into(),
			weight_limit: Limited(Weight::from_parts(2, 2)),
		},
	]);
	let (mut vm, _) = instantiate_executor(SENDER, xcm.clone());
	assert!(vm.bench_process(xcm).is_ok());

	refund_into_fees(&mut vm);
	assert_eq!(asset_list_of(vm.fees()), [(Here, 4u128).into()]);

	withdraw_into_holding(&mut vm, vec![(Here, 5u128).into()]);
	assert!(vm.bench_process(report_error()).is_ok());

	// `PayFees` was not used, so the delivery fee of `1` comes from holding.
	assert_eq!(asset_list_of(vm.holding()), [(Here, 4u128).into()]);
	assert_eq!(asset_list_of(vm.fees()), [(Here, 4u128).into()]);
}

#[test]
fn refund_in_fees_after_pay_fees_pays_delivery_fees() {
	let mut vm = executor_with_leftover_fees();

	refund_into_fees(&mut vm);
	// The refund of `4` and the leftover fees of `6`.
	assert_eq!(asset_list_of(vm.fees()), [(Here, 10u128).into()]);

	withdraw_into_holding(&mut vm, vec![(Here, 5u128).into()]);
	assert!(vm.bench_process(report_error()).is_ok());

	// The delivery fee of `1` comes from `fees`, which has the asset given to `PayFees`.
	assert_eq!(asset_list_of(vm.holding()), [(Here, 5u128).into()]);
	assert_eq!(asset_list_of(vm.fees()), [(Here, 9u128).into()]);
}

#[test]
fn delivery_fees_use_the_pay_fees_asset_and_not_a_refund_in_another_asset() {
	let fee_asset = || AssetId(GeneralIndex(5).into());
	set_trader_asset(fee_asset());
	enable_asset_exchange();
	add_asset(SENDER, (fee_asset(), 100u128));
	let xcm = Xcm::<TestCall>::builder()
		.withdraw_asset((fee_asset(), 100u128))
		.pay_fees((fee_asset(), 10u128))
		.deposit_asset(All, RECIPIENT)
		.build();
	let (mut vm, _) = instantiate_executor(SENDER, xcm.clone());
	assert!(vm.bench_process(xcm).is_ok());
	assert_eq!(asset_list_of(vm.fees()), [(fee_asset(), 6u128).into()]);

	// The refund comes in `Here`, as it can from a tuple of traders when the message also buys
	// weight with another asset. `Here` sorts before the asset given to `PayFees`.
	set_trader_asset(Here);
	refund_into_fees(&mut vm);
	assert_eq!(asset_list_of(vm.fees()), [(Here, 4u128).into(), (fee_asset(), 6u128).into()]);

	assert!(vm.bench_process(report_error()).is_ok());

	// The delivery fee of `1` of `Here` is paid by swapping the asset given to `PayFees`.
	assert_eq!(asset_list_of(vm.fees()), [(Here, 4u128).into(), (fee_asset(), 5u128).into()]);
}
