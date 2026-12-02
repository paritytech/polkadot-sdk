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

//! Refund tests for `UsingComponents` with a `WeightToFee` that is not linear in weight.
//!
//! The refund for a surplus is `fee(weight_held) - fee(weight_held - surplus)`, so the trader
//! keeps the fee of the weight it still holds. Refunding `fee(surplus)` instead lets a surplus made
//! of only one dimension refund the fee paid for the other dimension, which is then used for free.

use super::*;
use crate::tests::pay::mock::{new_test_ext, AccountId, Balances};
use frame_support::{
	traits::{
		fungible::{Balanced, Credit},
		Imbalance, OnUnbalanced,
	},
	weights::WeightToFee as WeightToFeeT,
};

/// Charges one unit per unit of the larger of the two weight dimensions, like `BlockRatioFee`
/// does.
pub struct MaxComponentWeightToFee;
impl WeightToFeeT for MaxComponentWeightToFee {
	type Balance = u128;
	fn weight_to_fee(weight: &Weight) -> Self::Balance {
		weight.ref_time().max(weight.proof_size()).into()
	}
}

fn fee(weight: Weight) -> u128 {
	MaxComponentWeightToFee::weight_to_fee(&weight)
}

parameter_types! {
	pub NativeLocation: Location = Here.into_location();
	/// The fee kept by the trader when it is dropped.
	pub static KeptFee: u128 = 0;
}

pub struct RecordKeptFee;
impl OnUnbalanced<Credit<AccountId, Balances>> for RecordKeptFee {
	fn on_nonzero_unbalanced(credit: Credit<AccountId, Balances>) {
		KeptFee::set(KeptFee::get() + credit.peek());
	}
}

type Trader =
	UsingComponents<MaxComponentWeightToFee, NativeLocation, AccountId, Balances, RecordKeptFee>;

fn context() -> XcmContext {
	XcmContext { origin: None, message_id: XcmHash::default(), topic: None }
}

fn native_payment(amount: u128) -> AssetsInHolding {
	AssetsInHolding::new_from_fungible_credit(
		AssetId(Here.into()),
		Box::new(Balances::issue(amount)),
	)
}

fn native_amount(holding: &Option<AssetsInHolding>) -> u128 {
	holding
		.as_ref()
		.and_then(|holding| holding.fungible.get(&AssetId(Here.into())))
		.map(|credit| credit.amount())
		.unwrap_or(0)
}

/// Buys `bought` paying exactly its fee, refunds each surplus in turn and returns the amount
/// refunded for each of them along with the fee kept by the trader once dropped.
fn buy_then_refund(bought: Weight, surpluses: &[Weight]) -> (Vec<u128>, u128) {
	KeptFee::set(0);
	let mut trader = Trader::new();
	let change = trader
		.buy_weight(bought, native_payment(fee(bought)), &context())
		.expect("payment covers the fee; qed");
	assert!(change.is_empty());
	let refunds = surpluses
		.iter()
		.map(|surplus| native_amount(&trader.refund_weight(*surplus, &context())))
		.collect();
	drop(trader);
	(refunds, KeptFee::get())
}

#[test]
fn ref_time_only_surplus_does_not_refund_proof_size_fee() {
	new_test_ext().execute_with(|| {
		// The fee is set by ref time (100), proof size alone would cost 60.
		let bought = Weight::from_parts(100, 60);
		// The surplus is ref time only, so the proof size was used in full and its fee (60)
		// must be kept. Refunding `fee(surplus)` would give back 90 and keep only 10.
		let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(90, 0)]);
		assert_eq!(refunds, vec![40]);
		assert_eq!(kept, 60);
	});
}

#[test]
fn whole_ref_time_surplus_does_not_refund_whole_fee() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// Refunding `fee(surplus)` would refund the whole fee and the proof size used would be
		// free.
		let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(100, 0)]);
		assert_eq!(refunds, vec![40]);
		assert_eq!(kept, 60);
	});
}

#[test]
fn surplus_in_dimension_that_does_not_set_the_fee_refunds_nothing() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// Ref time still sets the fee of the weight kept, so nothing is refunded.
		for surplus in [Weight::from_parts(0, 30), Weight::from_parts(0, 60)] {
			let (refunds, kept) = buy_then_refund(bought, &[surplus]);
			assert_eq!(refunds, vec![0], "surplus {surplus:?}");
			assert_eq!(kept, 100, "surplus {surplus:?}");
		}
	});
}

#[test]
fn surplus_in_dimension_that_sets_the_fee_refunds_until_other_dimension_takes_over() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// Up to 40 of ref time can be refunded at full price, beyond that proof size sets the
		// fee of what is kept.
		for (surplus_ref_time, expected_refund) in
			[(1, 1), (30, 30), (39, 39), (40, 40), (41, 40), (70, 40), (100, 40)]
		{
			let surplus = Weight::from_parts(surplus_ref_time, 0);
			let (refunds, kept) = buy_then_refund(bought, &[surplus]);
			assert_eq!(refunds, vec![expected_refund], "surplus {surplus:?}");
			assert_eq!(kept, 100 - expected_refund, "surplus {surplus:?}");
			assert_eq!(kept, fee(bought - surplus), "surplus {surplus:?}");
		}
	});
}

#[test]
fn surplus_in_both_dimensions_keeps_fee_of_weight_kept() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		for (surplus, expected_refund) in [
			// Kept (50, 10): ref time sets the fee.
			(Weight::from_parts(50, 50), 50),
			// Kept (50, 30): ref time sets the fee.
			(Weight::from_parts(50, 30), 50),
			// Kept (20, 50): proof size sets the fee.
			(Weight::from_parts(80, 10), 50),
			// Kept (10, 10).
			(Weight::from_parts(90, 50), 90),
		] {
			let (refunds, kept) = buy_then_refund(bought, &[surplus]);
			assert_eq!(refunds, vec![expected_refund], "surplus {surplus:?}");
			assert_eq!(kept, fee(bought - surplus), "surplus {surplus:?}");
		}
	});
}

#[test]
fn surplus_of_one_dimension_refunds_nothing_when_dimensions_are_equal() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 100);
		for surplus in [Weight::from_parts(100, 0), Weight::from_parts(0, 100)] {
			let (refunds, kept) = buy_then_refund(bought, &[surplus]);
			assert_eq!(refunds, vec![0], "surplus {surplus:?}");
			assert_eq!(kept, 100, "surplus {surplus:?}");
		}
	});
}

#[test]
fn whole_surplus_refunds_whole_fee() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		let (refunds, kept) = buy_then_refund(bought, &[bought]);
		assert_eq!(refunds, vec![100]);
		assert_eq!(kept, 0);
	});
}

#[test]
fn surplus_larger_than_bought_is_capped_per_dimension() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// Capped to (100, 0).
		let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(1_000, 0)]);
		assert_eq!(refunds, vec![40]);
		assert_eq!(kept, 60);
		// Capped to the whole weight bought.
		let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(1_000, 1_000)]);
		assert_eq!(refunds, vec![100]);
		assert_eq!(kept, 0);
	});
}

#[test]
fn nothing_is_refunded_after_whole_weight_is_refunded() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		let (refunds, kept) = buy_then_refund(bought, &[bought, Weight::from_parts(1, 1), bought]);
		assert_eq!(refunds, vec![100, 0, 0]);
		assert_eq!(kept, 0);
	});
}

#[test]
fn successive_refunds_keep_fee_of_weight_kept() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		let (refunds, kept) = buy_then_refund(
			bought,
			&[
				// Kept (60, 60): fee 60.
				Weight::from_parts(40, 0),
				// Kept (60, 30): fee 60.
				Weight::from_parts(0, 30),
				// Kept (30, 30): fee 30.
				Weight::from_parts(30, 0),
				// Kept (30, 0): fee 30.
				Weight::from_parts(0, 30),
				// Kept (0, 0): fee 0.
				Weight::from_parts(30, 0),
			],
		);
		assert_eq!(refunds, vec![40, 0, 30, 0, 30]);
		assert_eq!(kept, 0);
	});
}

#[test]
fn splitting_surplus_refunds_the_same_as_refunding_it_at_once() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		let splits: &[&[Weight]] = &[
			&[Weight::from_parts(90, 0)],
			&[Weight::from_parts(45, 0), Weight::from_parts(45, 0)],
			&[Weight::from_parts(10, 0); 9],
			&[Weight::from_parts(30, 20), Weight::from_parts(60, 0), Weight::from_parts(0, 10)],
			&[Weight::from_parts(0, 30), Weight::from_parts(90, 0), Weight::from_parts(0, 30)],
			&[Weight::from_parts(0, 60), Weight::from_parts(90, 0)],
		];
		for split in splits {
			let total_surplus =
				split.iter().fold(Weight::zero(), |total, surplus| total + *surplus);
			let (refunds, kept) = buy_then_refund(bought, split);
			let refunded: u128 = refunds.iter().sum();
			assert_eq!(refunded, fee(bought) - fee(bought - total_surplus), "split {split:?}");
			assert_eq!(kept, fee(bought - total_surplus), "split {split:?}");
		}
	});
}

#[test]
fn refunds_after_buying_twice_never_exceed_what_was_paid() {
	new_test_ext().execute_with(|| {
		KeptFee::set(0);
		let mut trader = Trader::new();
		// Each purchase is priced on its own: 100 + 100 = 200 paid for (100, 100), whose fee
		// on its own is only 100.
		for bought in [Weight::from_parts(100, 0), Weight::from_parts(0, 100)] {
			let change = trader
				.buy_weight(bought, native_payment(fee(bought)), &context())
				.expect("payment covers the fee; qed");
			assert!(change.is_empty());
		}
		// Kept (0, 100): fee 100.
		let refund = trader.refund_weight(Weight::from_parts(100, 0), &context());
		assert_eq!(native_amount(&refund), 0);
		// Kept (0, 0): fee 0.
		let refund = trader.refund_weight(Weight::from_parts(0, 100), &context());
		assert_eq!(native_amount(&refund), 100);
		drop(trader);
		// The extra paid for buying in two parts is not refunded.
		assert_eq!(KeptFee::get(), 100);
	});
}

#[test]
fn linear_weight_to_fee_refunds_fee_of_surplus() {
	pub struct SumWeightToFee;
	impl WeightToFeeT for SumWeightToFee {
		type Balance = u128;
		fn weight_to_fee(weight: &Weight) -> Self::Balance {
			(weight.ref_time() + weight.proof_size()).into()
		}
	}
	type LinearTrader =
		UsingComponents<SumWeightToFee, NativeLocation, AccountId, Balances, RecordKeptFee>;

	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		for surplus in [
			Weight::from_parts(90, 0),
			Weight::from_parts(0, 60),
			Weight::from_parts(50, 50),
			Weight::from_parts(100, 60),
		] {
			KeptFee::set(0);
			let mut trader = LinearTrader::new();
			let change = trader
				.buy_weight(
					bought,
					native_payment(SumWeightToFee::weight_to_fee(&bought)),
					&context(),
				)
				.expect("payment covers the fee; qed");
			assert!(change.is_empty());
			let refund = trader.refund_weight(surplus, &context());
			// With a linear fee the difference of fees is the fee of the surplus.
			assert_eq!(
				native_amount(&refund),
				SumWeightToFee::weight_to_fee(&surplus),
				"surplus {surplus:?}"
			);
			drop(trader);
			assert_eq!(
				KeptFee::get(),
				SumWeightToFee::weight_to_fee(&(bought - surplus)),
				"surplus {surplus:?}"
			);
		}
	});
}
