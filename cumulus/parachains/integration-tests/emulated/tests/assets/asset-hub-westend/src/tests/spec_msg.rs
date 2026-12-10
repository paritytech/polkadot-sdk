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

//! Sibling XCM over Speculative Messaging on Penpal and Asset Hub Westend.

use crate::imports::*;
use cumulus_pallet_spec_messaging::{Config, DeliveryFeeFactor, InChannels, OutChannels};
use cumulus_primitives_core::AggregateMessageOrigin;
use cumulus_primitives_spec_messaging::MessagePosition;
use cumulus_primitives_spec_messaging_protocol::{InChannelId, Register, RegisterStatus};
use frame_support::traits::{Get, ProcessMessageError, QueueFootprintQuery};
use penpal_runtime::{Runtime, RuntimeOrigin, SpecMessaging};
use westend_system_emulated_network::penpal_emulated_chain::{
	penpal_runtime, PARA_ID_A, PARA_ID_B,
};

fn xcm_channel_open(to: u32) -> bool {
	OutChannels::<penpal_runtime::Runtime>::get(penpal_runtime::SpecMessaging::outbound_xcm_lane(
		to.into(),
	))
	.is_some_and(|state| state.want_open && state.register.is_some())
}

/// Wait for the opening register before diverting new XCM from HRMP.
fn open_xcm_channel_a_to_b(num: u16) {
	let root = || penpal_runtime::RuntimeOrigin::root();
	PenpalB::execute_with(|| {
		assert_ok!(penpal_runtime::SpecMessaging::accept_open_channel(
			root(),
			PARA_ID_A.into(),
			0,
			num,
			<Runtime as Config>::MaxEncodedLeafSize::get(),
		));
	});
	PenpalA::execute_with(|| {
		assert_ok!(penpal_runtime::SpecMessaging::open_channel(root(), PARA_ID_B.into(), 0, num));
	});
	for _ in 0..10 {
		if PenpalA::execute_with(|| xcm_channel_open(PARA_ID_B)) {
			PenpalA::execute_with(|| {
				assert_ok!(penpal_runtime::SpecMessaging::set_hrmp_closing(
					root(),
					PARA_ID_B.into()
				));
			});
			return;
		}
		PenpalB::execute_with(|| {});
	}
	panic!("the spec-msg XCM channel PenpalA -> PenpalB did not open");
}

#[test]
fn xcm_goes_from_penpal_a_to_penpal_b_over_spec_msg() {
	open_xcm_channel_a_to_b(0);

	PenpalA::execute_with(|| {
		let dest = VersionedLocation::from(Location::new(1, [Parachain(PARA_ID_B)]));
		let message = VersionedXcm::from(Xcm::<()>(vec![UnsubscribeVersion]));
		assert_ok!(penpal_runtime::PolkadotXcm::send(
			penpal_runtime::RuntimeOrigin::root(),
			bx!(dest),
			bx!(message),
		));
	});

	PenpalB::execute_with(|| {
		type RuntimeEvent = <PenpalB as Chain>::RuntimeEvent;
		assert_expected_events!(
			PenpalB,
			vec![
				RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed {
					origin: cumulus_primitives_core::AggregateMessageOrigin::SpecMsg(channel),
					success: true,
					..
				}) => { channel: channel.sender == PARA_ID_A.into(), },
			]
		);
	});
}

#[test]
fn penpal_reserve_transfers_wnd_to_asset_hub_westend_over_spec_msg() {
	use asset_hub_westend_runtime as ah;

	let hub = AssetHubWestend::para_id();
	let sender = PenpalASender::get();
	let beneficiary = AssetHubWestendReceiver::get();
	let amount = 1000 * ASSET_HUB_WESTEND_ED;
	PenpalA::mint_foreign_asset(
		RuntimeOrigin::signed(PenpalAssetOwner::get()),
		RelayLocation::get(),
		sender.clone(),
		amount * 2,
	);
	let sovereign = AssetHubWestend::sovereign_account_id_of(AssetHubWestend::sibling_location_of(
		PenpalA::para_id(),
	));
	AssetHubWestend::fund_accounts(vec![(sovereign, amount * 2)]);
	let before = AssetHubWestend::execute_with(|| ah::Balances::free_balance(&beneficiary));

	PenpalA::execute_with(|| {
		assert_ok!(SpecMessaging::open_channel(RuntimeOrigin::root(), hub, 0, 0));
	});
	AssetHubWestend::execute_with(|| {
		assert_ok!(ah::SpecMessaging::accept_open_channel(
			ah::RuntimeOrigin::root(),
			PARA_ID_A.into(),
			0,
			0,
			<ah::Runtime as Config>::MaxEncodedLeafSize::get(),
		));
	});
	let message_id = PenpalA::execute_with(|| {
		assert!(xcm_channel_open(hub.into()));
		assert_ok!(SpecMessaging::set_hrmp_closing(RuntimeOrigin::root(), hub));
		let asset = AssetId(RelayLocation::get());
		let debited_from = penpal_runtime::Assets::balance(RelayLocation::get(), &sender);
		let to: Location = AccountId32 { network: None, id: beneficiary.clone().into() }.into();
		assert_ok!(penpal_runtime::PolkadotXcm::transfer_assets_using_type_and_then(
			RuntimeOrigin::signed(sender.clone()),
			bx!(PenpalA::sibling_location_of(hub).into()),
			bx!(vec![(asset.clone(), amount).into()].into()),
			bx!(TransferType::DestinationReserve),
			bx!(asset.into()),
			bx!(TransferType::DestinationReserve),
			bx!(VersionedXcm::from(Xcm::<()>(vec![DepositAsset {
				assets: Wild(AllCounted(1)),
				beneficiary: to
			}]))),
			Unlimited,
		));
		assert_eq!(
			penpal_runtime::Assets::balance(RelayLocation::get(), &sender),
			debited_from - amount
		);
		PenpalA::events()
			.into_iter()
			.find_map(|event| match event {
				penpal_runtime::RuntimeEvent::SpecMessaging(
					cumulus_pallet_spec_messaging::Event::XcmSent { channel, message_id, .. },
				) if channel.recipient == hub => Some(message_id),
				_ => None,
			})
			.expect("the reserve transfer used the spec-msg lane")
	});
	AssetHubWestend::execute_with(|| {
		let credited = ah::Balances::free_balance(&beneficiary) - before;
		assert!(credited > 0 && credited <= amount);
		assert!(AssetHubWestend::events().into_iter().any(|event| matches!(event,
			ah::RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed {
				id, origin: AggregateMessageOrigin::SpecMsg(queue), success: true, ..
			}) if id.as_bytes() == message_id && queue.sender == PARA_ID_A.into() && queue.domain == 0
		)));
	});
}

#[test]
fn asset_hub_westend_reserve_transfers_wnd_to_penpal_over_spec_msg() {
	use asset_hub_westend_runtime as ah;
	use cumulus_primitives_core::{ChannelStatus, GetChannelInfo};

	let hub = AssetHubWestend::para_id();
	let peer = PenpalA::para_id();
	let beneficiary = PenpalAReceiver::get();
	let amount = 2000 * ASSET_HUB_WESTEND_ED;
	let before = PenpalA::execute_with(|| {
		penpal_runtime::Assets::balance(RelayLocation::get(), &beneficiary)
	});
	AssetHubWestend::execute_with(|| {
		assert_ok!(ah::SpecMessaging::open_channel(ah::RuntimeOrigin::root(), peer, 0, 0));
	});
	PenpalA::execute_with(|| {
		assert_ok!(SpecMessaging::accept_open_channel(
			RuntimeOrigin::root(),
			hub,
			0,
			0,
			<Runtime as Config>::MaxEncodedLeafSize::get(),
		));
	});
	let message_id = AssetHubWestend::execute_with(|| {
		assert!(matches!(ah::ParachainSystem::get_channel_status(peer), ChannelStatus::Ready(..)));
		assert_ok!(ah::SpecMessaging::set_hrmp_closing(ah::RuntimeOrigin::root(), peer));
		let asset = AssetId(RelayLocation::get());
		let to: Location = AccountId32 { network: None, id: beneficiary.clone().into() }.into();
		assert_ok!(ah::PolkadotXcm::transfer_assets_using_type_and_then(
			ah::RuntimeOrigin::signed(AssetHubWestendSender::get()),
			bx!(AssetHubWestend::sibling_location_of(peer).into()),
			bx!(vec![(asset.clone(), amount).into()].into()),
			bx!(TransferType::LocalReserve),
			bx!(asset.into()),
			bx!(TransferType::LocalReserve),
			bx!(VersionedXcm::from(Xcm::<()>(vec![DepositAsset {
				assets: Wild(AllCounted(1)),
				beneficiary: to,
			}]))),
			Unlimited,
		));
		AssetHubWestend::events()
			.into_iter()
			.find_map(|event| match event {
				ah::RuntimeEvent::SpecMessaging(
					cumulus_pallet_spec_messaging::Event::XcmSent { channel, message_id, .. },
				) if channel.recipient == peer => Some(message_id),
				_ => None,
			})
			.expect("Asset Hub routed the transfer over spec-msg after cutover")
	});
	PenpalA::execute_with(|| {
		let credited = penpal_runtime::Assets::balance(RelayLocation::get(), &beneficiary) - before;
		assert!(credited > 0 && credited <= amount);
		assert!(PenpalA::events().into_iter().any(|event| matches!(event,
			penpal_runtime::RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed {
				id, origin: AggregateMessageOrigin::SpecMsg(queue), success: true, ..
			}) if id.as_bytes() == message_id && queue.sender == hub && queue.domain == 0
		)));
	});
}

fn sovereign_of_a_on_b() -> AccountId {
	PenpalB::sovereign_account_id_of(Location::new(1, [Parachain(PARA_ID_A)]))
}

fn send_a_to_b(xcm: Xcm<()>) {
	PenpalA::execute_with(|| {
		let dest = VersionedLocation::from(Location::new(1, [Parachain(PARA_ID_B)]));
		assert_ok!(penpal_runtime::PolkadotXcm::send(
			penpal_runtime::RuntimeOrigin::root(),
			bx!(dest),
			bx!(VersionedXcm::from(xcm)),
		));
	});
}

/// Read events before the emulator clears them at the end of the block.
fn events_on_b() -> Vec<penpal_runtime::RuntimeEvent> {
	PenpalB::execute_with(|| PenpalB::events())
}

fn settled(events: &[penpal_runtime::RuntimeEvent]) -> Vec<(&'static str, bool)> {
	events
		.iter()
		.filter_map(|event| match event {
			penpal_runtime::RuntimeEvent::MessageQueue(
				pallet_message_queue::Event::Processed { origin, success, .. },
			) => Some((
				match origin {
					cumulus_primitives_core::AggregateMessageOrigin::SpecMsg(_) => "SpecMsg",
					cumulus_primitives_core::AggregateMessageOrigin::Sibling(_) => "Sibling",
					_ => "other",
				},
				*success,
			)),
			_ => None,
		})
		.collect()
}

fn paid_remark() -> Xcm<()> {
	let fees: Asset = (Location::here(), penpal_runtime::UNIT).into();
	let remark = penpal_runtime::RuntimeCall::System(frame_system::Call::remark_with_event {
		remark: b"spec-msg parity".to_vec(),
	});
	Xcm(vec![
		WithdrawAsset(fees.clone().into()),
		BuyExecution { fees, weight_limit: Unlimited },
		Transact {
			origin_kind: OriginKind::SovereignAccount,
			fallback_max_weight: None,
			call: remark.encode().into(),
		},
		RefundSurplus,
		DepositAsset {
			assets: Wild(AllCounted(1)),
			beneficiary: Location::new(1, [Parachain(PARA_ID_A)]),
		},
	])
}

#[test]
fn a_paid_transact_is_the_same_over_hrmp_and_spec_msg() {
	let sovereign = sovereign_of_a_on_b();
	PenpalB::fund_accounts(vec![(sovereign.clone(), 10 * penpal_runtime::UNIT)]);
	let balance = || {
		PenpalB::execute_with(|| {
			<penpal_runtime::Balances as frame_support::traits::fungible::Inspect<_>>::balance(
				&sovereign_of_a_on_b(),
			)
		})
	};
	let mut runs = Vec::new();
	for transport in ["Sibling", "SpecMsg"] {
		if transport == "SpecMsg" {
			open_xcm_channel_a_to_b(0);
		}
		let before = balance();
		send_a_to_b(paid_remark());
		let events = events_on_b();
		assert_eq!(settled(&events), vec![(transport, true)], "over {transport}");
		let remarked = events.iter().any(|event| {
			matches!(
				event,
				penpal_runtime::RuntimeEvent::System(frame_system::Event::Remarked { sender, .. })
					if *sender == sovereign
			)
		});
		assert!(remarked, "no remark from PenpalA's sovereign account over {transport}");
		runs.push(before - balance());
	}
	assert_eq!(runs[0], runs[1], "the fee differs between HRMP and spec-msg");
	assert!(runs[0] > 0);
}

#[test]
fn assets_trapped_over_hrmp_are_claimed_over_spec_msg() {
	let sovereign = sovereign_of_a_on_b();
	let sibling_a = Location::new(1, [Parachain(PARA_ID_A)]);
	PenpalB::fund_accounts(vec![(sovereign.clone(), 10 * penpal_runtime::UNIT)]);

	let fees: Asset = (Location::here(), penpal_runtime::UNIT).into();
	send_a_to_b(Xcm(vec![
		WithdrawAsset(fees.clone().into()),
		BuyExecution { fees, weight_limit: Unlimited },
		Trap(7),
	]));
	let events = events_on_b();
	assert_eq!(settled(&events), vec![("Sibling", false)]);
	let trapped = events
		.iter()
		.find_map(|event| match event {
			penpal_runtime::RuntimeEvent::PolkadotXcm(pallet_xcm::Event::AssetsTrapped {
				origin,
				assets,
				..
			}) => Some((origin.clone(), assets.clone())),
			_ => None,
		})
		.expect("the failed XCM trapped its assets");
	assert_eq!(trapped.0, sibling_a);
	let assets: Assets = trapped.1.try_into().expect("a current version");
	let claimed: Asset = assets.inner()[0].clone();

	open_xcm_channel_a_to_b(0);
	let before = PenpalB::execute_with(|| {
		<penpal_runtime::Balances as frame_support::traits::fungible::Inspect<_>>::balance(
			&sovereign,
		)
	});
	send_a_to_b(Xcm(vec![
		ClaimAsset { assets: assets.clone(), ticket: Location::new(0, [GeneralIndex(5)]) },
		BuyExecution { fees: claimed, weight_limit: Unlimited },
		DepositAsset { assets: Wild(AllCounted(1)), beneficiary: sibling_a.clone() },
	]));
	let events = events_on_b();
	assert_eq!(settled(&events), vec![("SpecMsg", true)]);
	assert!(events.iter().any(|event| matches!(
		event,
		penpal_runtime::RuntimeEvent::PolkadotXcm(pallet_xcm::Event::AssetsClaimed { origin, .. })
			if *origin == sibling_a
	)));
	let after = PenpalB::execute_with(|| {
		<penpal_runtime::Balances as frame_support::traits::fungible::Inspect<_>>::balance(
			&sovereign,
		)
	});
	assert!(after > before, "the claim deposited nothing back");
}

/// Remove the per-send topic so forwarded XCM can be compared across transports.
fn dry_run_send_a_to_b() -> (Vec<Xcm<()>>, u128) {
	use xcm_runtime_apis::{
		dry_run::runtime_decl_for_dry_run_api::DryRunApiV2,
		fees::runtime_decl_for_xcm_payment_api::XcmPaymentApiV2,
	};
	PenpalA::execute_with(|| {
		type Runtime = <PenpalA as Chain>::Runtime;
		type OriginCaller = <PenpalA as Chain>::OriginCaller;
		let dest = VersionedLocation::from(Location::new(1, [Parachain(PARA_ID_B)]));
		let call = penpal_runtime::RuntimeCall::PolkadotXcm(pallet_xcm::Call::send {
			dest: bx!(dest.clone()),
			message: bx!(VersionedXcm::from(paid_remark())),
		});
		let origin = OriginCaller::system(frame_support::dispatch::RawOrigin::Root);
		let effects = Runtime::dry_run_call(origin, call, XCM_VERSION).expect("dry run");
		let forwarded = effects
			.forwarded_xcms
			.into_iter()
			.find_map(|(to, messages)| (to == dest).then_some(messages))
			.expect("the dry run forwards to PenpalB");
		let fee = Runtime::query_delivery_fees(
			dest,
			forwarded[0].clone(),
			VersionedAssetId::from(Location::here()),
		)
		.expect("a delivery fee quote");
		let forwarded = forwarded
			.into_iter()
			.map(|message| {
				let mut message: Xcm<()> = message.try_into().expect("a current version");
				assert!(matches!(message.0.pop(), Some(SetTopic(_))));
				message
			})
			.collect();
		(forwarded, get_amount_from_versioned_assets(fee))
	})
}

#[test]
fn a_dry_run_forwards_the_same_xcm_and_fee_over_hrmp_and_spec_msg() {
	let over_hrmp = dry_run_send_a_to_b();
	open_xcm_channel_a_to_b(0);
	let over_spec_msg = dry_run_send_a_to_b();
	assert_eq!(over_hrmp.0.len(), 1);
	assert_eq!(over_hrmp, over_spec_msg);
	assert!(over_hrmp.1 > 0);
}

#[test]
fn a_reserve_transfer_back_home_is_the_same_over_hrmp_and_spec_msg() {
	let b_native = Location::new(1, [Parachain(PARA_ID_B)]);
	let sender = PenpalASender::get();
	let beneficiary = PenpalBReceiver::get();
	let amount = 10 * penpal_runtime::UNIT;
	PenpalA::force_create_foreign_asset(
		b_native.clone(),
		PenpalAssetOwner::get(),
		true,
		penpal_runtime::EXISTENTIAL_DEPOSIT,
		vec![(sender.clone(), 4 * amount)],
	);
	PenpalB::fund_accounts(vec![(sovereign_of_a_on_b(), 4 * amount)]);
	let balance = || {
		PenpalB::execute_with(|| {
			<penpal_runtime::Balances as frame_support::traits::fungible::Inspect<_>>::balance(
				&beneficiary,
			)
		})
	};

	let mut received = Vec::new();
	for transport in ["Sibling", "SpecMsg"] {
		if transport == "SpecMsg" {
			open_xcm_channel_a_to_b(0);
		}
		let before = balance();
		PenpalA::execute_with(|| {
			let dest = Location::new(1, [Parachain(PARA_ID_B)]);
			let to: Location = AccountId32 { network: None, id: beneficiary.clone().into() }.into();
			assert_ok!(penpal_runtime::PolkadotXcm::transfer_assets(
				penpal_runtime::RuntimeOrigin::signed(sender.clone()),
				bx!(dest.into()),
				bx!(to.into()),
				bx!(vec![(b_native.clone(), amount).into()].into()),
				0,
				Unlimited,
			));
		});
		let events = events_on_b();
		assert_eq!(settled(&events), vec![(transport, true)], "over {transport}");
		received.push(balance() - before);
	}
	assert_eq!(received[0], received[1], "the amount received differs between HRMP and spec-msg");
	assert!(received[0] > 0 && received[0] < amount);
}

fn queued_on_b() -> Vec<(&'static str, u64)> {
	PenpalB::execute_with(|| {
		pallet_message_queue::BookStateFor::<penpal_runtime::Runtime>::iter_keys()
			.map(|origin| {
				let count = penpal_runtime::MessageQueue::footprint(origin.clone()).storage.count;
				(origin, count)
			})
			.filter(|(_, count)| *count > 0)
			.map(|(origin, count)| {
				let transport = match origin {
					cumulus_primitives_core::AggregateMessageOrigin::SpecMsg(_) => "SpecMsg",
					cumulus_primitives_core::AggregateMessageOrigin::Sibling(_) => "Sibling",
					_ => "other",
				};
				(transport, count)
			})
			.collect()
	})
}

fn processed(events: Vec<penpal_runtime::RuntimeEvent>) -> Vec<([u8; 32], AggregateMessageOrigin)> {
	events
		.into_iter()
		.filter_map(|event| match event {
			penpal_runtime::RuntimeEvent::MessageQueue(
				pallet_message_queue::Event::Processed { id, origin, success: true, .. },
			) => Some((id.to_fixed_bytes(), origin)),
			_ => None,
		})
		.collect::<Vec<_>>()
}

#[test]
fn a_replacement_lane_enqueues_behind_its_predecessor_while_paused() {
	open_xcm_channel_a_to_b(0);
	PenpalA::force_xcm_version(Location::new(1, [Parachain(PARA_ID_B)]), XCM_VERSION);
	let old = lane_on_b(0);
	let root = RuntimeOrigin::root;
	PenpalB::execute_with(|| {
		assert_ok!(SpecMessaging::pause_inbound_channel(root(), old.sender, old.domain));
	});
	PenpalA::execute_with(|| {
		assert_ok!(route_to_b(Xcm(vec![UnsubscribeVersion, SetTopic([1; 32])])));
	});
	open_xcm_channel_a_to_b(1);
	PenpalA::execute_with(|| {
		assert_ok!(route_to_b(Xcm(vec![UnsubscribeVersion, SetTopic([2; 32])])));
	});
	// The successor can first be consumed in the block after the predecessor closes.
	PenpalB::execute_with(|| {});
	assert_eq!(queued_on_b(), vec![("SpecMsg", 2)]);
	PenpalB::execute_with(|| {
		use frame_support::traits::ServiceQueues;
		assert_ok!(SpecMessaging::resume_inbound_channel(root(), old.sender, old.domain));
		penpal_runtime::MessageQueue::service_queues(
			penpal_runtime::MessageQueueServiceWeight::get(),
		);
		let origin = AggregateMessageOrigin::SpecMsg(old.queue());
		assert_eq!(
			processed(PenpalB::events()),
			vec![([1; 32], origin.clone()), ([2; 32], origin)]
		);
	});
	assert!(queued_on_b().is_empty());
}

fn lane_on_b(num: u16) -> InChannelId {
	InChannelId { sender: PARA_ID_A.into(), domain: 0, num }
}

#[test]
fn two_way_xcm_advances_each_senders_own_ack() {
	let to_a = Location::new(1, [Parachain(PARA_ID_A)]);
	let to_b = Location::new(1, [Parachain(PARA_ID_B)]);
	PenpalA::force_xcm_version(to_b.clone(), XCM_VERSION);
	PenpalB::force_xcm_version(to_a.clone(), XCM_VERSION);
	open_xcm_channel_a_to_b(0);
	let root = RuntimeOrigin::root;
	PenpalA::execute_with(|| {
		assert_ok!(SpecMessaging::accept_open_channel(
			root(),
			PARA_ID_B.into(),
			0,
			0,
			<Runtime as Config>::MaxEncodedLeafSize::get(),
		));
	});
	PenpalB::execute_with(|| {
		assert_ok!(SpecMessaging::open_channel(root(), PARA_ID_A.into(), 0, 0));
	});
	PenpalB::execute_with(|| {
		assert!(xcm_channel_open(PARA_ID_A));
		assert_ok!(SpecMessaging::set_hrmp_closing(root(), PARA_ID_A.into()));
	});

	let send = |dest, topic| {
		let xcm = Xcm(vec![UnsubscribeVersion, SetTopic(topic)]);
		assert_ok!(send_xcm::<penpal_runtime::xcm_config::XcmRouter>(dest, xcm));
	};

	let ack = |peer: u32| {
		SpecMessaging::outbound_up_to()[&SpecMessaging::outbound_xcm_lane(peer.into())].0
	};
	PenpalA::execute_with(|| send(to_b, [1; 32]));
	PenpalB::execute_with(|| {
		send(to_a.clone(), [2; 32]);
		send(to_a, [3; 32]);
		assert_eq!(ack(PARA_ID_A), 0);
		assert_eq!(
			processed(PenpalB::events()),
			vec![([1; 32], AggregateMessageOrigin::SpecMsg(lane_on_b(0).queue()))]
		);
	});
	PenpalA::ext_wrapper(|| assert_eq!(ack(PARA_ID_B), 0));
	PenpalA::execute_with(|| {
		let from_b = AggregateMessageOrigin::SpecMsg(cumulus_primitives_core::InboundQueueId {
			sender: PARA_ID_B.into(),
			domain: 0,
		});
		assert_eq!(
			processed(PenpalA::events()),
			vec![([2; 32], from_b.clone()), ([3; 32], from_b)]
		);
		assert_eq!(ack(PARA_ID_B), 1);
	});
	PenpalB::execute_with(|| assert_eq!(ack(PARA_ID_A), 2));
}

fn route_to_b(message: Xcm<()>) -> Result<(), SendError> {
	send_xcm::<penpal_runtime::xcm_config::XcmRouter>(
		Location::new(1, [Parachain(PARA_ID_B)]),
		message,
	)
	.map(|_| ())
}

fn send_messages_to_b(count: u32, message: Xcm<()>) {
	for _ in 0..count {
		PenpalA::execute_with(|| {
			assert_ok!(route_to_b(message.clone()));
		});
	}
}

fn sent_on_lane_zero() -> u64 {
	let lane = SpecMessaging::outbound_xcm_lane(PARA_ID_B.into());
	assert_eq!(lane.num, 0);
	let stream = lane.data_stream();
	SpecMessaging::outbound_frontiers()
		.into_iter()
		.find_map(|(id, frontier)| (id == stream).then(|| frontier.leaf_count()))
		.unwrap_or(0)
}

fn advance_b_to(count: u64) {
	for _ in 0..=count {
		let consumed = PenpalB::execute_with(|| {
			InChannels::<Runtime>::get(lane_on_b(0).queue(), 0u16.to_be_bytes())
				.expect("inbound lane")
				.frontier
				.leaf_count()
		});
		if consumed == count {
			return;
		}
	}
	panic!("PenpalB did not consume {count} leaves");
}

#[test]
fn a_paused_lane_exhausts_credit_and_recovers_after_b_resumes() {
	PenpalA::force_xcm_version(Location::new(1, [Parachain(PARA_ID_B)]), XCM_VERSION);
	open_xcm_channel_a_to_b(0);
	let old = lane_on_b(0);
	PenpalB::execute_with(|| {
		assert_ok!(SpecMessaging::pause_inbound_channel(RuntimeOrigin::root(), old.sender, 0));
	});
	let pages = <Runtime as Config>::MaxQueueFootprint::get();
	let window = <Runtime as Config>::MaxInFlight::get();
	let peer = PARA_ID_B.into();
	let initial_factor = PenpalA::execute_with(|| DeliveryFeeFactor::<Runtime>::get(peer));

	// Two of these remarks cannot fit on one queue page.
	let page_size: u32 = <Runtime as pallet_message_queue::Config>::HeapSize::get();
	let remark = penpal_runtime::RuntimeCall::System(frame_system::Call::remark {
		remark: vec![0; page_size as usize / 2],
	});
	send_messages_to_b(
		pages,
		Xcm(vec![Transact {
			origin_kind: OriginKind::SovereignAccount,
			fallback_max_weight: None,
			call: remark.encode().into(),
		}]),
	);
	advance_b_to(u64::from(pages));
	PenpalB::ext_wrapper(|| {
		let footprint =
			penpal_runtime::MessageQueue::footprint(AggregateMessageOrigin::SpecMsg(old.queue()));
		assert_eq!(footprint.ready_pages, pages);
		assert!(!SpecMessaging::consumed_streams().channels.contains_key(&old));
	});

	let small = Xcm(vec![UnsubscribeVersion]);
	send_messages_to_b(window, small.clone());
	PenpalB::execute_with(|| {
		assert_eq!(
			InChannels::<Runtime>::get(old.queue(), old.num.to_be_bytes())
				.expect("paused lane")
				.frontier
				.leaf_count(),
			u64::from(pages)
		);
	});
	let lane = PenpalA::ext_wrapper(|| SpecMessaging::outbound_xcm_lane(peer));
	let high_factor = PenpalA::execute_with(|| {
		assert_eq!(SpecMessaging::outbound_up_to()[&lane].0, u64::from(pages));
		assert_eq!(sent_on_lane_zero() - u64::from(pages), u64::from(window));
		assert_eq!(
			route_to_b(small.clone()),
			Err(SendError::Transport("spec-msg XCM channel has no capacity"))
		);
		DeliveryFeeFactor::<Runtime>::get(peer)
	});
	assert!(high_factor > initial_factor);

	PenpalB::execute_with(|| {
		assert_ok!(SpecMessaging::resume_inbound_channel(RuntimeOrigin::root(), old.sender, 0));
	});
	let sent = u64::from(pages + window);
	advance_b_to(sent);
	assert!(queued_on_b().is_empty(), "B should drain the queue after resuming");
	PenpalA::execute_with(|| {
		assert_eq!(SpecMessaging::outbound_up_to()[&lane].0, sent);
		assert!(DeliveryFeeFactor::<Runtime>::get(peer) < high_factor);
		assert_ok!(route_to_b(small));
	});
}

fn assert_close_acknowledged(frontier: u64) {
	let old = lane_on_b(0);
	for _ in 0..=frontier {
		if PenpalB::ext_wrapper(|| {
			!InChannels::<Runtime>::contains_key(old.queue(), old.num.to_be_bytes())
		}) {
			break;
		}
		PenpalB::execute_with(|| {});
	}
	PenpalB::ext_wrapper(|| {
		assert!(!InChannels::<Runtime>::contains_key(old.queue(), old.num.to_be_bytes()));
		assert!(!SpecMessaging::consumed_streams().channels.contains_key(&old));
		let closed = Register { status: RegisterStatus::Closed, up_to: MessagePosition(frontier) };
		assert!(
			SpecMessaging::outbound_messages().contains(&(old.ack_stream(), vec![closed.encode()]))
		);
	});
	PenpalA::execute_with(|| {
		let lane = SpecMessaging::outbound_xcm_lane(PARA_ID_B.into());
		assert!(!OutChannels::<Runtime>::contains_key(lane));
		assert!(!SpecMessaging::outbound_up_to().contains_key(&lane));
		assert!(!SpecMessaging::consumed_streams().registers.contains_key(&lane));
	});
}

#[test]
fn a_closes_a_lane_at_full_credit() {
	PenpalA::force_xcm_version(Location::new(1, [Parachain(PARA_ID_B)]), XCM_VERSION);
	open_xcm_channel_a_to_b(0);
	let window = <Runtime as Config>::MaxInFlight::get();
	let small = Xcm(vec![UnsubscribeVersion]);
	send_messages_to_b(window, small.clone());
	PenpalA::execute_with(|| {
		assert_eq!(sent_on_lane_zero(), u64::from(window));
		assert_eq!(
			route_to_b(small),
			Err(SendError::Transport("spec-msg XCM channel has no capacity"))
		);
		assert_ok!(SpecMessaging::close_channel(RuntimeOrigin::root(), PARA_ID_B.into(), 0, 0));
		assert_eq!(sent_on_lane_zero(), u64::from(window) + 1);
	});
	assert_close_acknowledged(u64::from(window) + 1);
}

#[test]
fn b_requests_a_close_marker_and_acknowledges_it() {
	open_xcm_channel_a_to_b(0);
	let old = lane_on_b(0);
	PenpalB::execute_with(|| {
		assert_ok!(SpecMessaging::close_inbound_channel(RuntimeOrigin::root(), old.sender, 0, 0));
	});
	let closing = Register { status: RegisterStatus::Closing, up_to: MessagePosition(0) };
	PenpalB::ext_wrapper(|| {
		assert!(SpecMessaging::consumed_streams().channels.contains_key(&old));
		assert!(SpecMessaging::outbound_messages()
			.contains(&(old.ack_stream(), vec![closing.encode()])));
	});
	PenpalA::execute_with(|| {
		let lane = SpecMessaging::outbound_xcm_lane(PARA_ID_B.into());
		let state = OutChannels::<Runtime>::get(lane).expect("closing lane");
		assert_eq!(state.register.expect("A applied B's request").register, closing);
		assert!(!state.want_open);
		assert_eq!(sent_on_lane_zero(), 1);
	});
	assert_close_acknowledged(1);
	PenpalA::ext_wrapper(|| assert_eq!(sent_on_lane_zero(), 1));
}

#[test]
fn a_force_closed_lane_abandons_its_tail_and_lane_one_delivers() {
	open_xcm_channel_a_to_b(0);
	let old = lane_on_b(0);
	PenpalB::execute_with(|| {
		assert_ok!(SpecMessaging::pause_inbound_channel(RuntimeOrigin::root(), old.sender, 0));
	});
	let batch: u32 = <Runtime as Config>::MaxInboundMessagesPerItem::get();
	send_messages_to_b(batch + 1, Xcm(vec![UnsubscribeVersion]));
	let sent = PenpalA::ext_wrapper(sent_on_lane_zero);
	let frontier = PenpalB::execute_with(|| {
		let consumed = InChannels::<Runtime>::get(old.queue(), old.num.to_be_bytes())
			.expect("open lane")
			.frontier
			.leaf_count();
		let queued =
			penpal_runtime::MessageQueue::footprint(AggregateMessageOrigin::SpecMsg(old.queue()));
		assert_eq!(queued.storage.count, consumed);
		assert!(0 < consumed && consumed < sent);
		assert_ok!(SpecMessaging::force_close_inbound(RuntimeOrigin::root(), old.sender, 0, 0));
		consumed
	});
	assert_close_acknowledged(frontier);
	PenpalA::ext_wrapper(|| assert_eq!(sent_on_lane_zero(), sent));
	open_xcm_channel_a_to_b(1);
	send_a_to_b(Xcm(vec![UnsubscribeVersion]));
	assert_eq!(queued_on_b(), vec![("SpecMsg", frontier + 1)]);
	PenpalB::execute_with(|| {
		assert_ok!(SpecMessaging::resume_inbound_channel(
			RuntimeOrigin::root(),
			old.sender,
			old.domain
		));
	});
	assert!(queued_on_b().is_empty());
}

#[test]
fn suspended_xcm_execution_holds_hrmp_and_spec_msg_alike() {
	let root = || penpal_runtime::RuntimeOrigin::root();
	let sovereign = sovereign_of_a_on_b();
	PenpalB::fund_accounts(vec![(sovereign.clone(), 10 * penpal_runtime::UNIT)]);
	let balance = || {
		PenpalB::execute_with(|| {
			<penpal_runtime::Balances as frame_support::traits::fungible::Inspect<_>>::balance(
				&sovereign,
			)
		})
	};
	for transport in ["Sibling", "SpecMsg"] {
		if transport == "SpecMsg" {
			open_xcm_channel_a_to_b(0);
		}
		PenpalB::execute_with(|| {
			assert_ok!(penpal_runtime::XcmpQueue::suspend_xcm_execution(root()));
		});
		let before = balance();
		send_a_to_b(paid_remark());
		assert_eq!(settled(&events_on_b()), vec![], "executed while suspended over {transport}");
		assert_eq!(queued_on_b(), vec![(transport, 1)], "over {transport}");
		assert_eq!(balance(), before);
		PenpalB::execute_with(|| {
			assert_ok!(penpal_runtime::XcmpQueue::resume_xcm_execution(root()));
		});
		assert_eq!(queued_on_b(), vec![], "still queued after resuming over {transport}");
		assert!(balance() < before, "no fee paid after resuming over {transport}");
	}
}

#[test]
fn a_version_subscription_is_the_same_over_hrmp_and_spec_msg() {
	let root = || penpal_runtime::RuntimeOrigin::root();
	let b = Location::new(1, [Parachain(PARA_ID_B)]);
	let a = Location::new(1, [Parachain(PARA_ID_A)]);
	for transport in ["Sibling", "SpecMsg"] {
		if transport == "SpecMsg" {
			open_xcm_channel_a_to_b(0);
		}
		PenpalA::execute_with(|| {
			assert_ok!(penpal_runtime::PolkadotXcm::force_subscribe_version_notify(
				root(),
				bx!(b.clone().into()),
			));
		});
		let events = events_on_b();
		assert_eq!(settled(&events), vec![(transport, true)], "over {transport}");
		assert!(
			events.iter().any(|event| matches!(
				event,
				penpal_runtime::RuntimeEvent::PolkadotXcm(
					pallet_xcm::Event::VersionNotifyStarted { destination, .. }
				) if *destination == a
			)),
			"PenpalB did not start notifying PenpalA over {transport}"
		);
		let learned = PenpalA::execute_with(|| {
			PenpalA::events().iter().any(|event| {
				matches!(
					event,
					penpal_runtime::RuntimeEvent::PolkadotXcm(
						pallet_xcm::Event::SupportedVersionChanged { location, version }
					) if *location == b && *version == XCM_VERSION
				)
			})
		});
		assert!(learned, "PenpalA did not learn PenpalB's version over {transport}");
		PenpalA::execute_with(|| {
			assert_ok!(penpal_runtime::PolkadotXcm::force_unsubscribe_version_notify(
				root(),
				bx!(b.clone().into()),
			));
		});
		// PenpalA's reply to PenpalB's own version discovery may land in the same block.
		let settled = settled(&events_on_b());
		assert!(!settled.is_empty(), "no unsubscribe over {transport}");
		assert!(settled.iter().all(|s| *s == (transport, true)), "over {transport}: {settled:?}");
	}
}

#[test]
fn malformed_xcm_is_consumed_and_does_not_block_following_xcm() {
	let sovereign = sovereign_of_a_on_b();
	PenpalB::fund_accounts(vec![(sovereign.clone(), 10 * penpal_runtime::UNIT)]);
	open_xcm_channel_a_to_b(0);

	let lane = PenpalA::execute_with(|| {
		let lane = SpecMessaging::outbound_xcm_lane(PARA_ID_B.into());
		assert_ok!(route_to_b(Xcm(vec![UnsubscribeVersion])));
		// Model a faulty sender that commits an undecodable XCM as its first data leaf.
		let stream = lane.data_stream();
		let leaf = cumulus_primitives_spec_messaging_protocol::ChannelMessage::Data(vec![0xff; 4])
			.encode();
		let hash = cumulus_primitives_spec_messaging::leaf_hash(&leaf);
		cumulus_pallet_spec_messaging::OutboundMessages::<Runtime>::mutate(stream, |batch| {
			batch[0] = leaf.try_into().expect("test leaf fits");
		});
		cumulus_pallet_spec_messaging::OutboundLeafHashes::<Runtime>::mutate(stream, |hashes| {
			hashes[0] = hash;
		});
		assert_ok!(route_to_b(paid_remark()));
		lane
	});

	let events = events_on_b();
	PenpalB::ext_wrapper(|| {
		assert_eq!(
			InChannels::<Runtime>::get(lane_on_b(0).queue(), 0u16.to_be_bytes())
				.expect("open lane")
				.frontier
				.leaf_count(),
			2
		);
	});
	let expected_origin = AggregateMessageOrigin::SpecMsg(lane_on_b(0).queue());
	assert!(events.iter().any(|event| matches!(
		event,
		penpal_runtime::RuntimeEvent::MessageQueue(
			pallet_message_queue::Event::ProcessingFailed {
				origin,
				error: ProcessMessageError::Corrupt,
				..
			}
		) if *origin == expected_origin
	)));
	assert!(events.iter().any(|event| matches!(
		event,
		penpal_runtime::RuntimeEvent::MessageQueue(
			pallet_message_queue::Event::Processed { origin, success: true, .. }
		) if *origin == expected_origin
	)));
	assert!(events.iter().any(|event| matches!(
		event,
		penpal_runtime::RuntimeEvent::System(frame_system::Event::Remarked { sender, .. })
			if *sender == sovereign
	)));

	PenpalA::execute_with(|| {
		assert_eq!(SpecMessaging::outbound_up_to()[&lane].0, 2);
	});
}

#[test]
fn xcm_batch_executes_in_fifo_order_across_blocks_on_one_lane() {
	PenpalA::force_xcm_version(Location::new(1, [Parachain(PARA_ID_B)]), XCM_VERSION);
	open_xcm_channel_a_to_b(0);
	let per_item: u32 = <Runtime as Config>::MaxInboundMessagesPerItem::get();
	let count = per_item + 4;
	let lane = PenpalA::execute_with(|| {
		for i in 0..count {
			assert_ok!(route_to_b(Xcm(vec![UnsubscribeVersion, SetTopic([i as u8; 32])])));
		}
		SpecMessaging::outbound_xcm_lane(PARA_ID_B.into())
	});

	let expected_origin = AggregateMessageOrigin::SpecMsg(lane_on_b(0).queue());
	let mut received = Vec::new();
	let mut blocks_used = 0u32;
	for _ in 0..=count {
		let mut batch = Vec::new();
		for event in events_on_b() {
			if let penpal_runtime::RuntimeEvent::MessageQueue(
				pallet_message_queue::Event::Processed { id, origin, success, .. },
			) = event
			{
				assert_eq!(origin, expected_origin);
				assert!(success);
				batch.push(id.to_fixed_bytes());
			}
		}
		if !batch.is_empty() {
			blocks_used += 1;
			received.extend(batch);
		}
		if received.len() == count as usize {
			break;
		}
	}

	assert!(blocks_used >= 2, "batch of {count} should span multiple blocks");
	let expected: Vec<_> = (0..count).map(|i| [i as u8; 32]).collect();
	assert_eq!(received, expected);
	PenpalA::execute_with(|| {
		assert_eq!(SpecMessaging::outbound_up_to()[&lane].0, u64::from(count));
	});
}
