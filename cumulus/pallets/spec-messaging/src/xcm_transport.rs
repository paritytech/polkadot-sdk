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

//! XCM over Speculative Messaging, on the peer's latest lane in domain 0, whose `Data` payload is
//! the SCALE-encoded `VersionedXcm`. Inbound, [`EnqueueToXcmQueue`] uses one queue per sender and
//! domain. Outbound, [`SpecMsgRouter`] sends to a sibling with no HRMP channel.

use crate::{
	BlockStreamsRoot, Config, DeliveryFeeFactor, Error, HrmpClosing, OnSpecMsgData,
	OutChannelState, OutChannels, OutboundMessages, Pallet, QueueFootprintQuery, WeightInfo,
};
use alloc::vec::Vec;
use codec::{DecodeAll, DecodeLimit, Encode};
use core::marker::PhantomData;
use cumulus_primitives_core::{ChannelStatus, GetChannelInfo};
use cumulus_primitives_spec_messaging::{InboundQueueId, MessagePosition, StreamId};
use cumulus_primitives_spec_messaging_protocol::{ChannelMessage, OutChannelId};
use frame_support::{
	dispatch::DispatchClass,
	pallet_prelude::Weight,
	traits::{EnqueueMessage, Get},
	BoundedSlice,
};
use frame_system::Phase;
use polkadot_parachain_primitives::primitives::Id as ParaId;
use polkadot_runtime_common::xcm_sender::PriceForMessageDelivery;
use polkadot_runtime_parachains::FeeTracker;
use sp_runtime::{traits::Convert, FixedU128};
use xcm::{latest::prelude::*, VersionedLocation, VersionedXcm, WrapVersion, MAX_XCM_DECODE_DEPTH};
use xcm_builder::InspectMessageQueues;

/// The channel `domain` XCM uses.
pub const XCM_CHANNEL_DOMAIN: u8 = 0;

/// [`OnSpecMsgData`] that forwards the XCM channel's payloads, in order, to the shared message
/// queue:
///
/// ```ignore
/// type DataHandler = EnqueueToXcmQueue<
/// 	TransformOrigin<MessageQueue, AggregateMessageOrigin, InboundQueueId, QueueToSpecMsg>,
/// 	EnqueueWeight,
/// >;
/// ```
///
/// `EnqueueWeight` maps a payload length to the weight of enqueueing it. Other channels are never
/// executed as XCM, since XCM runs with the sibling origin; they are dropped.
pub struct EnqueueToXcmQueue<Queue, EnqueueWeight>(PhantomData<(Queue, EnqueueWeight)>);

impl<Queue: EnqueueMessage<InboundQueueId>, EnqueueWeight: Convert<u32, Weight>> OnSpecMsgData
	for EnqueueToXcmQueue<Queue, EnqueueWeight>
{
	fn handles(domain: u8, _num: u16) -> bool {
		domain == XCM_CHANNEL_DOMAIN
	}

	fn on_data(source: ParaId, stream: StreamId, _position: MessagePosition, data: Vec<u8>) {
		let StreamId::Channel { domain, num, .. } = stream else { return };
		if !Self::handles(domain, num) {
			return;
		}
		let Ok(message) = BoundedSlice::try_from(&data[..]) else {
			frame_support::defensive!(
				"spec-msg XCM payload exceeds the queue's `MaxMessageLen`; dropped \
				 (`MaxMessageLen` must be at least `MaxEncodedLeafSize`)"
			);
			return;
		};
		Queue::enqueue_message(message, InboundQueueId { sender: source, domain });
	}

	fn on_data_weight(len: u32) -> Weight {
		EnqueueWeight::convert(len)
	}

	fn max_len() -> u32 {
		Queue::MaxMessageLen::get()
	}
}

/// [`QueueFootprintQuery`] over a message queue that reports footprints per [`InboundQueueId`],
/// such as `TransformOrigin<MessageQueue, AggregateMessageOrigin, InboundQueueId, QueueToSpecMsg>`.
/// With [`EnqueueToXcmQueue`], `QueryWeight` covers the queue book read and the proof of the
/// existing tail page read by the first enqueue.
pub struct QueueFootprintOf<Queue, QueryWeight = ()>(PhantomData<(Queue, QueryWeight)>);

impl<
		Queue: frame_support::traits::QueueFootprintQuery<InboundQueueId>,
		QueryWeight: Get<Weight>,
	> QueueFootprintQuery<InboundQueueId> for QueueFootprintOf<Queue, QueryWeight>
{
	fn ready_pages(id: &InboundQueueId) -> u32 {
		Queue::footprint(*id).ready_pages
	}

	fn ready_pages_weight() -> Weight {
		QueryWeight::get()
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
/// - HRMP wins while a channel exists (`Full` included), unless the sibling is [`HrmpClosing`].
/// - Otherwise the XCM goes over the spec-msg XCM channel if it is open, else falls through.
/// - During HRMP cutover, a closed spec-msg channel refuses new sends so HRMP can drain.
/// - An open channel without capacity is a hard [`SendError::Transport`]: falling through would
///   lose the XCM in `XcmpQueue`.
/// - `Price` is usually `ExponentialPrice` over [`Pallet`], which tracks the channel's congestion
///   in [`DeliveryFeeFactor`].
/// - Each delivery charges its weight to the block. A send during an extrinsic returns
///   [`SendError::Transport`] if it would exceed the normal-class or total block weight limit. A
///   hook's send, such as XCM the message queue executes, goes to the mandatory class with no room
///   check: the queue already metered the XCM, and a refused send would trap its assets. The
///   block's send caps still bound it.
///
/// `ChannelInfo` is usually `ParachainSystem`, `VersionWrapper` usually `PolkadotXcm` (same
/// destination `Location` as HRMP, so negotiated versions carry over).
pub struct SpecMsgRouter<T, ChannelInfo, VersionWrapper, Price>(
	PhantomData<(T, ChannelInfo, VersionWrapper, Price)>,
);

/// Only the router can construct a ticket for delivery.
pub struct DeliveryTicket(OutChannelId, Vec<u8>, Option<XcmHash>);

impl<T, ChannelInfo, VersionWrapper, Price> SendXcm
	for SpecMsgRouter<T, ChannelInfo, VersionWrapper, Price>
where
	T: Config,
	ChannelInfo: GetChannelInfo,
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
		let closing = HrmpClosing::<T>::contains_key(id);
		let hrmp_open =
			!closing && !matches!(ChannelInfo::get_channel_status(id), ChannelStatus::Closed);
		if hrmp_open {
			*dest = Some(d);
			return Err(SendError::NotApplicable);
		}
		let channel = Pallet::<T>::outbound_xcm_lane(id);
		let spec_msg_open =
			OutChannels::<T>::get(channel).is_some_and(|state| state.send_size_limit().is_some());
		if closing && !spec_msg_open {
			return Err(SendError::Transport("spec-msg XCM channel is closed during HRMP cutover"));
		}
		if !spec_msg_open {
			*dest = Some(d);
			return Err(SendError::NotApplicable);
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
			// A fee query runs after finalization. Upgrade hooks also run without an execution
			// phase, but their sends must fail validation before fees are taken. In the block that
			// sets new code, the migration has not run, so fee queries fail until the next block.
			Err(Error::<T>::NotInitialized)
				if frame_system::LastRuntimeUpgrade::<T>::get()
					.is_some_and(|last| !last.was_upgraded(&T::Version::get())) =>
			{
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
		let len = encoded.len();
		let weight = delivery_weight::<T>(channel, len as u32);
		let (position, message_id) = send_xcm_leaf::<T>(channel, encoded, topic)
			.map_err(|_| SendError::Transport("spec-msg XCM send failed"))?;
		raise_fee_on_send::<T>(channel, position, len);
		// Not a call, so nothing else charges the send and the commit it causes.
		frame_system::Pallet::<T>::register_extra_weight_unchecked(weight, send_class::<T>());
		Ok(message_id)
	}
}

pub(super) fn send_xcm_leaf<T: Config>(
	channel: OutChannelId,
	encoded: Vec<u8>,
	topic: Option<XcmHash>,
) -> Result<(MessagePosition, XcmHash), Error<T>> {
	let message_id = topic.unwrap_or_else(|| sp_io::hashing::blake2_256(&encoded));
	let position = Pallet::<T>::send(channel, encoded)?;
	Pallet::<T>::deposit_event(crate::Event::XcmSent { channel, position, message_id });
	Ok((position, message_id))
}

/// Charge lane selection and the fee-factor update alongside the send.
pub fn delivery_weight<T: Config>(channel: OutChannelId, len: u32) -> Weight {
	Pallet::<T>::send_weight(channel, len)
		.saturating_add(T::WeightInfo::outbound_xcm_lane())
		.saturating_add(T::DbWeight::get().reads_writes(1, 1))
}

/// The window is shared by every user of the chain, so whoever holds it past half pays more for
/// each further send, as HRMP prices a channel's queue.
fn is_congested<T: Config>(in_flight: u64) -> bool {
	in_flight > u64::from(T::MaxInFlight::get() / 2)
}

fn raise_fee_on_send<T: Config>(channel: OutChannelId, sent: MessagePosition, len: usize) {
	let up_to = OutChannels::<T>::get(channel).map_or(0, |state| state.acknowledged_up_to().0);
	let in_flight = sent.0.saturating_add(1).saturating_sub(up_to);
	if is_congested::<T>(in_flight) {
		Pallet::<T>::increase_fee_factor(channel.recipient, len as u128);
	}
}

/// A terminal register outside the sender's history shows no drop in congestion.
pub(super) fn lower_fee_on_ack<T: Config>(
	channel: OutChannelId,
	state: &OutChannelState,
	up_to: MessagePosition,
	sent: u64,
) {
	if channel.domain != XCM_CHANNEL_DOMAIN ||
		up_to.0 > sent ||
		state.register.is_some_and(|last| up_to <= last.register.up_to)
	{
		return;
	}
	// The first Open also clears any premium left by the predecessor.
	if up_to.0 == sent {
		if state.want_open || channel == Pallet::<T>::outbound_xcm_lane(channel.recipient) {
			DeliveryFeeFactor::<T>::remove(channel.recipient);
		}
	} else if state.want_open && !is_congested::<T>(sent - up_to.0) {
		Pallet::<T>::decrease_fee_factor(channel.recipient);
	}
}

impl<T: Config> FeeTracker for Pallet<T> {
	type Id = ParaId;

	fn get_fee_factor(id: ParaId) -> FixedU128 {
		DeliveryFeeFactor::<T>::get(id)
	}

	fn set_fee_factor(id: ParaId, val: FixedU128) {
		DeliveryFeeFactor::<T>::insert(id, val);
	}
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
impl<T: Config, ChannelInfo, VersionWrapper, Price> InspectMessageQueues
	for SpecMsgRouter<T, ChannelInfo, VersionWrapper, Price>
{
	fn clear_messages() {
		// Earlier sends still count against channel credit after their payloads are cleared.
		Pallet::<T>::drain_outbound_messages();
		// The state is the last block's, whose `on_finalize` may have committed a root: a send
		// would then fail with `RootCommitted`, though it would not in a real block.
		BlockStreamsRoot::<T>::kill();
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
