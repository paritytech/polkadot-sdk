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

//! The ERC20 Asset Transactor.

use alloc::boxed::Box;
use core::marker::PhantomData;
use ethereum_standards::IERC20;
use frame_support::{
	defensive_assert,
	traits::{
		fungible::Inspect,
		tokens::imbalance::{
			ImbalanceAccounting, UnsafeConstructorDestructor, UnsafeManualAccounting,
		},
		OriginTrait,
	},
	weights::WeightMeter,
};
use frame_system::pallet_prelude::OriginFor;
use pallet_revive::{
	precompiles::alloy::{
		primitives::{Address, U256 as EU256},
		sol_types::SolCall,
	},
	AddressMapper, ContractResult, ExecConfig, MomentOf, TransactionLimits,
};
use sp_core::{Get, H160, H256, U256};
use sp_runtime::{traits::Zero, Weight};
use xcm::latest::prelude::*;
use xcm_executor::{
	traits::{ConvertLocation, Error as MatchError, MatchesFungibles, TransactAsset},
	AssetsInHolding,
};

type BalanceOf<T> = <<T as pallet_revive::Config>::Currency as Inspect<
	<T as frame_system::Config>::AccountId,
>>::Balance;

/// An Asset Transactor that deals with ERC20 tokens.
///
/// Each move calls the token's `transfer` with metered weight from the executor's meter (see
/// [`TransactAsset::metered_weight_limit`]). The message pays for what it uses. Without metered
/// weight the call is not made, so the weigher must reserve some, see
/// `xcm_builder::WithMeteredWeightReserve`.
///
/// A call has two costs. The contract's execution is metered and capped at `WeightLimit`. The
/// work of `pallet-revive` around it has the fixed weight of `pallet_revive::WeightInfo::call`,
/// as for the `pallet_revive::call` extrinsic. It is paid before the call.
///
/// A credit in holding stands for the same amount of tokens in the checking account. That needs
/// a token whose `transfer` moves exactly the amount asked. Only deployed contracts are moved:
/// precompile-exposed assets are not allowed as they can move more, as `pallet-assets` does when it
/// sweeps dust. A contract that moves another amount puts only its own token at risk. Precompile
/// assets should be handled using their native location instead of precompiled ERC20 "wrapper".
pub struct ERC20Transactor<
	T,
	Matcher,
	AccountIdConverter,
	WeightLimit,
	StorageDepositLimit,
	AccountId,
	TransfersCheckingAccount,
>(
	PhantomData<(
		T,
		Matcher,
		AccountIdConverter,
		WeightLimit,
		StorageDepositLimit,
		AccountId,
		TransfersCheckingAccount,
	)>,
);

/// A minimal imbalance tracking type that holds an ERC20 token amount.
///
/// This type implements the necessary imbalance accounting traits but does not perform
/// runtime-level balance enforcement. It's used to track ERC20 token amounts within XCM
/// asset holdings, where the actual balance constraints are enforced by the ERC20 smart
/// contract itself rather than the runtime.
struct Erc20Credit(u128);
impl UnsafeConstructorDestructor<u128> for Erc20Credit {
	fn unsafe_clone(&self) -> Box<dyn ImbalanceAccounting<u128>> {
		Box::new(Erc20Credit(self.0))
	}
	fn forget_imbalance(&mut self) -> u128 {
		let amount = self.0;
		self.0 = 0;
		amount
	}
}

impl UnsafeManualAccounting<u128> for Erc20Credit {
	fn saturating_subsume(&mut self, mut other: Box<dyn ImbalanceAccounting<u128>>) {
		let amount = other.forget_imbalance();
		self.0 = self.0.saturating_add(amount);
	}
}

impl ImbalanceAccounting<u128> for Erc20Credit {
	fn amount(&self) -> u128 {
		self.0
	}
	fn saturating_take(&mut self, amount: u128) -> Box<dyn ImbalanceAccounting<u128>> {
		let new = self.0.min(amount);
		self.0 = self.0 - new;
		Box::new(Erc20Credit(new))
	}
}

impl<
		T: pallet_revive::Config,
		Matcher,
		AccountIdConverter,
		WeightLimit,
		StorageDepositLimit,
		AccountId,
		TransfersCheckingAccount,
	>
	ERC20Transactor<
		T,
		Matcher,
		AccountIdConverter,
		WeightLimit,
		StorageDepositLimit,
		AccountId,
		TransfersCheckingAccount,
	>
{
	/// The weight of one contract call that `bare_call` does not report: the work around the
	/// contract's execution.
	fn call_base_weight() -> Weight {
		<<T as pallet_revive::Config>::WeightInfo as pallet_revive::WeightInfo>::call()
	}

	/// Pays for the base weight of one call to `token` from `meter`, then checks that `token` is
	/// a deployed contract, see [`ERC20Transactor`].
	///
	/// Without that weight nothing is read and the call must not be made. The base weight covers
	/// the storage read of the check: the call reads the same item.
	fn prepare_call(token: &H160, meter: &mut WeightMeter) -> Result<(), XcmError> {
		meter
			.try_consume(Self::call_base_weight())
			.map_err(|_| XcmError::FailedToTransactAsset("No metered weight for the ERC20 call"))?;
		if pallet_revive::AccountInfo::<T>::is_contract(token) {
			Ok(())
		} else {
			tracing::debug!(
				target: "xcm::transactor::erc20", ?token, "Not a deployed contract",
			);
			Err(XcmError::FailedToTransactAsset("ERC20 is not a deployed contract"))
		}
	}
}

impl<
		AccountId: Eq + Clone,
		T: pallet_revive::Config<AccountId = AccountId>,
		AccountIdConverter: ConvertLocation<AccountId>,
		Matcher: MatchesFungibles<H160, u128>,
		WeightLimit: Get<Weight>,
		StorageDepositLimit: Get<BalanceOf<T>>,
		TransfersCheckingAccount: Get<AccountId>,
	> TransactAsset
	for ERC20Transactor<
		T,
		Matcher,
		AccountIdConverter,
		WeightLimit,
		StorageDepositLimit,
		AccountId,
		TransfersCheckingAccount,
	>
where
	BalanceOf<T>: Into<U256> + TryFrom<U256>,
	MomentOf<T>: Into<U256>,
	T::Hash: frame_support::traits::IsType<H256>,
{
	fn can_check_in(_origin: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
		// We don't support teleports.
		Err(XcmError::Unimplemented)
	}

	fn check_in(_origin: &Location, _what: &Asset, _context: &XcmContext) {
		// We don't support teleports.
	}

	fn can_check_out(_destination: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
		// We don't support teleports.
		Err(XcmError::Unimplemented)
	}

	fn check_out(_destination: &Location, _what: &Asset, _context: &XcmContext) {
		// We don't support teleports.
	}

	fn metered_weight_limit(what: &Asset) -> Weight {
		if Matcher::matches_fungibles(what).is_ok() {
			WeightLimit::get().saturating_add(Self::call_base_weight())
		} else {
			Weight::zero()
		}
	}

	fn withdraw_asset(
		what: &Asset,
		who: &Location,
		context: Option<&XcmContext>,
	) -> Result<AssetsInHolding, XcmError> {
		// Without metered weight, the contract call fails.
		let mut meter = WeightMeter::with_limit(Weight::zero());
		Self::withdraw_asset_metered(what, who, context, &mut meter)
	}

	fn withdraw_asset_metered(
		what: &Asset,
		who: &Location,
		_context: Option<&XcmContext>,
		meter: &mut WeightMeter,
	) -> Result<AssetsInHolding, XcmError> {
		tracing::trace!(
			target: "xcm::transactor::erc20::withdraw",
			?what, ?who,
		);
		let (asset_id, amount) = Matcher::matches_fungibles(what)?;
		let who = AccountIdConverter::convert_location(who)
			.ok_or(MatchError::AccountIdConversionFailed)?;
		Self::prepare_call(&asset_id, meter)?;
		// We need to map the 32 byte checking account to a 20 byte account.
		let checking_account_eth = T::AddressMapper::to_address(&TransfersCheckingAccount::get());
		let checking_address = Address::from(Into::<[u8; 20]>::into(checking_account_eth));
		let weight_limit = WeightLimit::get().min(meter.remaining());
		// To withdraw, we actually transfer to the checking account.
		// We do this using the solidity ERC20 interface.
		let data =
			IERC20::transferCall { to: checking_address, value: EU256::from(amount) }.abi_encode();
		let ContractResult { result, weight_consumed, storage_deposit, .. } =
			pallet_revive::Pallet::<T>::bare_call(
				OriginFor::<T>::signed(who.clone()),
				asset_id,
				U256::zero(),
				TransactionLimits::WeightAndDeposit {
					weight_limit,
					deposit_limit: StorageDepositLimit::get(),
				},
				data,
				&ExecConfig::new_substrate_tx(),
			);
		// The message pays for the weight the contract used, on top of the base weight.
		meter.consume(weight_consumed.min(weight_limit));
		tracing::trace!(target: "xcm::transactor::erc20::withdraw", ?weight_limit, ?weight_consumed, ?storage_deposit);
		if let Ok(return_value) = result {
			tracing::trace!(target: "xcm::transactor::erc20::withdraw", ?return_value, "Return value by withdraw_asset");
			if return_value.did_revert() {
				tracing::debug!(target: "xcm::transactor::erc20::withdraw", "ERC20 contract reverted");
				Err(XcmError::FailedToTransactAsset("ERC20 contract reverted"))
			} else {
				let is_success = IERC20::transferCall::abi_decode_returns_validate(&return_value.data).map_err(|error| {
					tracing::debug!(target: "xcm::transactor::erc20::withdraw", ?error, "ERC20 contract result couldn't decode");
					XcmError::FailedToTransactAsset("ERC20 contract result couldn't decode")
				})?;
				if is_success {
					tracing::trace!(target: "xcm::transactor::erc20::withdraw", "ERC20 contract was successful");
					Ok(AssetsInHolding::new_from_fungible_credit(
						what.id.clone(),
						Box::new(Erc20Credit(amount)),
					))
				} else {
					tracing::debug!(target: "xcm::transactor::erc20::withdraw", "contract transfer failed");
					Err(XcmError::FailedToTransactAsset("ERC20 contract transfer failed"))
				}
			}
		} else {
			tracing::debug!(target: "xcm::transactor::erc20::withdraw", ?result, "Error");
			// This error could've been duplicate smart contract, out of gas, etc.
			// If out of gas, more fees help, unless the call exceeds `WeightLimit` or the reserve.
			Err(XcmError::FailedToTransactAsset("ERC20 contract execution errored"))
		}
	}

	/// Deposits assets from holding to a beneficiary account via ERC20 transfer.
	///
	/// Note: This implementation only handles a single fungible asset at a time. The
	/// `AssetsInHolding` parameter is required by the `TransactAsset` trait, but callers
	/// should ensure only one asset is passed. If multiple assets are present, only the
	/// first fungible asset will be deposited and the rest will be silently ignored.
	/// The `defensive_assert!` helps catch misuse during development.
	fn deposit_asset(
		what: AssetsInHolding,
		who: &Location,
		context: Option<&XcmContext>,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		// Without metered weight, the contract call fails.
		let mut meter = WeightMeter::with_limit(Weight::zero());
		Self::deposit_asset_metered(what, who, context, &mut meter)
	}

	/// Deposits assets from holding to a beneficiary account via ERC20 transfer.
	///
	/// See [`Self::deposit_asset`] for the assets this handles.
	fn deposit_asset_metered(
		what: AssetsInHolding,
		who: &Location,
		_context: Option<&XcmContext>,
		meter: &mut WeightMeter,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		tracing::trace!(
			target: "xcm::transactor::erc20::deposit",
			?what, ?who,
		);
		defensive_assert!(what.len() == 1, "Trying to deposit more than one asset!");
		// Check we handle this asset.
		let maybe = what
			.fungible_assets_iter()
			.next()
			.and_then(|asset| Matcher::matches_fungibles(&asset).ok());
		let (asset_contract_id, amount) = match maybe {
			Some(inner) => inner,
			None => return Err((what, MatchError::AssetNotHandled.into())),
		};
		let who = match AccountIdConverter::convert_location(who) {
			Some(inner) => inner,
			None => return Err((what, MatchError::AccountIdConversionFailed.into())),
		};
		if let Err(error) = Self::prepare_call(&asset_contract_id, meter) {
			return Err((what, error));
		}
		// We need to map the 32 byte beneficiary account to a 20 byte account.
		let eth_address = T::AddressMapper::to_address(&who);
		let address = Address::from(Into::<[u8; 20]>::into(eth_address));
		// To deposit, we actually transfer from the checking account to the beneficiary.
		// We do this using the solidity ERC20 interface.
		let data = IERC20::transferCall { to: address, value: EU256::from(amount) }.abi_encode();
		let weight_limit = WeightLimit::get().min(meter.remaining());
		let ContractResult { result, weight_consumed, storage_deposit, .. } =
			pallet_revive::Pallet::<T>::bare_call(
				OriginFor::<T>::signed(TransfersCheckingAccount::get()),
				asset_contract_id,
				U256::zero(),
				TransactionLimits::WeightAndDeposit {
					weight_limit,
					deposit_limit: StorageDepositLimit::get(),
				},
				data,
				&ExecConfig::new_substrate_tx(),
			);
		// The message pays for the weight the contract used, on top of the base weight.
		meter.consume(weight_consumed.min(weight_limit));
		tracing::trace!(target: "xcm::transactor::erc20::deposit", ?weight_limit, ?weight_consumed, ?storage_deposit);
		if let Ok(return_value) = result {
			tracing::trace!(target: "xcm::transactor::erc20::deposit", ?return_value, "Return value");
			if return_value.did_revert() {
				tracing::debug!(target: "xcm::transactor::erc20::deposit", "Contract reverted");
				Err((what, XcmError::FailedToTransactAsset("ERC20 contract reverted")))
			} else {
				match IERC20::transferCall::abi_decode_returns_validate(&return_value.data) {
					Ok(true) => {
						tracing::trace!(target: "xcm::transactor::erc20::deposit", "ERC20 contract was successful");
						Ok(())
					},
					Ok(false) => {
						tracing::debug!(target: "xcm::transactor::erc20::deposit", "contract transfer failed");
						Err((
							what,
							XcmError::FailedToTransactAsset("ERC20 contract transfer failed"),
						))
					},
					Err(error) => {
						tracing::debug!(target: "xcm::transactor::erc20::deposit", ?error, "ERC20 contract result couldn't decode");
						Err((
							what,
							XcmError::FailedToTransactAsset(
								"ERC20 contract result couldn't decode",
							),
						))
					},
				}
			}
		} else {
			tracing::debug!(target: "xcm::transactor::erc20::deposit", ?result, "Error");
			// This error could've been duplicate smart contract, out of gas, etc.
			// If out of gas, more fees help, unless the call exceeds `WeightLimit` or the reserve.
			Err((what, XcmError::FailedToTransactAsset("ERC20 contract execution errored")))
		}
	}

	/// Traps ERC20 tokens in place, in the checking account that holds them while in holding.
	///
	/// Calls no contract, so it works for a message out of fees. The checking account then holds
	/// both holding-register and trapped tokens.
	fn trap_asset(
		what: AssetsInHolding,
		trap: &Location,
		_context: Option<&XcmContext>,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		tracing::trace!(
			target: "xcm::transactor::erc20::trap",
			?what, ?trap,
		);
		defensive_assert!(what.len() == 1, "Trying to trap more than one asset!");
		// Check we handle this asset.
		let handled = what
			.fungible_assets_iter()
			.next()
			.is_some_and(|asset| Matcher::matches_fungibles(&asset).is_ok());
		if !handled {
			return Err((what, MatchError::AssetNotHandled.into()));
		}
		// The credit goes, the tokens stay in the checking account.
		Ok(())
	}

	/// Hands out the credit for tokens [`Self::trap_asset`] left in the checking account, if it
	/// holds that many.
	///
	/// Reads the account's balance from the contract, with metered weight. The balance includes
	/// trapped tokens and those in the current holding register.
	fn claim_trapped_asset(
		what: &Asset,
		trap: &Location,
		_context: Option<&XcmContext>,
		meter: &mut WeightMeter,
	) -> Result<AssetsInHolding, XcmError> {
		tracing::trace!(
			target: "xcm::transactor::erc20::claim_trapped",
			?what, ?trap,
		);
		let (asset_id, amount) = Matcher::matches_fungibles(what)?;
		Self::prepare_call(&asset_id, meter)?;
		let checking_account = TransfersCheckingAccount::get();
		// We need to map the 32 byte checking account to a 20 byte account.
		let checking_account_eth = T::AddressMapper::to_address(&checking_account);
		let checking_address = Address::from(Into::<[u8; 20]>::into(checking_account_eth));
		let data = IERC20::balanceOfCall { account: checking_address }.abi_encode();
		let weight_limit = WeightLimit::get().min(meter.remaining());
		let ContractResult { result, weight_consumed, .. } = pallet_revive::Pallet::<T>::bare_call(
			OriginFor::<T>::signed(checking_account),
			asset_id,
			U256::zero(),
			// Reading a balance takes no storage.
			TransactionLimits::WeightAndDeposit { weight_limit, deposit_limit: Zero::zero() },
			data,
			&ExecConfig::new_substrate_tx(),
		);
		// The message pays for the weight the contract used, on top of the base weight.
		meter.consume(weight_consumed.min(weight_limit));
		let held = match result {
			Ok(return_value) if !return_value.did_revert() => {
				IERC20::balanceOfCall::abi_decode_returns_validate(&return_value.data).ok()
			},
			_ => None,
		};
		tracing::trace!(target: "xcm::transactor::erc20::claim_trapped", ?weight_limit, ?weight_consumed, ?held);
		match held {
			Some(held) if held >= EU256::from(amount) => {
				Ok(AssetsInHolding::new_from_fungible_credit(
					what.id.clone(),
					Box::new(Erc20Credit(amount)),
				))
			},
			Some(_) => Err(XcmError::FailedToTransactAsset(
				"ERC20 checking account does not hold the trapped tokens",
			)),
			// If out of gas, more fees help.
			None => Err(XcmError::FailedToTransactAsset("ERC20 balance couldn't be read")),
		}
	}
}
