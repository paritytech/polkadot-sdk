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

//! Cross-chain transfers, trapping and claiming of an ERC20 of Asset Hub.
//!
//! The ERC20 is a token contract deployed on Asset Hub. An XCM that names its address moves it
//! with contract calls.

use crate::{assets_balance_on, imports::*};
use asset_hub_westend_runtime::xcm_config::ERC20TransfersCheckingAccount;
use frame_support::traits::fungibles;
use pallet_revive::{
	precompiles::alloy::{
		primitives::U256,
		sol_types::{sol_data, SolType},
	},
	test_utils::builder::{BareInstantiateBuilder, Contract},
	Code, TransactionLimits, H160,
};
use pallet_revive_fixtures::{compile_module_with_type, FixtureType};

type AssetHubRuntime = <AssetHubWestend as Chain>::Runtime;
type AssetHubRuntimeEvent = <AssetHubWestend as Chain>::RuntimeEvent;
type AssetHubRuntimeOrigin = <AssetHubWestend as Chain>::RuntimeOrigin;
type AssetHubXcmPallet = <AssetHubWestend as AssetHubWestendPallet>::PolkadotXcm;
type PenpalRuntimeOrigin = <PenpalA as Chain>::RuntimeOrigin;
type PenpalXcmPallet = <PenpalA as PenpalAPallet>::PolkadotXcm;

/// The ERC20 amount the tests move.
const ERC20_AMOUNT: u128 = 1_000_000;
/// WND a message sets aside for fees: more than a message with ERC20 calls needs.
const WND_FOR_FEES: u128 = 1_000_000_000_000;

fn wnd(amount: u128) -> Asset {
	(Parent, amount).into()
}

fn penpal_as_seen_by_asset_hub() -> Location {
	AssetHubWestend::sibling_location_of(PenpalA::para_id())
}

fn asset_hub_as_seen_by_penpal() -> Location {
	PenpalA::sibling_location_of(AssetHubWestend::para_id())
}

fn penpal_sovereign_account() -> AccountId {
	AssetHubWestend::sovereign_account_id_of(penpal_as_seen_by_asset_hub())
}

/// The location `pallet_xcm::execute` gives the Asset Hub account `who`.
fn asset_hub_account_location(who: &AccountId) -> Location {
	AccountId32Junction {
		network: Some(NetworkId::ByGenesis(WESTEND_GENESIS_HASH)),
		id: who.clone().into(),
	}
	.into()
}

/// An ERC20 contract on Asset Hub.
#[derive(Clone, Copy)]
struct Erc20 {
	address: H160,
}

impl Erc20 {
	/// Deploys the token on Asset Hub with `holder` holding all of its `supply`, and creates the
	/// asset that stands for it on Penpal.
	///
	/// Funds the accounts that pay for contract storage, and Penpal's sovereign account on Asset
	/// Hub with the WND that pays for the messages Penpal sends.
	fn deploy(holder: &AccountId, supply: u128) -> Self {
		AssetHubWestend::fund_accounts(vec![
			(pallet_revive::Pallet::<AssetHubRuntime>::account_id(), WND_FOR_FEES),
			(ERC20TransfersCheckingAccount::get(), WND_FOR_FEES),
			(penpal_sovereign_account(), 10 * WND_FOR_FEES),
			// Pays for the storage of the contract.
			(holder.clone(), 1_000 * WND_FOR_FEES),
		]);
		let code = compile_module_with_type("MyToken", FixtureType::Resolc)
			.expect("the ERC20 fixture is built")
			.0;
		let address = AssetHubWestend::execute_with(|| {
			let Contract { addr, .. } =
				BareInstantiateBuilder::<AssetHubRuntime>::bare_instantiate(
					AssetHubRuntimeOrigin::signed(holder.clone()),
					Code::Upload(code),
				)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: Weight::from_parts(500_000_000_000, 10 * 1024 * 1024),
					deposit_limit: Balance::MAX,
				})
				.data(sol_data::Uint::<256>::abi_encode(&U256::from(supply)))
				.build_and_unwrap_contract();
			addr
		});
		let erc20 = Self { address };
		PenpalA::force_create_foreign_asset(
			erc20.location_on_penpal(),
			PenpalAssetOwner::get(),
			true,
			1,
			vec![],
		);
		erc20
	}

	fn on_asset_hub(&self, amount: u128) -> Asset {
		(AccountKey20 { network: None, key: self.address.into() }, amount).into()
	}

	fn location_on_penpal(&self) -> Location {
		Location::new(
			1,
			[
				Parachain(AssetHubWestend::para_id().into()),
				AccountKey20 { network: None, key: self.address.into() },
			],
		)
	}

	fn on_penpal(&self, amount: u128) -> Asset {
		(self.location_on_penpal(), amount).into()
	}

	/// The ERC20 balance of `who` on Asset Hub.
	fn balance(&self, who: &AccountId) -> u128 {
		AssetHubWestend::ext_wrapper(|| {
			type Revive = <AssetHubWestend as AssetHubWestendPallet>::Revive;
			<Revive as fungibles::Inspect<_>>::balance(self.address, who)
		})
	}

	fn checking_balance(&self) -> u128 {
		self.balance(&ERC20TransfersCheckingAccount::get())
	}

	/// The balance of the asset that stands for the ERC20 on Penpal.
	fn balance_on_penpal(&self, who: &AccountId) -> u128 {
		assets_balance_on!(PenpalA, self.location_on_penpal(), who)
	}

	/// The amount `pallet-xcm` has on record as trapped for `claimer`.
	fn trapped_for(&self, claimer: &Location) -> u128 {
		AssetHubWestend::ext_wrapper(|| {
			pallet_xcm::HeldAssetTraps::<AssetHubRuntime>::get(
				VersionedLocation::from(claimer.clone()),
				VersionedAssetId::from(self.on_asset_hub(1).id),
			)
		})
	}
}

/// Sends `amount` of the ERC20 from `sender` on Asset Hub to `receiver` on Penpal.
///
/// `sender` runs the message with `pallet_xcm::execute`, so the weight of the extrinsic pays for
/// the ERC20 calls.
fn send_erc20_to_penpal(erc20: Erc20, sender: &AccountId, receiver: &AccountId, amount: u128) {
	let message = Xcm::<()>(vec![
		WithdrawAsset(vec![wnd(2 * WND_FOR_FEES), erc20.on_asset_hub(amount)].into()),
		InitiateTransfer {
			destination: penpal_as_seen_by_asset_hub(),
			remote_fees: Some(AssetTransferFilter::ReserveDeposit(wnd(WND_FOR_FEES).into())),
			preserve_origin: false,
			assets: BoundedVec::truncate_from(vec![AssetTransferFilter::ReserveDeposit(
				erc20.on_asset_hub(amount).into(),
			)]),
			remote_xcm: Xcm(vec![
				RefundSurplus,
				DepositAsset { assets: Wild(All), beneficiary: receiver.clone().into() },
			]),
		},
		// The WND left after the delivery fee.
		DepositAsset { assets: Wild(All), beneficiary: sender.clone().into() },
	]);
	AssetHubWestend::execute_with(|| {
		assert_ok!(AssetHubXcmPallet::execute(
			AssetHubRuntimeOrigin::signed(sender.clone()),
			bx!(VersionedXcm::from(message.into())),
			Weight::MAX,
		));
	});
	PenpalA::execute_with(|| {
		PenpalA::assert_xcmp_queue_success(None);
	});
}

/// Sends `message` from Penpal to Asset Hub, where it runs with Penpal as its origin.
fn send_from_penpal_to_asset_hub(message: Xcm<()>) {
	PenpalA::execute_with(|| {
		assert_ok!(PenpalXcmPallet::send(
			PenpalRuntimeOrigin::root(),
			bx!(asset_hub_as_seen_by_penpal().into()),
			bx!(VersionedXcm::from(message)),
		));
		PenpalA::assert_xcm_pallet_sent();
	});
}

/// Asserts that the last message Asset Hub received failed.
fn assert_message_failed_on_asset_hub() {
	AssetHubWestend::execute_with(|| {
		assert_expected_events!(
			AssetHubWestend,
			vec![
				AssetHubRuntimeEvent::MessageQueue(
					pallet_message_queue::Event::Processed { success: false, .. }
				) => {},
			]
		);
	});
}

/// Asserts that the last message Asset Hub received trapped `amount` of the ERC20 for `claimer`.
/// The unused fees of the message are trapped with it.
fn assert_erc20_trapped_on_asset_hub(erc20: Erc20, claimer: &Location, amount: u128) {
	let trapped = erc20.on_asset_hub(amount);
	AssetHubWestend::execute_with(|| {
		AssetHubWestend::assert_xcmp_queue_success(None);
		assert_expected_events!(
			AssetHubWestend,
			vec![
				AssetHubRuntimeEvent::PolkadotXcm(
					pallet_xcm::Event::AssetsTrapped { origin, assets, .. }
				) => {
					origin: origin == claimer,
					assets: Assets::try_from(assets.clone())
						.is_ok_and(|assets| assets.inner().contains(&trapped)),
				},
			]
		);
	});
}

/// An account on Asset Hub sends an ERC20 to Penpal with `pallet_xcm::execute`. The tokens move to
/// Penpal's sovereign account and Penpal mints the asset that stands for them.
#[test]
fn erc20_is_transferred_from_asset_hub_to_penpal() {
	let sender = AssetHubWestendSender::get();
	let receiver = PenpalAReceiver::get();
	let erc20 = Erc20::deploy(&sender, 2 * ERC20_AMOUNT);

	send_erc20_to_penpal(erc20, &sender, &receiver, ERC20_AMOUNT);

	assert_eq!(erc20.balance(&sender), ERC20_AMOUNT);
	assert_eq!(erc20.balance(&penpal_sovereign_account()), ERC20_AMOUNT);
	assert_eq!(erc20.checking_balance(), 0);
	assert_eq!(erc20.balance_on_penpal(&receiver), ERC20_AMOUNT);
}

/// An account on Penpal sends the ERC20 back to Asset Hub. The message that reaches Asset Hub
/// pays fees first, and those fees also pay for the ERC20 calls.
#[test]
fn erc20_is_transferred_back_from_penpal_to_asset_hub() {
	let asset_hub_sender = AssetHubWestendSender::get();
	let penpal_sender = PenpalASender::get();
	let receiver = AssetHubWestendReceiver::get();
	let erc20 = Erc20::deploy(&asset_hub_sender, ERC20_AMOUNT);
	send_erc20_to_penpal(erc20, &asset_hub_sender, &penpal_sender, ERC20_AMOUNT);
	PenpalA::mint_foreign_asset(
		PenpalRuntimeOrigin::signed(PenpalAssetOwner::get()),
		RelayLocation::get(),
		penpal_sender.clone(),
		2 * WND_FOR_FEES,
	);
	let receiver_wnd_before = <AssetHubWestend as Chain>::account_data_of(receiver.clone()).free;

	// On Asset Hub this is: withdraw the WND, pay fees, withdraw the ERC20, run `remote_xcm`.
	let message = Xcm::<()>(vec![
		WithdrawAsset(vec![wnd(WND_FOR_FEES), erc20.on_penpal(ERC20_AMOUNT)].into()),
		// Penpal takes its delivery fee from the sender's account.
		SetFeesMode { jit_withdraw: true },
		InitiateTransfer {
			destination: asset_hub_as_seen_by_penpal(),
			remote_fees: Some(AssetTransferFilter::ReserveWithdraw(wnd(WND_FOR_FEES).into())),
			preserve_origin: false,
			assets: BoundedVec::truncate_from(vec![AssetTransferFilter::ReserveWithdraw(
				erc20.on_penpal(ERC20_AMOUNT).into(),
			)]),
			remote_xcm: Xcm(vec![
				// The fees register pays for the ERC20 call of this deposit.
				DepositAsset { assets: Wild(All), beneficiary: receiver.clone().into() },
				// Only then the unused fees go back.
				RefundSurplus,
				DepositAsset { assets: Wild(All), beneficiary: receiver.clone().into() },
			]),
		},
	]);
	PenpalA::execute_with(|| {
		assert_ok!(PenpalXcmPallet::execute(
			PenpalRuntimeOrigin::signed(penpal_sender.clone()),
			bx!(VersionedXcm::from(message.into())),
			Weight::MAX,
		));
	});
	AssetHubWestend::execute_with(|| {
		AssetHubWestend::assert_xcmp_queue_success(None);
	});

	assert_eq!(erc20.balance_on_penpal(&penpal_sender), 0);
	assert_eq!(erc20.balance(&penpal_sovereign_account()), 0);
	assert_eq!(erc20.checking_balance(), 0);
	assert_eq!(erc20.balance(&receiver), ERC20_AMOUNT);
	// The receiver gets the fees back, less what the message used.
	let receiver_wnd_after = <AssetHubWestend as Chain>::account_data_of(receiver).free;
	assert!(receiver_wnd_after > receiver_wnd_before);
	assert!(receiver_wnd_after < receiver_wnd_before + WND_FOR_FEES);
}

/// An account on Penpal sends the ERC20 back with a transfer extrinsic. The message that reaches
/// Asset Hub withdraws the ERC20 before it pays, and pays with `BuyExecution`. Such a message has
/// no weight for ERC20 calls: it fails and the tokens stay in Penpal's sovereign account.
#[test]
fn erc20_sent_back_with_buy_execution_stays_in_the_sovereign_account() {
	let asset_hub_sender = AssetHubWestendSender::get();
	let penpal_sender = PenpalASender::get();
	let receiver = AssetHubWestendReceiver::get();
	let erc20 = Erc20::deploy(&asset_hub_sender, ERC20_AMOUNT);
	send_erc20_to_penpal(erc20, &asset_hub_sender, &penpal_sender, ERC20_AMOUNT);
	PenpalA::mint_foreign_asset(
		PenpalRuntimeOrigin::signed(PenpalAssetOwner::get()),
		RelayLocation::get(),
		penpal_sender.clone(),
		2 * WND_FOR_FEES,
	);

	// On Asset Hub this is: withdraw the WND and the ERC20, `BuyExecution`, deposit.
	let assets: Assets = vec![wnd(WND_FOR_FEES), erc20.on_penpal(ERC20_AMOUNT)].into();
	PenpalA::execute_with(|| {
		assert_ok!(PenpalXcmPallet::transfer_assets_using_type_and_then(
			PenpalRuntimeOrigin::signed(penpal_sender.clone()),
			bx!(asset_hub_as_seen_by_penpal().into()),
			bx!(assets.into()),
			bx!(TransferType::DestinationReserve),
			bx!(wnd(WND_FOR_FEES).id.into()),
			bx!(TransferType::DestinationReserve),
			bx!(VersionedXcm::from(Xcm::<()>(vec![DepositAsset {
				assets: Wild(All),
				beneficiary: receiver.clone().into(),
			}]))),
			WeightLimit::Unlimited,
		));
	});
	assert_message_failed_on_asset_hub();

	// Penpal burned what it sent.
	assert_eq!(erc20.balance_on_penpal(&penpal_sender), 0);
	// Asset Hub moved nothing.
	assert_eq!(erc20.balance(&penpal_sovereign_account()), ERC20_AMOUNT);
	assert_eq!(erc20.checking_balance(), 0);
	assert_eq!(erc20.balance(&receiver), 0);
}

/// Penpal withdraws an ERC20 on Asset Hub and leaves it in holding. It is trapped where it is, in
/// the ERC20 checking account. Penpal then claims it with a second message, which has to pay fees
/// before it claims.
#[test]
fn erc20_trapped_by_a_penpal_message_is_claimed_by_a_penpal_message() {
	let penpal = penpal_as_seen_by_asset_hub();
	let beneficiary = AssetHubWestendReceiver::get();
	let erc20 = Erc20::deploy(&penpal_sovereign_account(), ERC20_AMOUNT);

	send_from_penpal_to_asset_hub(Xcm(vec![
		WithdrawAsset(wnd(WND_FOR_FEES).into()),
		PayFees { asset: wnd(WND_FOR_FEES) },
		WithdrawAsset(erc20.on_asset_hub(ERC20_AMOUNT).into()),
	]));
	assert_erc20_trapped_on_asset_hub(erc20, &penpal, ERC20_AMOUNT);
	assert_eq!(erc20.balance(&penpal_sovereign_account()), 0);
	assert_eq!(erc20.checking_balance(), ERC20_AMOUNT);
	assert_eq!(erc20.trapped_for(&penpal), ERC20_AMOUNT);

	// A claim before paying fees has no weight to read the balance of the checking account.
	send_from_penpal_to_asset_hub(Xcm(vec![
		ClaimAsset { assets: erc20.on_asset_hub(ERC20_AMOUNT).into(), ticket: Here.into() },
		PayFees { asset: wnd(WND_FOR_FEES) },
		DepositAsset { assets: Wild(All), beneficiary: beneficiary.clone().into() },
	]));
	assert_message_failed_on_asset_hub();
	assert_eq!(erc20.checking_balance(), ERC20_AMOUNT);
	assert_eq!(erc20.trapped_for(&penpal), ERC20_AMOUNT);
	assert_eq!(erc20.balance(&beneficiary), 0);

	// A claim after paying fees works.
	send_from_penpal_to_asset_hub(Xcm(vec![
		WithdrawAsset(wnd(WND_FOR_FEES).into()),
		PayFees { asset: wnd(WND_FOR_FEES) },
		ClaimAsset { assets: erc20.on_asset_hub(ERC20_AMOUNT).into(), ticket: Here.into() },
		DepositAsset { assets: Wild(All), beneficiary: beneficiary.clone().into() },
	]));
	let claimed = VersionedAssets::from(Assets::from(erc20.on_asset_hub(ERC20_AMOUNT)));
	AssetHubWestend::execute_with(|| {
		AssetHubWestend::assert_xcmp_queue_success(None);
		assert_expected_events!(
			AssetHubWestend,
			vec![
				AssetHubRuntimeEvent::PolkadotXcm(
					pallet_xcm::Event::AssetsClaimed { origin, assets, .. }
				) => {
					origin: *origin == penpal,
					assets: *assets == claimed,
				},
			]
		);
	});
	assert_eq!(erc20.checking_balance(), 0);
	assert_eq!(erc20.trapped_for(&penpal), 0);
	assert_eq!(erc20.balance(&beneficiary), ERC20_AMOUNT);
}

/// A Penpal message traps an ERC20 on Asset Hub and names an Asset Hub account as its claimer.
/// The claimer cannot use the `claim_assets` extrinsic, whose fixed weight has no room for ERC20
/// calls. It claims with `pallet_xcm::execute`, and the weight of that extrinsic pays.
#[test]
fn erc20_trapped_by_a_penpal_message_is_claimed_by_its_local_claimer() {
	let claimer = AssetHubWestendReceiver::get();
	let claimer_location = asset_hub_account_location(&claimer);
	let erc20 = Erc20::deploy(&penpal_sovereign_account(), ERC20_AMOUNT);

	send_from_penpal_to_asset_hub(
		Xcm::builder_unsafe()
			.withdraw_asset(wnd(WND_FOR_FEES))
			.pay_fees(wnd(WND_FOR_FEES))
			.set_hints(vec![AssetClaimer { location: claimer_location.clone() }])
			.withdraw_asset(erc20.on_asset_hub(ERC20_AMOUNT))
			.build(),
	);
	assert_erc20_trapped_on_asset_hub(erc20, &claimer_location, ERC20_AMOUNT);
	assert_eq!(erc20.checking_balance(), ERC20_AMOUNT);
	assert_eq!(erc20.trapped_for(&claimer_location), ERC20_AMOUNT);

	AssetHubWestend::execute_with(|| {
		assert_err!(
			AssetHubXcmPallet::claim_assets(
				AssetHubRuntimeOrigin::signed(claimer.clone()),
				bx!(Assets::from(erc20.on_asset_hub(ERC20_AMOUNT)).into()),
				bx!(claimer_location.clone().into()),
			),
			pallet_xcm::Error::<AssetHubRuntime>::LocalExecutionIncompleteWithError {
				index: 0,
				error: pallet_xcm::ExecutionError::WeightLimitReached,
			}
		);
	});
	assert_eq!(erc20.checking_balance(), ERC20_AMOUNT);
	assert_eq!(erc20.trapped_for(&claimer_location), ERC20_AMOUNT);

	let message = Xcm::<()>(vec![
		ClaimAsset { assets: erc20.on_asset_hub(ERC20_AMOUNT).into(), ticket: Here.into() },
		DepositAsset { assets: Wild(All), beneficiary: claimer_location.clone() },
	]);
	AssetHubWestend::execute_with(|| {
		assert_ok!(AssetHubXcmPallet::execute(
			AssetHubRuntimeOrigin::signed(claimer.clone()),
			bx!(VersionedXcm::from(message.into())),
			Weight::MAX,
		));
	});
	assert_eq!(erc20.checking_balance(), 0);
	assert_eq!(erc20.trapped_for(&claimer_location), 0);
	assert_eq!(erc20.balance(&claimer), ERC20_AMOUNT);
}
