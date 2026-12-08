// This file is part of Cumulus.
// SPDX-License-Identifier: Unlicense

// This is free and unencumbered software released into the public domain.

// Anyone is free to copy, modify, publish, use, compile, sell, or
// distribute this software, either in source code form or as a compiled
// binary, for any purpose, commercial or non-commercial, and by any
// means.

// In jurisdictions that recognize copyright laws, the author or authors
// of this software dedicate any and all copyright interest in the
// software to the public domain. We make this dedication for the benefit
// of the public at large and to the detriment of our heirs and
// successors. We intend this dedication to be an overt act of
// relinquishment in perpetuity of all present and future rights to this
// software under copyright law.

// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS BE LIABLE FOR ANY CLAIM, DAMAGES OR
// OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE,
// ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR
// OTHER DEALINGS IN THE SOFTWARE.

// For more information, please refer to <http://unlicense.org/>

//! Penpal runtime tests for speculative messaging.

use crate::{xcm_config::XcmRouter, PolkadotXcm, Runtime, RuntimeOrigin, SpecMessaging};
use codec::DecodeAll;
use cumulus_pallet_parachain_system::{
	relay_state_snapshot::{MessagingStateSnapshot, RelayDispatchQueueRemainingCapacity},
	RelevantMessagingState,
};
use cumulus_pallet_spec_messaging::{
	AppliedRegister, OutChannelState, OutChannels, OutboundMessages,
};
use cumulus_primitives_core::{
	AbridgedHrmpChannel, AggregateMessageOrigin, InboundQueueId, ParaId,
};
use cumulus_primitives_spec_messaging::{MessagePosition, SPMS_ENGINE_ID};
use cumulus_primitives_spec_messaging_protocol::{
	ChannelMessage, InChannelId, Register, RegisterStatus,
};
use frame_support::{
	assert_ok,
	traits::{EnqueueMessage, Get, TransformOrigin},
	BoundedSlice,
};
use parachains_common::message_queue::QueueToSpecMsg;
use sp_runtime::{generic::DigestItem, BuildStorage};
use xcm::{latest::prelude::*, VersionedXcm};

const SIBLING: u32 = 2001;

fn new_test_ext() -> sp_io::TestExternalities {
	let mut ext: sp_io::TestExternalities = frame_system::GenesisConfig::<Runtime>::default()
		.build_storage()
		.expect("system genesis builds; qed")
		.into();
	ext.execute_with(|| {
		frame_system::Pallet::<Runtime>::initialize(&1, &Default::default(), &Default::default());
		<SpecMessaging as frame_support::traits::PreInherents>::pre_inherents();
		// Both transports wrap the XCM for the destination, which needs a default version.
		assert_ok!(PolkadotXcm::force_default_xcm_version(
			RuntimeOrigin::root(),
			Some(XCM_VERSION)
		));
	});
	ext
}

fn sibling() -> Location {
	Location::new(1, [Parachain(SIBLING)])
}

fn xcm() -> Xcm<()> {
	Xcm(vec![ClearOrigin])
}

/// Seed the state after applying the opening register.
fn open_spec_msg_channel() {
	let max_message_size = 102400;
	OutChannels::<Runtime>::insert(
		SpecMessaging::outbound_xcm_lane(SIBLING.into()),
		OutChannelState {
			want_open: true,

			register: Some(AppliedRegister {
				position: MessagePosition(0),
				register: Register {
					up_to: MessagePosition(0),
					status: RegisterStatus::Open { max_message_size },
				},
			}),
		},
	);
}

fn open_hrmp_channel() {
	RelevantMessagingState::<Runtime>::put(MessagingStateSnapshot {
		dmq_mqc_head: Default::default(),
		relay_dispatch_queue_remaining_capacity: RelayDispatchQueueRemainingCapacity {
			remaining_count: u32::MAX,
			remaining_size: u32::MAX,
		},
		ingress_channels: Vec::new(),
		egress_channels: vec![(
			SIBLING.into(),
			AbridgedHrmpChannel {
				max_capacity: 8,
				max_total_size: 102400,
				max_message_size: 102400,
				msg_count: 0,
				total_size: 0,
				mqc_head: None,
			},
		)],
	});
}

#[test]
fn hrmp_wins_while_a_channel_exists() {
	new_test_ext().execute_with(|| {
		open_hrmp_channel();
		open_spec_msg_channel();
		assert_ok!(send_xcm::<XcmRouter>(sibling(), xcm()));
		assert!(OutboundMessages::<Runtime>::iter().next().is_none());
	});
}

#[test]
fn without_hrmp_xcm_goes_over_spec_msg_only_on_an_open_channel() {
	new_test_ext().execute_with(|| {
		assert!(send_xcm::<XcmRouter>(sibling(), xcm()).is_err());
		assert!(OutboundMessages::<Runtime>::iter().next().is_none());

		// `WithUniqueTopic` appends a topic, so decode rather than compare.
		open_spec_msg_channel();
		assert_ok!(send_xcm::<XcmRouter>(sibling(), xcm()));
		let sent = OutboundMessages::<Runtime>::get(
			SpecMessaging::outbound_xcm_lane(SIBLING.into()).data_stream(),
		);
		assert_eq!(sent.len(), 1);
		let Ok(ChannelMessage::Data(data)) = ChannelMessage::decode_all(&mut &sent[0][..]) else {
			panic!("XCM travels as a `Data` leaf");
		};
		assert!(VersionedXcm::<()>::decode_all(&mut &data[..]).is_ok());

		let root = SpecMessaging::commit_streams_root().expect("a stream was touched; qed");
		assert_eq!(SpecMessaging::current_streams_root(), Some(root));
		assert!(frame_system::Pallet::<Runtime>::digest()
			.logs
			.iter()
			.any(|log| matches!(log, DigestItem::Consensus(id, _) if *id == SPMS_ENGINE_ID)));
	});
}

#[test]
fn spec_msg_and_pallet_xcm_report_the_same_message_id() {
	new_test_ext().execute_with(|| {
		open_spec_msg_channel();
		let channel = SpecMessaging::outbound_xcm_lane(SIBLING.into());
		let topic = [7; 32];
		for (position, message) in
			[xcm(), Xcm(vec![ClearOrigin, SetTopic(topic)])].into_iter().enumerate()
		{
			assert_ok!(PolkadotXcm::send(
				RuntimeOrigin::root(),
				Box::new(sibling().into()),
				Box::new(VersionedXcm::from(message)),
			));
			let crate::RuntimeEvent::PolkadotXcm(pallet_xcm::Event::Sent { message_id, .. }) =
				crate::System::events().pop().unwrap().event
			else {
				panic!("sending XCM must emit Sent");
			};
			if position == 1 {
				assert_eq!(message_id, topic);
			}
			crate::System::assert_has_event(
				cumulus_pallet_spec_messaging::Event::<Runtime>::XcmSent {
					channel,
					position: MessagePosition(position as u64),
					message_id,
				}
				.into(),
			);
		}
	});
}

fn finalized_delivery_fee() -> Result<xcm::VersionedAssets, xcm_runtime_apis::fees::Error> {
	use frame_support::traits::Hooks;
	use xcm_runtime_apis::fees::runtime_decl_for_xcm_payment_api::XcmPaymentApiV2;

	SpecMessaging::on_finalize(crate::System::block_number());
	let _ = crate::System::finalize();
	Runtime::query_delivery_fees(
		sibling().into(),
		VersionedXcm::from(xcm()),
		crate::FeeAssetId::get().into(),
	)
}

#[test]
fn delivery_fee_quotes_at_finalized_blocks_respect_lane_credit() {
	use cumulus_pallet_spec_messaging::Config;
	use xcm_runtime_apis::fees::Error;

	let max_in_flight = <Runtime as Config>::MaxInFlight::get();
	for sent in [1, max_in_flight] {
		new_test_ext().execute_with(|| {
			open_spec_msg_channel();
			let (_, fee) = send_xcm::<XcmRouter>(sibling(), xcm()).expect("open lane has credit");
			for _ in 1..sent {
				assert_ok!(send_xcm::<XcmRouter>(sibling(), xcm()));
			}
			let quote = finalized_delivery_fee();
			if sent == max_in_flight {
				assert_eq!(quote, Err(Error::Unroutable));
			} else {
				assert_eq!(quote, Ok(fee.into()));
			}
		});
	}
}

#[test]
fn an_advancing_ack_lowers_the_next_finalized_fee_quote() {
	use codec::Encode;
	use cumulus_primitives_spec_messaging::{leaf_hash_with_version, MmrFrontier, LEAF_VERSION};
	use cumulus_primitives_spec_messaging_protocol::{LossyRead, MessagingInherentData};

	new_test_ext().execute_with(|| {
		let channel = SpecMessaging::outbound_xcm_lane(SIBLING.into());
		assert_ok!(SpecMessaging::open_channel(
			RuntimeOrigin::root(),
			channel.recipient,
			channel.domain,
			channel.num
		));
		let mut frontier = MmrFrontier::new();
		let mut apply_ack = |up_to, max_message_size| {
			let payload = Register {
				up_to: MessagePosition(up_to),
				status: RegisterStatus::Open { max_message_size },
			}
			.encode();
			let before = frontier.clone();
			frontier.append(leaf_hash_with_version(LEAF_VERSION, &payload));
			let read = LossyRead { frontier: before, payloads: vec![payload] };
			assert_ok!(SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				MessagingInherentData { registers: [(channel, read)].into(), ..Default::default() }
			));
		};
		let quote = || Assets::try_from(finalized_delivery_fee().unwrap()).unwrap();

		apply_ack(0, 1024);
		let window: u32 = <Runtime as cumulus_pallet_spec_messaging::Config>::MaxInFlight::get();
		for _ in 0..window / 2 + 2 {
			assert_ok!(send_xcm::<XcmRouter>(sibling(), xcm()));
		}
		let congested = quote();
		initialize_next_block();
		apply_ack(2, 1024);
		let reduced = quote();
		assert!(reduced < congested);
		initialize_next_block();
		apply_ack(2, 2048);
		assert_eq!(quote(), reduced);
	});
}

#[test]
fn a_closing_hrmp_channel_diverts_new_xcm_while_it_drains() {
	new_test_ext().execute_with(|| {
		open_hrmp_channel();
		open_spec_msg_channel();
		assert_ok!(SpecMessaging::set_hrmp_closing(RuntimeOrigin::root(), SIBLING.into()));
		assert_ok!(send_xcm::<XcmRouter>(sibling(), xcm()));
		let stream = SpecMessaging::outbound_xcm_lane(SIBLING.into()).data_stream();
		assert_eq!(OutboundMessages::<Runtime>::get(stream).len(), 1);
	});
}

#[test]
fn consumed_payloads_fit_the_message_queue() {
	assert!(
		pallet_message_queue::MaxMessageLenOf::<Runtime>::get() >=
			<Runtime as cumulus_pallet_spec_messaging::Config>::MaxEncodedLeafSize::get(),
		"the message queue's `HeapSize` is too small for the pallet's `MaxEncodedLeafSize`",
	);
}

#[test]
fn enqueue_weight_covers_an_existing_tail_page() {
	use codec::Encode;
	use cumulus_pallet_spec_messaging::{Config, OnSpecMsgData, QueueFootprintQuery};

	let mut ext = new_test_ext();
	ext.execute_with(|| consume(&[vec![0; 100 * 1024]]));
	ext.commit_all().expect("queued message commits; qed");

	let channel = InChannelId { sender: SIBLING.into(), domain: 0, num: 0 };
	let (_, proof) = ext.execute_and_prove(|| {
		assert_eq!(<Runtime as Config>::QueueFootprint::ready_pages(&channel.queue()), 1);
		consume(&[vec![1]]);
	});
	let per_channel = <Runtime as Config>::QueueFootprint::ready_pages_weight();
	type QueueEntries =
		(pallet_message_queue::BookStateFor<Runtime>, pallet_message_queue::Pages<Runtime>);
	let entries = <QueueEntries as frame_support::traits::StorageInfoTrait>::storage_info();
	let proof_bound: u64 = entries
		.iter()
		.map(|entry| 2475 + u64::from(entry.max_size.expect("queue entry size is bounded; qed")))
		.sum();
	assert!(per_channel.proof_size() >= proof_bound, "each queue entry needs its own proof");
	let weight = per_channel.saturating_add(<Runtime as Config>::DataHandler::on_data_weight(1));
	assert!(
		weight.proof_size() >= proof.encoded_size() as u64,
		"charged {} proof bytes for a {}-byte enqueue proof",
		weight.proof_size(),
		proof.encoded_size(),
	);
}

#[test]
fn a_full_delivery_queue_stops_consuming_its_channel() {
	new_test_ext().execute_with(|| {
		let channel = InChannelId { sender: SIBLING.into(), domain: 0, num: 0 };
		assert_ok!(SpecMessaging::accept_open_channel(
			RuntimeOrigin::root(),
			channel.sender,
			channel.domain,
			channel.num,
			102_400,
		));
		assert!(SpecMessaging::consumed_streams().channels.contains_key(&channel));

		// A message of nearly a page each, so every one takes its own ready page.
		let body = vec![0u8; 100 * 1024];
		let message = BoundedSlice::try_from(&body[..]).expect("fits the queue; qed");
		type Queue = TransformOrigin<
			crate::MessageQueue,
			AggregateMessageOrigin,
			InboundQueueId,
			QueueToSpecMsg,
		>;
		let limit = <Runtime as cumulus_pallet_spec_messaging::Config>::MaxQueueFootprint::get();
		for _ in 0..limit {
			Queue::enqueue_message(message, channel.queue());
		}
		assert!(!SpecMessaging::consumed_streams().channels.contains_key(&channel));
	});
}

#[test]
fn an_xcm_one_framing_short_of_the_bound_is_the_largest_that_fits() {
	new_test_ext().execute_with(|| {
		open_spec_msg_channel();
		// Channel framing counts toward the protocol's message bound.
		assert_ok!(SpecMessaging::can_send(
			SpecMessaging::outbound_xcm_lane(SIBLING.into()),
			102_395
		));
		assert!(SpecMessaging::can_send(SpecMessaging::outbound_xcm_lane(SIBLING.into()), 102_396)
			.is_err());
	});
}

fn consume(payloads: &[Vec<u8>]) {
	use cumulus_pallet_spec_messaging::OnSpecMsgData;
	let stream = cumulus_primitives_spec_messaging::StreamId::Channel {
		recipient: crate::ParachainInfo::parachain_id(),
		domain: 0,
		num: 0,
	};
	for (i, payload) in payloads.iter().enumerate() {
		<Runtime as cumulus_pallet_spec_messaging::Config>::DataHandler::on_data(
			SIBLING.into(),
			stream,
			MessagePosition(i as u64),
			payload.clone(),
		);
	}
}

fn queue_events() -> Vec<pallet_message_queue::Event<Runtime>> {
	frame_system::Pallet::<Runtime>::events()
		.into_iter()
		.filter_map(|record| match record.event {
			crate::RuntimeEvent::MessageQueue(event) => Some(event),
			_ => None,
		})
		.collect()
}

/// Weighed past what the queue may spend on one message.
fn overweight_xcm() -> Xcm<()> {
	use codec::Encode;
	let set_code = crate::RuntimeCall::System(frame_system::Call::set_code { code: vec![] });
	let transact = Transact {
		origin_kind: OriginKind::Superuser,
		call: set_code.encode().into(),
		fallback_max_weight: None,
	};
	Xcm(vec![transact.clone(), transact])
}

#[test]
fn junk_and_overweight_xcm_do_not_hold_up_the_channel() {
	use codec::Encode;
	use frame_support::traits::ServiceQueues;
	use pallet_message_queue::Event;
	new_test_ext().execute_with(|| {
		let payloads = [
			VersionedXcm::from(xcm()).encode(),
			vec![0xff; 64],
			VersionedXcm::from(overweight_xcm()).encode(),
			VersionedXcm::from(Xcm::<()>(vec![ClearOrigin, ClearOrigin])).encode(),
		];
		consume(&payloads);
		<crate::MessageQueue as ServiceQueues>::service_queues(
			crate::MessageQueueServiceWeight::get(),
		);

		let index = |id: sp_core::H256| {
			payloads.iter().position(|p| sp_io::hashing::blake2_256(p) == id.0).unwrap()
		};
		let settled: Vec<_> = queue_events()
			.into_iter()
			.map(|event| match event {
				Event::Processed { id, .. } => (index(id), "processed"),
				Event::ProcessingFailed { id, .. } => (index(id), "failed"),
				Event::OverweightEnqueued { id, .. } => (index(id.into()), "overweight"),
				other => panic!("unexpected {other:?}"),
			})
			.collect();
		assert_eq!(settled, [(0, "processed"), (1, "failed"), (2, "overweight"), (3, "processed")]);
	});
}

#[test]
fn a_parked_overweight_xcm_survives_handover_in_the_shared_queue() {
	use codec::Encode;
	use cumulus_pallet_spec_messaging::InChannels;
	use cumulus_primitives_spec_messaging_protocol::MessagingInherentData;
	use frame_support::{traits::ServiceQueues, weights::Weight};
	use pallet_message_queue::Event;
	new_test_ext().execute_with(|| {
		let lane = InChannelId { sender: SIBLING.into(), domain: 0, num: 0 };
		let accept = |num| {
			SpecMessaging::accept_open_channel(RuntimeOrigin::root(), lane.sender, 0, num, 102_400)
		};
		assert_ok!(accept(0));
		assert_ok!(accept(1));
		let data = ChannelMessage::Data(VersionedXcm::from(overweight_xcm()).encode());
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			MessagingInherentData {
				channels: [(lane, vec![data.encode(), ChannelMessage::Close.encode()])].into(),
				..Default::default()
			}
		));
		<crate::MessageQueue as ServiceQueues>::service_queues(
			crate::MessageQueueServiceWeight::get(),
		);
		let (page, index) = queue_events()
			.into_iter()
			.find_map(|event| match event {
				Event::OverweightEnqueued { page_index, message_index, .. } => {
					Some((page_index, message_index))
				},
				_ => None,
			})
			.expect("the XCM is overweight; qed");
		next_block();
		assert!(!InChannels::<Runtime>::contains_key(lane.queue(), lane.num.to_be_bytes()));
		let successor = InChannelId { num: 1, ..lane };
		assert!(SpecMessaging::consumed_streams().channels.contains_key(&successor));
		let topic = [1; 32];
		let xcm = Xcm::<()>(vec![UnsubscribeVersion, SetTopic(topic)]);
		let leaf = ChannelMessage::Data(VersionedXcm::from(xcm).encode()).encode();
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			MessagingInherentData {
				channels: [(successor, vec![leaf])].into(),
				..Default::default()
			}
		));
		crate::MessageQueue::service_queues(crate::MessageQueueServiceWeight::get());
		let queue = AggregateMessageOrigin::SpecMsg(lane.queue());
		assert!(queue_events().iter().any(|event| matches!(event,
			Event::Processed { id, origin, success: true, .. } if id.0 == topic && origin == &queue
		)));
		assert_ok!(crate::MessageQueue::execute_overweight(
			RuntimeOrigin::signed([0; 32].into()),
			queue,
			page,
			index,
			Weight::MAX,
		));
	});
}

#[test]
fn messaging_inherent_leaves_room_for_the_encoded_validation_data() {
	use codec::Encode;
	use cumulus_primitives_core::{InboundDownwardMessage, InboundHrmpMessage};
	use cumulus_primitives_parachain_inherent as para;
	use cumulus_primitives_spec_messaging_protocol::{MessagingInherentData, INHERENT_IDENTIFIER};
	use frame_support::{
		dispatch::DispatchClass,
		inherent::{InherentData, ProvideInherent},
		traits::InherentBuilder,
	};

	new_test_ext().execute_with(|| {
		let lane = InChannelId { sender: SIBLING.into(), domain: 0, num: 0 };
		assert_ok!(SpecMessaging::accept_open_channel(
			RuntimeOrigin::root(),
			lane.sender,
			0,
			0,
			102_400
		));
		let first = ChannelMessage::Data(vec![1]).encode();
		let both = MessagingInherentData {
			channels: [(lane, vec![first, ChannelMessage::Data(vec![2; 8192]).encode()])].into(),
			..Default::default()
		};
		let xt_len = |call| crate::UncheckedExtrinsic::new_inherent(call).encoded_size() as u32;
		let full_len = xt_len(
			cumulus_pallet_spec_messaging::Call::<Runtime>::enact_messages { data: both.clone() }
				.into(),
		);
		let limit = *crate::RuntimeBlockLength::get().max.get(DispatchClass::Mandatory);
		let mut legacy = para::v0::ParachainInherentData {
			validation_data: Default::default(),
			relay_chain_state: sp_api::StorageProof::empty(),
			downward_messages: vec![],
			horizontal_messages: [(
				lane.sender,
				(1..=64).map(|sent_at| InboundHrmpMessage { sent_at, data: vec![1] }).collect(),
			)]
			.into(),
		};
		let mut hrmp = InherentData::new();
		let current: para::ParachainInherentData = legacy.clone().into();
		hrmp.put_data(para::INHERENT_IDENTIFIER, &current).unwrap();
		legacy.horizontal_messages.clear();
		// Fill the DMP byte budget so the remaining tiny messages are encoded as hashes.
		let dmp_budget = crate::RuntimeBlockWeights::get().max_block.proof_size() as usize / 6;
		legacy
			.downward_messages
			.push(InboundDownwardMessage { sent_at: 1, msg: vec![0; dmp_budget] });
		legacy
			.downward_messages
			.extend((2..=64).map(|sent_at| InboundDownwardMessage { sent_at, msg: vec![1] }));
		let mut dmp = InherentData::new();
		dmp.put_data(para::PARACHAIN_INHERENT_IDENTIFIER_V0, &legacy).unwrap();

		for (mut inputs, expect_hashed_dmp) in [(hrmp, false), (dmp, true)] {
			inputs.put_data(INHERENT_IDENTIFIER, &both).unwrap();
			let validation = crate::ParachainSystem::create_inherent(&inputs).unwrap();
			let cumulus_pallet_parachain_system::Call::set_validation_data {
				inbound_messages_data,
				..
			} = &validation
			else {
				panic!("expected validation data")
			};
			let (_, hashed) = inbound_messages_data.downward_messages.messages();
			assert_eq!(!hashed.is_empty(), expect_hashed_dmp);
			let validation_len = xt_len(validation.into());
			// Both spec-msg payloads would exceed FRAME's length limit by one byte.
			let used = limit - validation_len - full_len + 1;
			frame_system::BlockSize::<Runtime>::put(used);
			let selected = SpecMessaging::create_inherent(&inputs).unwrap();
			let cumulus_pallet_spec_messaging::Call::enact_messages { data } = &selected else {
				panic!("expected the messaging inherent");
			};
			assert_eq!(data.channels[&lane].len(), 1);
			assert!(used + validation_len + xt_len(selected.into()) <= limit);
		}
	});
}

fn next_block() {
	use frame_support::traits::Hooks;
	<SpecMessaging as Hooks<_>>::on_finalize(crate::System::block_number());
	initialize_next_block();
}

fn initialize_next_block() {
	use frame_support::traits::Hooks;
	let number = frame_system::Pallet::<Runtime>::block_number();
	frame_system::Pallet::<Runtime>::initialize(
		&(number + 1),
		&Default::default(),
		&Default::default(),
	);
	<SpecMessaging as Hooks<_>>::on_initialize(number + 1);
	<SpecMessaging as frame_support::traits::PreInherents>::pre_inherents();
	frame_system::Pallet::<Runtime>::note_finished_initialize();
}

fn sent_topics() -> Vec<u8> {
	let stream = SpecMessaging::outbound_xcm_lane(SIBLING.into()).data_stream();
	OutboundMessages::<Runtime>::get(stream)
		.iter()
		.map(|leaf| {
			let Ok(ChannelMessage::Data(data)) = ChannelMessage::decode_all(&mut &leaf[..]) else {
				panic!("XCM travels as a `Data` leaf");
			};
			let message: Xcm<()> =
				VersionedXcm::<()>::decode_all(&mut &data[..]).unwrap().try_into().unwrap();
			match message.0.last() {
				Some(SetTopic(topic)) => topic[0],
				other => panic!("no topic: {other:?}"),
			}
		})
		.collect()
}

#[test]
fn a_send_flood_stops_at_the_in_flight_window_in_order_and_raises_the_fee() {
	use cumulus_pallet_spec_messaging::DeliveryFeeFactor;
	new_test_ext().execute_with(|| {
		open_spec_msg_channel();
		frame_system::Pallet::<Runtime>::note_finished_initialize();
		let window: u32 = <Runtime as cumulus_pallet_spec_messaging::Config>::MaxInFlight::get();
		let topic = |n: u8| Xcm::<()>(vec![ClearOrigin, SetTopic([n; 32])]);
		let mut sent = Vec::new();
		for n in 0..200u8 {
			match send_xcm::<XcmRouter>(sibling(), topic(n)) {
				Ok(_) => {},
				Err(SendError::Transport("block has no room for the spec-msg send")) => {
					sent.extend(sent_topics());
					next_block();
					assert_ok!(send_xcm::<XcmRouter>(sibling(), topic(n)));
				},
				Err(e) => {
					assert_eq!(e, SendError::Transport("spec-msg XCM channel has no capacity"));
					assert_eq!(sent.len() + sent_topics().len(), window as usize, "at send {n}");
				},
			}
		}
		sent.extend(sent_topics());
		assert_eq!(sent, (0..window as u8).collect::<Vec<_>>(), "every accepted send, in order");
		assert!(DeliveryFeeFactor::<Runtime>::get(ParaId::from(SIBLING)) > 1.into());
	});
}
