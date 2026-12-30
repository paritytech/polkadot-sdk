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

//! XCM barriers specific to Asset Hub runtimes.

use core::marker::PhantomData;
use frame_support::traits::{Contains, ProcessMessageError};
use xcm::prelude::*;
use xcm_executor::traits::{DenyExecution, Properties};

/// Denies messages whose leading, not-yet-paid-for `WithdrawAsset` or `ClaimAsset` touches an asset
/// whose id is matched by `Ids`.
///
/// `AllowTopLevelPaidExecutionFrom` lets one asset-loading instruction run *before*
/// `BuyExecution`/`PayFees`. If that instruction is expensive (e.g. it takes an ERC20, which calls
/// into an arbitrary smart contract) and fee payment then fails, the work is never paid for.
/// Use this as a `DenyThenTry` deny rule with `Ids` matching such assets (e.g.
/// [`IsLocalAccountKey20`](crate::IsLocalAccountKey20) for ERC20s): senders must then pay fees
/// with another asset first, i.e. `[WithdrawAsset(fee), PayFees, WithdrawAsset(erc20), ..]`.
///
/// `ClaimAsset` is denied too: `pallet_xcm` claims an asset by withdrawing it from the trap
/// account, which is the same work as a `WithdrawAsset`. The other two instructions that may lead
/// a paid message, `ReceiveTeleportedAsset` and `ReserveAssetDeposited`, are not inspected: they
/// mint and never withdraw. `ERC20Transactor` cannot mint, so for an ERC20 they fail without a
/// contract call.
///
/// Only the first instruction after any `WithComputedOrigin` prefixes (`UniversalOrigin`,
/// `DescendOrigin`) is inspected: it is the only one that may run before fees are paid, and if fee
/// payment fails no error handler or appendix has been registered yet.
///
/// Messages whose weight is already covered by `weight_credit` (e.g. local execution via
/// `pallet_xcm::execute`, paid by the extrinsic) are not denied.
pub struct DenyPreFeeWithdrawOf<Ids>(PhantomData<Ids>);
impl<Ids: Contains<Location>> DenyExecution for DenyPreFeeWithdrawOf<Ids> {
	fn deny_execution<RuntimeCall>(
		origin: &Location,
		instructions: &mut [Instruction<RuntimeCall>],
		max_weight: Weight,
		properties: &mut Properties,
	) -> Result<(), ProcessMessageError> {
		if properties.weight_credit.all_gte(max_weight) {
			return Ok(());
		}
		let first = instructions
			.iter()
			.find(|inst| !matches!(inst, UniversalOrigin(_) | DescendOrigin(_)));
		match first {
			Some(inst @ (WithdrawAsset(assets) | ClaimAsset { assets, .. }))
				if assets.inner().iter().any(|a| Ids::contains(&a.id.0)) =>
			{
				tracing::debug!(
					target: "xcm::barriers",
					?origin, ?inst,
					"DenyPreFeeWithdrawOf: denied taking a matched asset before paying fees",
				);
				Err(ProcessMessageError::Unsupported)
			},
			_ => Ok(()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::IsLocalAccountKey20;
	use alloc::{vec, vec::Vec};

	type Deny = DenyPreFeeWithdrawOf<IsLocalAccountKey20>;

	const ERC20: [u8; 20] = [7u8; 20];

	fn erc20(amount: u128) -> Asset {
		(AccountKey20 { network: None, key: ERC20 }, amount).into()
	}

	fn native(amount: u128) -> Asset {
		(Parent, amount).into()
	}

	fn check(
		instructions: Vec<Instruction<()>>,
		weight_credit: Weight,
	) -> Result<(), ProcessMessageError> {
		let mut instructions = instructions;
		let mut properties = Properties { weight_credit, message_id: None };
		Deny::deny_execution(
			&Location::new(1, [Parachain(2000)]),
			&mut instructions,
			Weight::from_parts(1_000, 1_000),
			&mut properties,
		)
	}

	fn buy_execution() -> Instruction<()> {
		BuyExecution { fees: native(1), weight_limit: Unlimited }
	}

	#[test]
	fn denies_matched_asset_in_leading_withdraw() {
		for assets in [vec![erc20(1)], vec![native(1), erc20(1)]] {
			let msg = vec![WithdrawAsset(assets.into()), ClearOrigin, buy_execution()];
			assert_eq!(check(msg, Weight::zero()), Err(ProcessMessageError::Unsupported));
		}
	}

	#[test]
	fn denies_matched_asset_in_leading_claim() {
		for assets in [vec![erc20(1)], vec![native(1), erc20(1)]] {
			let claim = ClaimAsset { assets: assets.into(), ticket: Here.into() };
			let msg = vec![claim.clone(), ClearOrigin, buy_execution()];
			assert_eq!(check(msg, Weight::zero()), Err(ProcessMessageError::Unsupported));

			let prefix = DescendOrigin([Parachain(1000)].into());
			let msg = vec![prefix, claim, PayFees { asset: native(1) }];
			assert_eq!(check(msg, Weight::zero()), Err(ProcessMessageError::Unsupported));
		}
	}

	#[test]
	fn denies_matched_asset_after_computed_origin_prefixes() {
		let msg = vec![
			UniversalOrigin(GlobalConsensus(NetworkId::Kusama)),
			DescendOrigin([Parachain(1000)].into()),
			DescendOrigin([AccountId32 { network: None, id: [1u8; 32] }].into()),
			WithdrawAsset(erc20(1).into()),
			buy_execution(),
		];
		assert_eq!(check(msg, Weight::zero()), Err(ProcessMessageError::Unsupported));
	}

	#[test]
	fn allows_matched_asset_after_fees_are_paid() {
		let msg = vec![
			WithdrawAsset(native(1).into()),
			PayFees { asset: native(1) },
			WithdrawAsset(erc20(1).into()),
			DepositAsset { assets: AllCounted(1).into(), beneficiary: Here.into() },
		];
		assert_eq!(check(msg, Weight::zero()), Ok(()));

		let msg = vec![
			ClaimAsset { assets: native(1).into(), ticket: Here.into() },
			PayFees { asset: native(1) },
			ClaimAsset { assets: erc20(1).into(), ticket: Here.into() },
			DepositAsset { assets: AllCounted(1).into(), beneficiary: Here.into() },
		];
		assert_eq!(check(msg, Weight::zero()), Ok(()));
	}

	#[test]
	fn allows_unmatched_assets_and_other_leading_instructions() {
		let msg = vec![WithdrawAsset(native(1).into()), buy_execution()];
		assert_eq!(check(msg, Weight::zero()), Ok(()));

		let msg = vec![
			UnpaidExecution { weight_limit: Unlimited, check_origin: None },
			WithdrawAsset(erc20(1).into()),
		];
		assert_eq!(check(msg, Weight::zero()), Ok(()));

		assert_eq!(check(vec![], Weight::zero()), Ok(()));
	}

	#[test]
	fn allows_messages_covered_by_weight_credit() {
		let msg = vec![WithdrawAsset(erc20(1).into()), buy_execution()];
		assert_eq!(check(msg.clone(), Weight::from_parts(1_000, 1_000)), Ok(()));
		// Partial credit does not count.
		assert_eq!(
			check(msg, Weight::from_parts(1_000, 999)),
			Err(ProcessMessageError::Unsupported)
		);
	}
}
