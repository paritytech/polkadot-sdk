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

//! XCM uses the newest outbound lane in domain 0 for each peer. Each `Data` leaf carries a
//! SCALE-encoded `VersionedXcm`. [`EnqueueToXcmQueue`] uses one queue per sender and domain.

use crate::{
	Config, Error, OnSpecMsgData, OutChannels, OutboundMessages, Pallet, ThisBlock, WeightInfo,
};
use alloc::vec::Vec;
use codec::{DecodeAll, DecodeLimit, Encode};
use core::marker::PhantomData;
use cumulus_primitives_spec_messaging::{InboundQueueId, StreamId};
use cumulus_primitives_spec_messaging_protocol::{ChannelMessage, OutChannelId};
use frame_support::{
	dispatch::DispatchClass,
	pallet_prelude::Weight,
	traits::{EnqueueMessage, Get, QueueFootprintQuery},
	BoundedSlice,
};
use frame_system::Phase;
use polkadot_parachain_primitives::primitives::Id as ParaId;
use polkadot_runtime_common::xcm_sender::PriceForMessageDelivery;
use polkadot_runtime_parachains::FeeTracker;
use sp_runtime::{traits::Convert, FixedU128, SaturatedConversion, Saturating};
use xcm::{latest::prelude::*, VersionedLocation, VersionedXcm, WrapVersion, MAX_XCM_DECODE_DEPTH};
use xcm_builder::InspectMessageQueues;

/// The channel `domain` XCM uses.
pub const XCM_CHANNEL_DOMAIN: u8 = 0;

/// Delivers XCM to the same queue whose ready pages gate admission.
/// `EnqueueWeight` charges per payload and `QueryWeight` once per channel.
pub struct EnqueueToXcmQueue<Queue, EnqueueWeight, QueryWeight>(
	PhantomData<(Queue, EnqueueWeight, QueryWeight)>,
);

impl<Queue, EnqueueWeight, QueryWeight> OnSpecMsgData
	for EnqueueToXcmQueue<Queue, EnqueueWeight, QueryWeight>
where
	Queue: EnqueueMessage<InboundQueueId> + QueueFootprintQuery<InboundQueueId>,
	EnqueueWeight: Convert<u32, Weight>,
	QueryWeight: Get<Weight>,
{
	fn ready_pages(queue: InboundQueueId) -> u32 {
		Queue::footprint(queue).ready_pages
	}

	fn ready_pages_weight() -> Weight {
		QueryWeight::get()
	}

	/// XCM runs with the sibling's origin, so no other domain may reach this queue.
	fn handles(domain: u8) -> bool {
		domain == XCM_CHANNEL_DOMAIN
	}

	fn on_data(queue: InboundQueueId, data: Vec<u8>) {
		if !Self::handles(queue.domain) {
			return;
		}
		let Ok(message) = BoundedSlice::try_from(&data[..]) else {
			frame_support::defensive!("spec-msg XCM payload exceeds the queue's `MaxMessageLen`");
			return;
		};
		Queue::enqueue_message(message, queue);
	}

	fn on_data_weight(len: u32) -> Weight {
		EnqueueWeight::convert(len)
	}

	fn max_len() -> u32 {
		<Queue as EnqueueMessage<InboundQueueId>>::MaxMessageLen::get()
	}
}

impl<T: Config> frame_support::traits::QueuePausedQuery<InboundQueueId> for crate::Pallet<T> {
	fn is_paused(queue: &InboundQueueId) -> bool {
		crate::PausedInbound::<T>::contains_key(queue)
	}
}

/// XCM sender to sibling parachains over Speculative Messaging. Place it **before** `XcmpQueue`,
/// which accepts any sibling.
///
/// - The XCM goes over the newest spec-msg XCM lane, even if HRMP is open too, and falls through
///   only while that lane has no state: none was opened, or the last one retired. A lane that
///   cannot send yet or any more refuses, so XCM never moves to HRMP in mid-stream.
/// - Opening a lane moves new XCM off HRMP. Close HRMP, if at all, only once the sender's
///   `XcmpQueue` and the relay channel have drained: closure drops what the relay channel still
///   holds. The receiver queues each transport separately, so XCM sent before and after the switch
///   can execute out of order.
/// - An open channel without capacity is a hard [`SendError::Transport`]: falling through would
///   lose the XCM in `XcmpQueue`.
/// - `Price` is usually `ExponentialPrice` over [`Pallet`], which charges more as the lane fills.
/// - Each delivery charges its weight to the block. A send during an extrinsic returns
///   [`SendError::Transport`] if it would exceed the normal-class or total block weight limit. A
///   hook's send, such as XCM the message queue executes, goes to the mandatory class with no room
///   check: the queue already metered the XCM, and a refused send would trap its assets. The
///   block's send caps still bound it.
///
/// `VersionWrapper` is usually `PolkadotXcm` (same destination `Location` as HRMP, so negotiated
/// versions carry over).
pub struct SpecMsgRouter<T, VersionWrapper, Price>(PhantomData<(T, VersionWrapper, Price)>);

/// Only the router can construct a ticket for delivery.
pub struct DeliveryTicket(OutChannelId, Vec<u8>, Option<XcmHash>);

impl<T, VersionWrapper, Price> SendXcm for SpecMsgRouter<T, VersionWrapper, Price>
where
	T: Config,
	VersionWrapper: WrapVersion,
	Price: PriceForMessageDelivery<Id = ParaId>,
{
	type Ticket = DeliveryTicket;

	fn validate(
		dest: &mut Option<Location>,
		msg: &mut Option<Xcm<()>>,
	) -> SendResult<Self::Ticket> {
		let d = dest.take().ok_or(SendError::MissingArgument)?;
		let id = match d.unpack() {
			(1, [Parachain(id)]) => ParaId::from(*id),
			_ => {
				*dest = Some(d);
				return Err(SendError::NotApplicable);
			},
		};
		let channel = Pallet::<T>::outbound_xcm_lane(id);
		let Some(state) = OutChannels::<T>::get(channel) else {
			*dest = Some(d);
			return Err(SendError::NotApplicable);
		};
		if state.send_size_limit().is_none() {
			return Err(SendError::Transport("spec-msg XCM channel is not open"));
		}

		let xcm = msg.take().ok_or(SendError::MissingArgument)?;
		let topic = match xcm.last() {
			Some(SetTopic(id)) => Some(*id),
			_ => None,
		};
		let price = Price::price_for_delivery(id, &xcm);
		let versioned = VersionWrapper::wrap_version(&d, xcm)
			.map_err(|()| SendError::DestinationUnsupported)?;
		versioned.check_is_decodable().map_err(|()| SendError::ExceedsMaxMessageSize)?;
		let encoded = versioned.encode();
		let capacity = match Pallet::<T>::can_send(channel, encoded.len()) {
			Err(Error::<T>::NotInitialized) if on_finished_block::<T>() => {
				Pallet::<T>::can_send_next_block(channel, encoded.len())
			},
			result => result,
		};
		capacity.map_err(|error| {
			if error == Error::<T>::MessageTooBig {
				SendError::ExceedsMaxMessageSize
			} else {
				SendError::Transport("spec-msg XCM channel has no capacity")
			}
		})?;
		// `deliver` charges the send unchecked, so a transaction's room is checked here, as
		// `CheckWeight` checks a normal call: within the class and within the block. A hook, such
		// as the message queue's `on_idle`, can fill the block outside the normal class.
		if send_class::<T>() == DispatchClass::Normal {
			let weights = T::BlockWeights::get();
			let limit = weights.get(DispatchClass::Normal).max_total.unwrap_or(weights.max_block);
			let send = delivery_weight::<T>(channel, encoded.len() as u32);
			let used = frame_system::BlockWeight::<T>::get();
			if !used.get(DispatchClass::Normal).saturating_add(send).all_lte(limit) ||
				!used.total().saturating_add(send).all_lte(weights.max_block)
			{
				return Err(SendError::Transport("block has no room for the spec-msg send"));
			}
		}
		Ok((DeliveryTicket(channel, encoded, topic), price))
	}

	fn deliver(
		DeliveryTicket(channel, encoded, topic): Self::Ticket,
	) -> Result<XcmHash, SendError> {
		// `eth_call` and `eth_estimateGas` send without calling `clear_messages` first.
		if on_finished_block::<T>() {
			Self::clear_messages();
		}
		let len = encoded.len();
		let weight = delivery_weight::<T>(channel, len as u32);
		let message_id = send_xcm_leaf::<T>(channel, encoded, topic)
			.map_err(|_| SendError::Transport("spec-msg XCM send failed"))?;
		// Not a call, so nothing else charges the send and the commit it causes.
		frame_system::Pallet::<T>::register_extra_weight_unchecked(weight, send_class::<T>());
		Ok(message_id)
	}
}

/// Whether the state is a finished block's, as in a runtime API call. Upgrade hooks also run
/// without an execution phase, but their sends must fail validation before fees are taken. In the
/// block that sets new code, the migration has not run, so this is false until the next block.
fn on_finished_block<T: Config>() -> bool {
	frame_system::Pallet::<T>::execution_phase().is_none() &&
		frame_system::LastRuntimeUpgrade::<T>::get()
			.is_some_and(|last| !last.was_upgraded(&T::Version::get()))
}

pub(super) fn send_xcm_leaf<T: Config>(
	channel: OutChannelId,
	encoded: Vec<u8>,
	topic: Option<XcmHash>,
) -> Result<XcmHash, Error<T>> {
	let message_id = topic.unwrap_or_else(|| sp_io::hashing::blake2_256(&encoded));
	let position = Pallet::<T>::send(channel, encoded)?;
	Pallet::<T>::deposit_event(crate::Event::XcmSent { channel, position, message_id });
	Ok(message_id)
}

/// Charge lane selection alongside the send.
pub fn delivery_weight<T: Config>(channel: OutChannelId, len: u32) -> Weight {
	Pallet::<T>::send_weight(channel, len).saturating_add(T::WeightInfo::outbound_xcm_lane())
}

/// All users share a lane's window, so each message in flight past half of it raises the price.
/// ACKs lower it again.
impl<T: Config> FeeTracker for Pallet<T> {
	type Id = ParaId;

	fn get_fee_factor(peer: ParaId) -> FixedU128 {
		let lane = Self::outbound_xcm_lane(peer);
		let Some(state) = OutChannels::<T>::get(lane) else { return Self::MIN_FEE_FACTOR };
		let excess =
			Self::in_flight(lane, &state).saturating_sub(u64::from(T::MaxInFlight::get() / 2));
		Self::EXPONENTIAL_FEE_BASE.saturating_pow(excess.saturated_into::<u32>() as usize)
	}

	fn set_fee_factor(_: ParaId, _: FixedU128) {}
}

/// The class a router send is charged to: a transaction's to the normal class, any other's, run by
/// a hook, to the mandatory class the hook runs in.
fn send_class<T: Config>() -> DispatchClass {
	match frame_system::Pallet::<T>::execution_phase() {
		Some(Phase::ApplyExtrinsic(_)) => DispatchClass::Normal,
		_ => DispatchClass::Mandatory,
	}
}

/// The dry-run APIs' view of this block's XCM sends: the XCM channels' `Data` leaves, decoded back
/// to the `VersionedXcm`s the router sent, keyed by destination. Mirrors `XcmpQueue`.
impl<T: Config, VersionWrapper, Price> InspectMessageQueues
	for SpecMsgRouter<T, VersionWrapper, Price>
{
	fn clear_messages() {
		Pallet::<T>::drain_outbound_messages();
		// The state is the last block's, whose `on_finalize` may have committed a root: a send
		// would then fail with `RootCommitted`, though it would not in a real block.
		ThisBlock::<T>::mutate_extant(|state| {
			state.sends = 0;
			state.committed = None;
		});
		// Finalization also unset the execution phase, which `Pallet::send` requires.
		if frame_system::Pallet::<T>::execution_phase().is_none() {
			frame_system::Pallet::<T>::note_finished_initialize();
		}
		// The weight is the last block's too: a full one would refuse a send a fresh block takes.
		frame_system::BlockWeight::<T>::kill();
	}

	fn get_messages() -> Vec<(VersionedLocation, Vec<VersionedXcm<()>>)> {
		OutboundMessages::<T>::iter()
			.filter_map(|(stream, leaves)| {
				let StreamId::Channel { recipient, domain, .. } = stream else { return None };
				if domain != XCM_CHANNEL_DOMAIN {
					return None;
				}
				let messages: Vec<_> = leaves
					.iter()
					.filter_map(|leaf| match ChannelMessage::decode_all(&mut &leaf[..]).ok()? {
						ChannelMessage::Data(data) => {
							VersionedXcm::<()>::decode_all_with_depth_limit(
								MAX_XCM_DECODE_DEPTH,
								&mut &data[..],
							)
							.ok()
						},
						_ => None,
					})
					.collect();
				(!messages.is_empty()).then(|| {
					(
						VersionedLocation::from(Location::new(1, Parachain(recipient.into()))),
						messages,
					)
				})
			})
			.collect()
	}
}
