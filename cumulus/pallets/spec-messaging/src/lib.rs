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

//! # Speculative Messaging pallet
//!
//! Sender: accumulates outbound streams (per-stream MMR frontiers) and commits one [`StreamsRoot`]
//! per block as an [`SPMS_ENGINE_ID`] digest; `validate_block` emits the bundle's last one as the
//! `Provides` UMP signal. Receiver: consumes fetched inbound payloads through
//! [`Call::enact_messages`] by recomputation into channel frontiers, writing the block's
//! [`ConsumptionRecord`]. The inherent carries no proofs; the PoV lift binds the endpoint.
//!
//! Lifecycle: block `N` stages its sends and consumption; at block end
//! [`Pallet::commit_streams_root`] publishes pending ack registers and folds the [`StreamsRoot`];
//! the first spec-msg action of `N+1`
//! ([`Pallet::roll_over`]) drains the sends and clears transient state.
//!
//! Run this pallet last in `PreInherents` so it captures the remaining block weight for the
//! messaging inherent.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::{
	collections::{BTreeMap, BTreeSet},
	vec::Vec,
};
use codec::{Compact, DecodeAll, Encode, MaxEncodedLen};
use core::marker::PhantomData;
use cumulus_primitives_core::CumulusDigestItem;
use cumulus_primitives_spec_messaging::{
	leaf_hash_with_version, streams_root::update_tree_leaf, AppliedRegister, ChannelMessage,
	ConsumedStreams, ConsumptionRecord, InChannelId, InChannelState, InboundQueueId, InboundStatus,
	InnerNode, Interval, LossyRead, MessagePosition, MessagingInherentData, MmrExtensionProof,
	MmrFrontier, MmrRoot, NodeKey, NodeLookup, NodeStore, OutChannelId, OutChannelState, Payload,
	ProvideConsumptionRecord, Register, RegisterStatus, StreamId, StreamProof, StreamsRoot,
	TreeError, TreeRootEntry, INHERENT_IDENTIFIER, LEAF_VERSION, MAX_SPECULATIVE_MESSAGE_LEN,
	SPMS_ENGINE_ID,
};
use frame_support::{
	ensure,
	inherent::InherentData,
	pallet_prelude::Weight,
	traits::{EnsureOrigin, Get, PreInherents},
	BoundedBTreeSet, BoundedVec,
};
use polkadot_core_primitives::Hash;
use polkadot_parachain_primitives::primitives::Id as ParaId;
use polkadot_primitives::v9::MAX_COMMITMENT_ENTRIES;
use sp_runtime::{generic::DigestItem, SaturatedConversion};

pub use pallet::*;

use channel_policy::{InChannelPolicy, OutChannelPolicy};

pub const MAX_CLEANUP_CHANNELS: u32 = 32;

const LOG_TARGET: &str = "runtime::spec-msg";

#[cfg(feature = "runtime-benchmarks")]
mod benchmarking;
mod channel_policy;
#[cfg(test)]
mod mock;
#[cfg(test)]
mod tests;
pub mod weights;
pub mod xcm_transport;

pub use weights::WeightInfo;
pub use xcm_transport::{EnqueueToXcmQueue, QueueFootprintOf, SpecMsgRouter, XCM_CHANNEL_DOMAIN};

/// Query the footprint of the execution queue shared by a sender's lanes in one domain.
pub trait QueueFootprintQuery<Id> {
	/// Number of ready pages in the queue.
	fn ready_pages(id: &Id) -> u32;

	/// Weight of a footprint query. With [`EnqueueToXcmQueue`],
	/// include the proof of the existing tail page read by the channel's first enqueue.
	fn ready_pages_weight() -> Weight {
		Weight::zero()
	}
}

impl<Id> QueueFootprintQuery<Id> for () {
	fn ready_pages(_: &Id) -> u32 {
		0
	}
}

/// Sink for consumed `Data` payloads. `()` drops them; [`EnqueueToXcmQueue`] executes the XCM
/// channel's payloads as XCM.
pub trait OnSpecMsgData {
	/// Whether the runtime can accept an inbound channel on this lane.
	fn handles(_domain: u8, _num: u16) -> bool {
		true
	}

	/// One `Data` payload, consumed in order at `position` of `(source, stream)`.
	fn on_data(source: ParaId, stream: StreamId, position: MessagePosition, data: Vec<u8>);

	/// Upper bound of [`Self::on_data`] for a payload of `len` bytes.
	fn on_data_weight(len: u32) -> Weight;

	/// The longest `data` this handler accepts; `integrity_test` keeps
	/// [`Config::MaxEncodedLeafSize`] within it, so no consumed payload is dropped for its size.
	fn max_len() -> u32 {
		u32::MAX
	}
}

impl OnSpecMsgData for () {
	fn on_data(_: ParaId, _: StreamId, _: MessagePosition, _: Vec<u8>) {}

	fn on_data_weight(_: u32) -> Weight {
		Weight::zero()
	}
}

#[frame_support::pallet]
pub mod pallet {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;

	#[pallet::pallet]
	#[pallet::without_storage_info]
	pub struct Pallet<T>(_);

	#[pallet::config]
	pub trait Config: frame_system::Config<RuntimeEvent: From<Event<Self>>> {
		/// This parachain's own id; consumed streams are addressed to it.
		type SelfParaId: Get<ParaId>;

		/// Maximum size in bytes of an encoded channel or register leaf.
		#[pallet::constant]
		type MaxEncodedLeafSize: Get<u32>;

		/// Per-stream, per-block cap on outbound sends.
		#[pallet::constant]
		type MaxMessagesPerBlock: Get<u32>;

		/// The in-flight gate: at most `MaxInFlight` leaves sent and unconfirmed by the peer's
		/// watermark.
		#[pallet::constant]
		type MaxInFlight: Get<u32>;

		/// Per-block cap on ordinary sends. Inherent Close signals and register publications
		/// are charged to the operation that requires them.
		#[pallet::constant]
		type MaxSendsPerBlock: Get<u32>;

		/// Per-block cap on streams the inherent may touch; `<= MAX_COMMITMENT_ENTRIES`.
		#[pallet::constant]
		type MaxTouchedStreams: Get<u32>;

		/// Cap on distinct streams the candidate bundle may touch. It must cover the block proof
		/// size divided by a lift's reservation, so the proof size always binds first.
		#[pallet::constant]
		type MaxBundleStreams: Get<u32>;

		/// Per-item cap on inbound messages consumed.
		#[pallet::constant]
		type MaxInboundMessagesPerItem: Get<u32>;

		/// Maximum number of ready pages in the queue shared by a sender's lanes in one domain.
		#[pallet::constant]
		type MaxQueueFootprint: Get<u32>;

		/// Query the footprint of the shared inbound queue.
		type QueueFootprint: QueueFootprintQuery<InboundQueueId>;

		/// Sink for consumed `Data` payloads.
		type DataHandler: OnSpecMsgData;

		/// Fixed block weight set aside for the runtime's other inherents.
		type OtherInherentsWeight: Get<Weight>;

		/// The migrator's `MaxServiceWeight`, reserved only while a migration is running.
		type MigrationServiceWeight: Get<Weight>;

		/// Weight information for the calls and hooks.
		type WeightInfo: WeightInfo;

		/// Origin allowed to open an outbound channel.
		type OpenChannelOrigin: EnsureOrigin<Self::RuntimeOrigin>;

		/// Origin allowed to accept and close an inbound channel.
		/// Accept a lane only after the relay runtime checks the receiver's `Requires` against
		/// the sender's `Provides`.
		type AcceptChannelOrigin: EnsureOrigin<Self::RuntimeOrigin>;

		/// Origin allowed to flag a sibling's HRMP channel as closing in favour of spec-msg.
		type ChannelManagementOrigin: EnsureOrigin<Self::RuntimeOrigin>;
	}

	/// Per-stream outbound MMR frontiers; reflects state as of the previous block.
	#[pallet::storage]
	pub type OutboundFrontier<T: Config> =
		StorageMap<_, Twox64Concat, StreamId, MmrFrontier, ValueQuery>;

	/// Outbound sends of this block only, per stream; drained into the frontiers next block.
	/// The batch and its leaf hashes must stay readable if an upgrade lowers the per-stream cap.
	#[pallet::storage]
	pub type OutboundMessages<T: Config> = StorageMap<
		_,
		Twox64Concat,
		StreamId,
		WeakBoundedVec<BoundedVec<u8, T::MaxEncodedLeafSize>, T::MaxMessagesPerBlock>,
		ValueQuery,
	>;

	/// Leaf hashes of [`OutboundMessages`], in the same order. A payload is hashed once, at send,
	/// so the commit and the next block's drain read only hashes.
	#[pallet::storage]
	pub type OutboundLeafHashes<T: Config> = StorageMap<
		_,
		Twox64Concat,
		StreamId,
		WeakBoundedVec<Hash, T::MaxMessagesPerBlock>,
		ValueQuery,
	>;

	/// Ordinary sends this block, across all streams.
	#[pallet::storage]
	pub type SendsThisBlock<T: Config> = StorageValue<_, u32, ValueQuery>;

	/// This block's committed [`StreamsRoot`] (the `Provides` source); transient. `Some(None)` once
	/// an idle block has committed, so a later send is rejected there too.
	#[pallet::storage]
	pub type BlockStreamsRoot<T: Config> = StorageValue<_, Option<StreamsRoot>, OptionQuery>;

	/// Root of the commitment-tree node cache over every outbound stream. Each commit folds the
	/// block's touched streams into it, so it must hold every stream from the first send on.
	#[pallet::storage]
	pub type TreeRoot<T: Config> = StorageValue<_, TreeRootEntry, OptionQuery>;

	/// Inner nodes of the [`TreeRoot`] trie.
	#[pallet::storage]
	pub type TreeNodes<T: Config> = StorageMap<_, Twox64Concat, NodeKey, InnerNode, OptionQuery>;

	/// The block whose roll-over has run, with the number of sends it drained. See
	/// [`Pallet::roll_over`].
	#[pallet::storage]
	pub type RolledOver<T: Config> = StorageValue<_, (BlockNumberFor<T>, u32), OptionQuery>;

	/// Sender side, per outbound channel.
	#[pallet::storage]
	pub type OutChannels<T: Config> =
		StorageMap<_, Twox64Concat, OutChannelId, OutChannelState, OptionQuery>;

	/// Highest outbound lane number allocated per peer and domain, retained after cleanup.
	#[pallet::storage]
	pub type LastOutboundLane<T: Config> = StorageMap<_, Twox64Concat, (ParaId, u8), u16>;
	/// Highest inbound lane number allocated per peer and domain, retained after cleanup.
	#[pallet::storage]
	pub type LastInboundLane<T: Config> = StorageMap<_, Twox64Concat, (ParaId, u8), u16>;

	/// Receiver side, per inbound lane. Big-endian lane numbers keep the oldest lane first under
	/// each queue prefix.
	#[pallet::storage]
	pub type InChannels<T: Config> = StorageDoubleMap<
		_,
		Twox64Concat,
		InboundQueueId,
		Identity,
		[u8; 2],
		InChannelState,
		OptionQuery,
	>;

	/// Siblings whose HRMP channel is being closed in favour of spec-msg. While a sibling is
	/// flagged, [`SpecMsgRouter`] treats its HRMP channel as closed: new XCM goes over spec-msg,
	/// while `XcmpQueue` keeps draining what HRMP already queued. See
	/// [`Pallet::set_hrmp_closing`].
	#[pallet::storage]
	pub type HrmpClosing<T: Config> = StorageMap<_, Twox64Concat, ParaId, (), OptionQuery>;

	/// Inbound queues paused through [`QueuePausedQuery`]. See
	/// [`Pallet::pause_inbound_channel`].
	#[pallet::storage]
	pub type PausedInbound<T: Config> =
		StorageMap<_, Twox64Concat, InboundQueueId, (), OptionQuery>;

	/// The factor that multiplies the base delivery fee of [`SpecMsgRouter`]'s XCM to a sibling.
	/// It rises while that sibling's XCM channel is congested.
	#[pallet::storage]
	pub type DeliveryFeeFactor<T: Config> = StorageMap<
		_,
		Twox64Concat,
		ParaId,
		sp_runtime::FixedU128,
		ValueQuery,
		polkadot_runtime_parachains::GetMinFeeFactor<Pallet<T>>,
	>;

	/// Captured after block initialization and consumed by the block's only messaging inherent.
	#[pallet::storage]
	pub type InherentBudget<T: Config> = StorageValue<_, Weight, OptionQuery>;

	/// This block's consumption intervals; grouped/sorted by [`Pallet::consumption_record`],
	/// cleared next block. Bounded by [`Config::MaxTouchedStreams`].
	#[pallet::storage]
	#[pallet::unbounded]
	pub type ConsumptionOutbox<T: Config> =
		StorageValue<_, Vec<(ParaId, StreamId, Interval)>, ValueQuery>;

	/// Streams touched across blocks in the candidate bundle: a stream's first touch reserves its
	/// lift, and the touched sources are their parachains. Cleared on index 0. `create_inherent`
	/// reads no register whose stream is here, so its bundles need no `advances`.
	#[pallet::storage]
	pub type BundleStreams<T: Config> =
		StorageValue<_, BoundedBTreeSet<(ParaId, StreamId), T::MaxBundleStreams>, ValueQuery>;

	/// Inbound channels whose latest register must be checked for publication at block end.
	#[pallet::storage]
	#[pallet::unbounded]
	pub type PendingRegisterPublishes<T: Config> =
		StorageValue<_, BTreeSet<InChannelId>, ValueQuery>;

	#[pallet::event]
	#[pallet::generate_deposit(pub(super) fn deposit_event)]
	pub enum Event<T: Config> {
		/// An outbound lane was opened.
		ChannelOpened { channel: OutChannelId },
		/// An inbound lane was accepted.
		ChannelAccepted { channel: InChannelId },
		/// An outbound channel was closed from our side.
		ChannelClosed { channel: OutChannelId },
		/// An inbound channel was closed from our side.
		InboundChannelClosed { channel: InChannelId },
		/// An ack register was published at block end.
		RegisterPublished { channel: InChannelId, up_to: MessagePosition, status: RegisterStatus },
		/// A message was consumed in order.
		MessageConsumed { source: ParaId, stream: StreamId, position: MessagePosition },
		/// Governance cleared the listed lanes of an offboarded peer.
		PeerChannelsRemoved {
			peer: ParaId,
			channels: BoundedVec<(u8, u16), ConstU32<MAX_CLEANUP_CHANNELS>>,
		},
		/// The receiver abandoned the lane's unconsumed tail.
		InboundChannelForceClosed { channel: InChannelId },
		/// The receiver raised an open inbound lane's `max_message_size`.
		InboundMaxMessageSizeRaised { channel: InChannelId, max_message_size: u32 },
		/// The sender stopped watching the lane without waiting for a terminal register.
		OutboundChannelForceClosed {
			channel: OutChannelId,
			/// The last applied watermark, or `None` before the first ACK.
			last_observed_up_to: Option<MessagePosition>,
			sent: MessagePosition,
		},
		/// The outbound stream position of a successfully sent XCM.
		XcmSent {
			channel: OutChannelId,
			position: MessagePosition,
			/// The trailing `SetTopic` ID, or the Blake2-256 hash of the encoded `VersionedXcm`.
			message_id: xcm::latest::XcmHash,
		},
		/// The peer's terminal watermark and the sender's leaf count when it applied `Closed`.
		OutboundChannelRetired {
			channel: OutChannelId,
			reported_up_to: MessagePosition,
			sent: MessagePosition,
		},
	}

	#[pallet::error]
	#[derive(PartialEq, Eq)]
	pub enum Error<T> {
		/// Leaf or `max_message_size` exceeds the supported limit.
		MessageTooBig,
		/// Stream over [`Config::MaxMessagesPerBlock`] this block.
		TooManyMessages,
		/// Ordinary sends reached [`Config::MaxSendsPerBlock`].
		TooManySends,
		/// A consume item with no payloads.
		EmptyItem,
		/// [`Config::MaxTouchedStreams`] exhausted.
		TooManyStreams,
		/// An item's payloads or frontier would violate MMR rules or exceed bounds.
		BadFrontier,
		/// This block's `StreamsRoot` is already committed; a later send could not be served.
		RootCommitted,
		/// `enact_messages` already ran this block.
		AlreadyEnacted,
		/// A channel to this chain itself.
		ChannelToSelf,
		/// The channel is not open for sending.
		NotOpen,
		/// The send would exceed the `MaxInFlight` credit gate.
		NoCredit,
		/// A register read is not exactly one leaf, or does not decode as a [`Register`].
		BadRegister,
		/// No such channel exists.
		UnknownChannel,
		/// The channel is already closed from this side.
		AlreadyClosed,
		/// Send attempted before pallet initialization (e.g. during runtime upgrade).
		NotInitialized,
		/// The lane number must exceed the last allocated number.
		UnexpectedLaneNumber,
		/// An inherent item violated protocol admission rules.
		NotAdmitted,
		/// Inbound messages in one item exceed [`Config::MaxInboundMessagesPerItem`].
		TooManyInboundMessages,
		/// Candidate bundle exceeded `MAX_COMMITMENT_ENTRIES` distinct sources.
		MaxCommitmentEntriesExceeded,
		/// The data handler does not serve this inbound lane.
		UnsupportedLane,
		/// The messaging inherent exceeds this block's remaining weight allocation.
		InherentOverweight,
		/// The new `max_message_size` is smaller than the lane's current limit.
		MaxMessageSizeDecreased,
	}

	#[pallet::hooks]
	impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {
		fn on_initialize(_n: BlockNumberFor<T>) -> Weight {
			let drained = Self::roll_over();
			T::WeightInfo::on_initialize(drained)
				.saturating_add(T::WeightInfo::idle_commit())
				// PreInherents reads the block weight and migration status and writes the budget.
				.saturating_add(T::DbWeight::get().reads_writes(2, 1))
		}

		#[cfg(feature = "try-runtime")]
		fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
			for (queue, num, state) in InChannels::<T>::iter() {
				if state.is_watched() {
					ensure!(
						state.max_message_size <= T::MaxEncodedLeafSize::get(),
						"spec-msg: MaxEncodedLeafSize is below the advertised inbound message size"
					);
					// An unhandled lane's payloads would be dropped and still acknowledged.
					ensure!(
						T::DataHandler::handles(queue.domain, u16::from_be_bytes(num)),
						"spec-msg: DataHandler does not handle a watched inbound lane"
					);
				}
			}
			Ok(Vec::new())
		}

		fn on_finalize(_n: BlockNumberFor<T>) {
			let _ = Self::commit_streams_root();
		}

		fn integrity_test() {
			assert!(
				1 <= T::MaxInFlight::get() && T::MaxInFlight::get() < T::MaxMessagesPerBlock::get(),
				"1 <= MaxInFlight < MaxMessagesPerBlock required",
			);
			assert!(
				T::MaxTouchedStreams::get() <= MAX_COMMITMENT_ENTRIES,
				"`MaxTouchedStreams` must not exceed `MAX_COMMITMENT_ENTRIES`",
			);
			assert!(
				T::MaxBundleStreams::get() as u64 * lift_len() as u64 >=
					T::BlockWeights::get().max_block.proof_size(),
				"`MaxBundleStreams` lifts must cover the block proof size",
			);
			// The stream caps must also be usable in a block with no competing work.
			let (inherent, block) = (max_inherent_weight::<T>(), T::BlockWeights::get().max_block);
			assert!(
				inherent.all_lte(block),
				"the messaging inherent the caps allow ({inherent:?}) must fit the block ({block:?})",
			);
			assert!(
				Register::max_encoded_len() <= T::MaxEncodedLeafSize::get() as usize,
				"`MaxEncodedLeafSize` must fit a channel register",
			);
			assert!(
				T::MaxEncodedLeafSize::get() <= T::DataHandler::max_len(),
				"`MaxEncodedLeafSize` must not exceed the data handler's `max_len`",
			);
			// Receivers refuse to fetch a longer leaf, which would stall its channel for good.
			assert!(
				T::MaxEncodedLeafSize::get() <= MAX_SPECULATIVE_MESSAGE_LEN,
				"`MaxEncodedLeafSize` must not exceed `MAX_SPECULATIVE_MESSAGE_LEN`",
			);
		}
	}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		/// Consume this block's fetched payloads by recomputation and record them.
		/// Strict-on-import: any invalid item invalidates the block.
		#[pallet::call_index(0)]
		#[pallet::weight((enact_weight::<T>(data), DispatchClass::Mandatory))]
		pub fn enact_messages(origin: OriginFor<T>, data: MessagingInherentData) -> DispatchResult {
			ensure_none(origin)?;
			Self::roll_over();
			let limit = InherentBudget::<T>::take().ok_or(Error::<T>::AlreadyEnacted)?;
			let weight = enact_weight::<T>(&data)
				.saturating_add_proof_size(bare_extrinsic_len(data.encoded_size() as u64));

			let us = T::SelfParaId::get();
			let mut budget = BundleBudget::load::<T>();

			for (channel_id, payloads) in data.channels {
				ensure!(!payloads.is_empty(), Error::<T>::EmptyItem);
				ensure!(
					payloads.len() as u32 <= T::MaxInboundMessagesPerItem::get(),
					Error::<T>::TooManyInboundMessages
				);
				let stream = channel_id.sender_data_stream(us);
				let bytes = Self::lift_reservation(&budget, stream, None)?;
				Self::consume_channel_item(channel_id, payloads)?;
				budget.record(stream, bytes);
			}

			for (channel_id, lossy) in data.registers {
				let stream = channel_id.peer_ack_stream(us);
				let skip = Self::consume_register_item(channel_id, lossy)?;
				let bytes = Self::lift_reservation(&budget, stream, skip)?;
				budget.record(stream, bytes);
			}

			ensure!(
				weight.saturating_add_proof_size(budget.reserved).all_lte(limit),
				Error::<T>::InherentOverweight
			);
			BundleStreams::<T>::put(
				BoundedBTreeSet::try_from(budget.streams)
					.map_err(|_| Error::<T>::TooManyStreams)?,
			);
			// Lifts are attached after the block is built, so their proof size is charged here.
			// Extra weight is outside the call's declared weight, so weight reclaim cannot refund
			// it.
			frame_system::Pallet::<T>::register_extra_weight_unchecked(
				Weight::from_parts(0, budget.reserved),
				DispatchClass::Mandatory,
			);
			Ok(())
		}

		/// Open a fresh outbound lane to `recipient`, closing our previous lane in `domain` if
		/// still open from our side.
		#[pallet::call_index(1)]
		#[pallet::weight(
			T::WeightInfo::open_channel().saturating_add(commit_weight::<T>(1, 0))
		)]
		pub fn open_channel(
			origin: OriginFor<T>,
			recipient: ParaId,
			domain: u8,
			num: u16,
		) -> DispatchResult {
			T::OpenChannelOrigin::ensure_origin(origin)?;
			ensure!(recipient != T::SelfParaId::get(), Error::<T>::ChannelToSelf);
			let channel = OutChannelId { recipient, domain, num };
			let last = LastOutboundLane::<T>::get((recipient, domain));
			ensure!(last.is_none_or(|n| num > n), Error::<T>::UnexpectedLaneNumber);
			if let Some(last) = last {
				let previous = OutChannelId { num: last, ..channel };
				if let Some(state) = OutChannels::<T>::get(previous).filter(|lane| lane.want_open) {
					Self::close_outbound(previous, state)?;
				}
			}
			LastOutboundLane::<T>::insert((recipient, domain), num);
			OutChannels::<T>::insert(channel, OutChannelState { want_open: true, register: None });
			Self::deposit_event(Event::ChannelOpened { channel });
			Ok(())
		}

		/// Accept a fresh inbound lane from `sender` with an encoded-leaf limit of
		/// `max_message_size`.
		#[pallet::call_index(2)]
		#[pallet::weight(
			T::WeightInfo::accept_open_channel()
				.saturating_add(commit_weight::<T>(0, 1))
		)]
		pub fn accept_open_channel(
			origin: OriginFor<T>,
			sender: ParaId,
			domain: u8,
			num: u16,
			max_message_size: u32,
		) -> DispatchResult {
			T::AcceptChannelOrigin::ensure_origin(origin)?;
			ensure!(sender != T::SelfParaId::get(), Error::<T>::ChannelToSelf);
			ensure!(T::DataHandler::handles(domain, num), Error::<T>::UnsupportedLane);
			ensure!(max_message_size <= T::MaxEncodedLeafSize::get(), Error::<T>::MessageTooBig);
			let channel = InChannelId { sender, domain, num };
			let last = LastInboundLane::<T>::get((sender, domain));
			ensure!(last.is_none_or(|n| num > n), Error::<T>::UnexpectedLaneNumber);
			LastInboundLane::<T>::insert((sender, domain), num);
			InChannels::<T>::insert(
				channel.queue(),
				channel.num.to_be_bytes(),
				InChannelState {
					frontier: MmrFrontier::new(),
					status: InboundStatus::Open,
					max_message_size,
					published: None,
				},
			);
			PendingRegisterPublishes::<T>::mutate(|set| set.insert(channel));
			Self::deposit_event(Event::ChannelAccepted { channel });
			Ok(())
		}

		/// Raise an open inbound lane's `max_message_size`; the current size is a no-op.
		#[pallet::call_index(11)]
		#[pallet::weight(
			T::WeightInfo::raise_max_message_size()
				.saturating_add(commit_weight::<T>(0, 1))
		)]
		pub fn raise_max_message_size(
			origin: OriginFor<T>,
			sender: ParaId,
			domain: u8,
			num: u16,
			max_message_size: u32,
		) -> DispatchResult {
			T::AcceptChannelOrigin::ensure_origin(origin)?;
			ensure!(max_message_size <= T::MaxEncodedLeafSize::get(), Error::<T>::MessageTooBig);
			let channel = InChannelId { sender, domain, num };
			let mut state = InChannels::<T>::get(channel.queue(), channel.num.to_be_bytes())
				.ok_or(Error::<T>::UnknownChannel)?;
			ensure!(state.status == InboundStatus::Open, Error::<T>::AlreadyClosed);
			ensure!(
				max_message_size >= state.max_message_size,
				Error::<T>::MaxMessageSizeDecreased
			);
			if max_message_size == state.max_message_size {
				return Ok(());
			}
			state.max_message_size = max_message_size;
			InChannels::<T>::insert(channel.queue(), channel.num.to_be_bytes(), state);
			PendingRegisterPublishes::<T>::mutate(|set| set.insert(channel));
			Self::deposit_event(Event::InboundMaxMessageSizeRaised { channel, max_message_size });
			Ok(())
		}

		/// Close an outbound channel from our side.
		#[pallet::call_index(3)]
		#[pallet::weight(
			T::WeightInfo::close_channel().saturating_add(commit_weight::<T>(1, 0))
		)]
		pub fn close_channel(
			origin: OriginFor<T>,
			recipient: ParaId,
			domain: u8,
			num: u16,
		) -> DispatchResult {
			T::OpenChannelOrigin::ensure_origin(origin)?;
			let channel = OutChannelId { recipient, domain, num };
			let state = OutChannels::<T>::get(channel).ok_or(Error::<T>::UnknownChannel)?;
			ensure!(state.want_open, Error::<T>::AlreadyClosed);
			Self::close_outbound(channel, state)?;
			Ok(())
		}

		/// Retire an outbound lane without waiting for the receiver or appending a close marker.
		#[pallet::call_index(12)]
		#[pallet::weight(T::WeightInfo::force_close())]
		pub fn force_close(
			origin: OriginFor<T>,
			recipient: ParaId,
			domain: u8,
			num: u16,
		) -> DispatchResult {
			T::OpenChannelOrigin::ensure_origin(origin)?;
			let channel = OutChannelId { recipient, domain, num };
			let state = OutChannels::<T>::take(channel).ok_or(Error::<T>::UnknownChannel)?;
			Self::deposit_event(Event::OutboundChannelForceClosed {
				channel,
				last_observed_up_to: state.register.map(|applied| applied.register.up_to),
				sent: MessagePosition(Self::sent_count(channel.data_stream())),
			});
			Ok(())
		}

		/// Close an inbound channel from our side.
		#[pallet::call_index(4)]
		#[pallet::weight(
			T::WeightInfo::close_inbound_channel()
				.saturating_add(commit_weight::<T>(0, 1))
		)]
		pub fn close_inbound_channel(
			origin: OriginFor<T>,
			sender: ParaId,
			domain: u8,
			num: u16,
		) -> DispatchResult {
			T::AcceptChannelOrigin::ensure_origin(origin)?;
			let channel = InChannelId { sender, domain, num };
			let mut state = InChannels::<T>::get(channel.queue(), channel.num.to_be_bytes())
				.ok_or(Error::<T>::UnknownChannel)?;
			ensure!(state.status == InboundStatus::Open, Error::<T>::AlreadyClosed);
			state.status = InboundStatus::Closing;
			InChannels::<T>::insert(channel.queue(), channel.num.to_be_bytes(), state);
			PendingRegisterPublishes::<T>::mutate(|set| set.insert(channel));
			Self::deposit_event(Event::InboundChannelClosed { channel });
			Ok(())
		}

		/// Abandon the unconsumed tail. XCM already in the shared queue remains eligible to
		/// execute.
		#[pallet::call_index(10)]
		#[pallet::weight(
			T::WeightInfo::force_close_inbound().saturating_add(commit_weight::<T>(0, 1))
		)]
		pub fn force_close_inbound(
			origin: OriginFor<T>,
			sender: ParaId,
			domain: u8,
			num: u16,
		) -> DispatchResult {
			T::AcceptChannelOrigin::ensure_origin(origin)?;
			let channel = InChannelId { sender, domain, num };
			InChannels::<T>::try_mutate(
				channel.queue(),
				channel.num.to_be_bytes(),
				|lane| -> DispatchResult {
					let state = lane.as_mut().ok_or(Error::<T>::UnknownChannel)?;
					ensure!(state.is_watched(), Error::<T>::AlreadyClosed);
					state.status = InboundStatus::Closed;
					Ok(())
				},
			)?;
			PendingRegisterPublishes::<T>::mutate(|set| set.insert(channel));
			Self::deposit_event(Event::InboundChannelForceClosed { channel });
			Ok(())
		}

		/// Remove the listed channels and the peer's XCM routing state after governance confirms
		/// the peer has offboarded. Paused queues stay paused until governance calls
		/// [`Self::resume_inbound_channel`], even after the last lane is removed.
		#[pallet::call_index(9)]
		#[pallet::weight(T::WeightInfo::clean_offboarded_peer(channels.len() as u32))]
		pub fn clean_offboarded_peer(
			origin: OriginFor<T>,
			peer: ParaId,
			channels: BoundedVec<(u8, u16), ConstU32<MAX_CLEANUP_CHANNELS>>,
		) -> DispatchResult {
			frame_system::ensure_root(origin)?;
			for &(domain, num) in channels.iter() {
				let inbound = InChannelId { sender: peer, domain, num };
				InChannels::<T>::remove(inbound.queue(), inbound.num.to_be_bytes());
				OutChannels::<T>::remove(OutChannelId { recipient: peer, domain, num });
			}
			HrmpClosing::<T>::remove(peer);
			DeliveryFeeFactor::<T>::remove(peer);
			Self::deposit_event(Event::PeerChannelsRemoved { peer, channels });
			Ok(())
		}

		/// Route new XCM to the open spec-msg channel while HRMP drains. Wait for the sender's
		/// XCMP queue and the relay HRMP channel to drain before requesting relay closure.
		/// Closure drops what the relay channel still holds.
		/// The receiver uses separate queues, so messages can execute out of order.
		/// Clear the flag with [`Pallet::clear_hrmp_closing`] before reopening HRMP.
		#[pallet::call_index(5)]
		#[pallet::weight((T::WeightInfo::set_hrmp_closing(), DispatchClass::Operational))]
		pub fn set_hrmp_closing(origin: OriginFor<T>, peer: ParaId) -> DispatchResult {
			T::ChannelManagementOrigin::ensure_origin(origin)?;
			let open = OutChannels::<T>::get(Self::outbound_xcm_lane(peer))
				.is_some_and(|state| state.send_size_limit().is_some());
			ensure!(open, Error::<T>::NotOpen);
			HrmpClosing::<T>::insert(peer, ());
			Ok(())
		}

		/// Clear the [`HrmpClosing`] flag for `peer`: the router prefers HRMP again whenever an
		/// HRMP channel is open. XCM already sent over spec-msg is still delivered. Idempotent.
		#[pallet::call_index(6)]
		#[pallet::weight((T::WeightInfo::clear_hrmp_closing(), DispatchClass::Operational))]
		pub fn clear_hrmp_closing(origin: OriginFor<T>, peer: ParaId) -> DispatchResult {
			T::ChannelManagementOrigin::ensure_origin(origin)?;
			HrmpClosing::<T>::remove(peer);
			Ok(())
		}

		/// Pause execution for every lane from this sender in the domain.
		/// Consumption stops when the queue reaches `MaxQueueFootprint`. Idempotent.
		#[pallet::call_index(7)]
		#[pallet::weight((T::WeightInfo::pause_inbound_channel(), DispatchClass::Operational))]
		pub fn pause_inbound_channel(
			origin: OriginFor<T>,
			sender: ParaId,
			domain: u8,
		) -> DispatchResult {
			T::ChannelManagementOrigin::ensure_origin(origin)?;
			PausedInbound::<T>::insert(InboundQueueId { sender, domain }, ());
			Ok(())
		}

		/// Resume the delivery queue paused by [`Pallet::pause_inbound_channel`]. Idempotent.
		#[pallet::call_index(8)]
		#[pallet::weight((T::WeightInfo::resume_inbound_channel(), DispatchClass::Operational))]
		pub fn resume_inbound_channel(
			origin: OriginFor<T>,
			sender: ParaId,
			domain: u8,
		) -> DispatchResult {
			T::ChannelManagementOrigin::ensure_origin(origin)?;
			PausedInbound::<T>::remove(InboundQueueId { sender, domain });
			Ok(())
		}
	}

	#[pallet::inherent]
	impl<T: Config> ProvideInherent for Pallet<T> {
		type Call = Call<T>;
		type Error = MakeFatalError<()>;
		const INHERENT_IDENTIFIER: InherentIdentifier =
			cumulus_primitives_spec_messaging::INHERENT_IDENTIFIER;

		fn create_inherent(inherent_data: &InherentData) -> Option<Self::Call> {
			let data = inherent_data
				.get_data::<MessagingInherentData>(&INHERENT_IDENTIFIER)
				.ok()
				.flatten()?;
			if data.is_empty() {
				return None;
			}

			let us = T::SelfParaId::get();
			let (other_data, other_overhead) = Self::other_inherent_bytes(inherent_data);
			let mut weight_left = InherentBudget::<T>::get()?;
			// Large author-side inputs can exceed the fixed reserve, even before framing.
			let excess = other_data.saturating_sub(T::OtherInherentsWeight::get().proof_size());
			weight_left = weight_left.saturating_sub(Weight::from_parts(0, excess));
			let length_limit = u64::from(
				T::BlockLength::get()
					.max
					.get(DispatchClass::Mandatory)
					.saturating_sub(frame_system::Pallet::<T>::block_size()),
			)
			.saturating_sub(other_data)
			.saturating_sub(other_overhead);
			let mut trim = InherentTrim {
				bundle: BundleBudget::load::<T>(),
				weight_left,
				length_limit,
				entry_bytes: 0,
				tally: EnactTally::default(),
			};
			let number = frame_system::Pallet::<T>::block_number().saturated_into::<u64>();
			let mut filtered = MessagingInherentData::default();
			let mut deferred = Vec::new();

			// Give ACKs first use of half the stream slots and half the bundle's free source slots.
			let register_slots = T::MaxTouchedStreams::get() / 2;
			let used_sources = trim.bundle.sources.len();
			let first_pass_sources =
				used_sources + (MAX_COMMITMENT_ENTRIES as usize - used_sources) / 2;
			for (id, read) in rotated_items(data.registers, number) {
				if trim.bundle.touched >= register_slots ||
					(trim.bundle.sources.len() >= first_pass_sources &&
						!trim.bundle.sources.contains(&id.recipient))
				{
					deferred.push((id, read));
				} else if trim.take_register::<T>(us, id, &read) {
					filtered.registers.insert(id, read);
				}
			}
			for (id, payloads) in rotated_items(data.channels, number) {
				if let Some(prefix) = trim.channel_prefix::<T>(us, id, &payloads) {
					filtered.channels.insert(id, prefix);
				}
			}
			for (id, read) in deferred {
				if trim.bundle.touched >= T::MaxTouchedStreams::get() {
					break;
				}
				if trim.take_register::<T>(us, id, &read) {
					filtered.registers.insert(id, read);
				}
			}
			if filtered.is_empty() {
				None
			} else {
				Some(Call::enact_messages { data: filtered })
			}
		}

		fn is_inherent(call: &Self::Call) -> bool {
			matches!(call, Call::enact_messages { .. })
		}
	}
}

impl<T: Config> PreInherents for Pallet<T> {
	fn pre_inherents() {
		use frame_support::migrations::MultiStepMigrator;
		let weights = T::BlockWeights::get();
		let mut available = weights
			.max_block
			.saturating_sub(frame_system::Pallet::<T>::block_weight().total())
			.saturating_sub(T::OtherInherentsWeight::get())
			.saturating_sub(
				weights.get(frame_support::dispatch::DispatchClass::Mandatory).base_extrinsic,
			);
		if T::MultiBlockMigrator::ongoing() {
			available = available.saturating_sub(T::MigrationServiceWeight::get());
		}
		InherentBudget::<T>::put(available);
	}
}

fn bare_extrinsic_len(data_len: u64) -> u64 {
	let body = data_len + 3;
	body + Compact(body).encoded_size() as u64
}

struct InherentTrim {
	bundle: BundleBudget,
	tally: EnactTally,
	entry_bytes: u64,
	weight_left: Weight,
	length_limit: u64,
}

impl InherentTrim {
	fn fits<T: Config>(&self, tally: &EnactTally, proof: u64, entry: u64) -> bool {
		let len = tally.bare_extrinsic_len(self.entry_bytes + entry);
		let proof = self.bundle.reserved.saturating_add(proof).saturating_add(len);
		tally.weight::<T>().saturating_add_proof_size(proof).all_lte(self.weight_left) &&
			len <= self.length_limit
	}

	fn take_register<T: Config>(
		&mut self,
		us: ParaId,
		channel_id: OutChannelId,
		lossy: &LossyRead,
	) -> bool {
		let stream = channel_id.peer_ack_stream(us);
		// Read a register once per bundle: the node may lack the advance proof for a second read.
		if self.bundle.streams.contains(&stream) {
			return false;
		}
		let Ok(AdmittedRegisterRead { skip, .. }) =
			Pallet::<T>::admit_register_read(channel_id, lossy)
		else {
			return false;
		};
		let Ok(bytes) = Pallet::<T>::lift_reservation(&self.bundle, stream, skip) else {
			return false;
		};
		let entry = (channel_id, lossy).encoded_size() as u64;
		let item = EnactTally { registers: self.tally.registers.saturating_add(1), ..self.tally };
		if !self.fits::<T>(&item, bytes, entry) {
			return false;
		}
		self.entry_bytes += entry;
		self.tally = item;
		self.bundle.record(stream, bytes);
		true
	}

	fn channel_prefix<T: Config>(
		&mut self,
		us: ParaId,
		channel_id: InChannelId,
		payloads: &[Payload],
	) -> Option<Vec<Payload>> {
		let mut admitted = Pallet::<T>::admit_channel_item(channel_id, payloads)?;
		let stream = channel_id.sender_data_stream(us);
		let bytes = Pallet::<T>::lift_reservation(&self.bundle, stream, None).ok()?;
		// Any prefix of an admitted prefix is admitted, so trimming to the budget is safe.
		let mut key_and_payloads = channel_id.encoded_size() as u64;
		let mut item = EnactTally { channels: self.tally.channels.saturating_add(1), ..self.tally };
		let mut keep = 0;
		for payload in &admitted.payloads {
			let next = key_and_payloads + payload.encoded_size() as u64;
			let entry = next + Compact(keep as u32 + 1).encoded_size() as u64;
			let mut next_item = item;
			next_item.add_payload::<T>(payload);
			if !self.fits::<T>(&next_item, bytes, entry) {
				break;
			}
			key_and_payloads = next;
			item = next_item;
			keep += 1;
		}
		if keep == 0 {
			return None;
		}
		admitted.payloads.truncate(keep);
		self.entry_bytes += key_and_payloads + Compact(keep as u32).encoded_size() as u64;
		self.tally = item;
		self.bundle.record(stream, bytes);
		Some(admitted.payloads)
	}
}

/// Scramble the starting key so runtime trimming does not rotate in step with the node's offers.
fn rotated_items<K, V>(items: BTreeMap<K, V>, number: u64) -> Vec<(K, V)> {
	let mut items: Vec<_> = items.into_iter().collect();
	if !items.is_empty() {
		let mixed = number.wrapping_mul(0x9E37_79B9_7F4A_7C15);
		let start = ((mixed ^ (mixed >> 29)) % items.len() as u64) as usize;
		items.rotate_left(start);
	}
	items
}

/// The commit benchmarks share a fixed cost, so charge their largest intercept once.
fn commit_weight<T: Config>(sends: u32, publishes: u32) -> Weight {
	let send_base = T::WeightInfo::commit_sends(0);
	let update_base = T::WeightInfo::commit_publishes(0);
	let retire_base = T::WeightInfo::commit_retires(0);
	let base = send_base.max(update_base).max(retire_base);
	let sends = T::WeightInfo::commit_sends(sends).saturating_sub(send_base);
	let updates = T::WeightInfo::commit_publishes(publishes).saturating_sub(update_base);
	let retires = T::WeightInfo::commit_retires(publishes).saturating_sub(retire_base);
	base.saturating_add(sends).saturating_add(updates.max(retires))
}

/// Weight of one `enact_messages`, with the end-of-block work it causes: one register publish per
/// channel item and at most one send per register read.
fn enact_weight<T: Config>(data: &MessagingInherentData) -> Weight {
	let mut tally = EnactTally {
		channels: data.channels.len() as u32,
		registers: data.registers.len() as u32,
		..Default::default()
	};
	for payload in data.channels.values().flatten() {
		tally.add_payload::<T>(payload);
	}
	tally.weight::<T>()
}

/// The mandatory base weight plus the bare extrinsic framing outside the encoded items.
fn inherent_overhead<T: Config>() -> Weight {
	// Length prefixes for the extrinsic and three maps, the version byte and the call indices.
	let framing = 4 * Compact::<u32>::max_encoded_len() + 3;
	T::BlockWeights::get()
		.get(frame_support::dispatch::DispatchClass::Mandatory)
		.base_extrinsic
		.saturating_add_proof_size(framing as u64)
}

/// Maximum encoded size of the items for a given split between channels and registers.
fn max_inherent_item_bytes<T: Config>(channels: u32, registers: u32) -> u64 {
	let channel = <(
		InChannelId,
		BoundedVec<BoundedVec<u8, T::MaxEncodedLeafSize>, T::MaxInboundMessagesPerItem>,
	)>::max_encoded_len();
	// An admitted LossyRead carries a frontier and exactly one encoded register payload.
	let register = Register::max_encoded_len();
	let read = OutChannelId::max_encoded_len() +
		MmrFrontier::max_encoded_len() +
		Compact(1u32).encoded_size() +
		Compact(register as u32).encoded_size() +
		register;
	u64::from(channels)
		.saturating_mul(channel as u64)
		.saturating_add(u64::from(registers) * read as u64)
}

/// The most an `enact_messages` within the caps can weigh, with its extrinsic bytes, which the
/// block length limit bounds too, and its lift reservation.
fn max_inherent_weight<T: Config>() -> Weight {
	let streams = T::MaxTouchedStreams::get();
	let per_item = T::MaxInboundMessagesPerItem::get();
	let length = *<T as frame_system::Config>::BlockLength::get()
		.max
		.get(frame_support::dispatch::DispatchClass::Mandatory);
	let reservation = Compact(MAX_COMMITMENT_ENTRIES).encoded_size() as u64 +
		u64::from(streams) *
			(lift_len() + ParaId::max_encoded_len() + Compact::<u32>::max_encoded_len()) as u64;
	let mut worst = Weight::zero();
	// Registers and channels are charged differently: take the worst split of the streams.
	for registers in 0..=streams {
		let channels = streams - registers;
		let payloads = channels.saturating_mul(per_item);
		let tally = EnactTally {
			channels,
			payloads,
			bytes: payloads.saturating_mul(T::MaxEncodedLeafSize::get()).min(length),
			handler: T::DataHandler::on_data_weight(T::MaxEncodedLeafSize::get())
				.saturating_mul(payloads.into()),
			registers,
		};
		let item_bytes = max_inherent_item_bytes::<T>(channels, registers).min(u64::from(length));
		worst = worst.max(tally.weight::<T>().saturating_add_proof_size(item_bytes));
	}
	worst
		.saturating_add(inherent_overhead::<T>())
		.saturating_add_proof_size(reservation)
}

/// What [`enact_weight`] charges for, so `create_inherent` can grow an inherent payload by payload.
#[derive(Clone, Copy, Default)]
struct EnactTally {
	channels: u32,
	payloads: u32,
	bytes: u32,
	handler: Weight,
	registers: u32,
}

impl EnactTally {
	/// Wire length including the bare version, pallet and call indices.
	fn bare_extrinsic_len(&self, entry_bytes: u64) -> u64 {
		let maps = (Compact(self.channels), Compact(self.registers)).encoded_size() as u64;
		bare_extrinsic_len(entry_bytes + maps)
	}

	fn add_payload<T: Config>(&mut self, payload: &Payload) {
		let len = payload.len() as u32;
		self.payloads = self.payloads.saturating_add(1);
		self.bytes = self.bytes.saturating_add(len);
		self.handler = self.handler.saturating_add(T::DataHandler::on_data_weight(len));
	}

	fn weight<T: Config>(&self) -> Weight {
		let Self { channels, payloads, bytes, handler, registers } = *self;
		// Every benchmark's base holds the inherent's fixed cost, and the payload and byte bases
		// one channel's too: `enact_channels`, or `enact_registers` without channels, charges them
		// once.
		let registers_weight = T::WeightInfo::enact_registers(registers);
		let enact = if channels == 0 {
			registers_weight
		} else {
			// The payload benchmark counts the messages beyond the first of each channel.
			let payloads = T::WeightInfo::enact_payloads(payloads.saturating_sub(channels))
				.saturating_sub(T::WeightInfo::enact_payloads(0));
			let bytes =
				T::WeightInfo::enact_bytes(bytes).saturating_sub(T::WeightInfo::enact_bytes(0));
			T::WeightInfo::enact_channels(channels)
				.saturating_add(payloads)
				.saturating_add(bytes)
				.saturating_add(registers_weight.saturating_sub(T::WeightInfo::enact_registers(0)))
		};
		let footprints = T::QueueFootprint::ready_pages_weight().saturating_mul(channels.into());
		enact
			.saturating_add(handler)
			.saturating_add(footprints)
			.saturating_add(commit_weight::<T>(registers, channels))
	}
}

/// The proof bytes one lift without advances reserves; a bundle has at most 256 blocks, so the
/// `advances` length prefix takes 2 bytes.
fn lift_len() -> usize {
	2 + MmrExtensionProof::max_encoded_len() + StreamProof::max_encoded_len()
}

/// The candidate bundle's touched sources and streams, plus this inherent's touches and the proof
/// bytes it reserved for lifts.
struct BundleBudget {
	touched: u32,
	sources: BTreeSet<ParaId>,
	streams: BTreeSet<(ParaId, StreamId)>,
	reserved: u64,
}

impl BundleBudget {
	fn load<T: Config>() -> Self {
		let streams = BundleStreams::<T>::get().into_inner();
		let sources = streams.iter().map(|(source, _)| *source).collect();
		Self { touched: 0, sources, streams, reserved: 0 }
	}

	fn record(&mut self, stream: (ParaId, StreamId), bytes: u64) {
		self.touched += 1;
		self.sources.insert(stream.0);
		self.streams.insert(stream);
		self.reserved = self.reserved.saturating_add(bytes);
	}
}

/// [`TreeNodes`] with writes buffered until [`Self::flush`], so a failed fold writes nothing and a
/// node on several touched paths is written once.
struct TreeNodeOverlay<T>(BTreeMap<NodeKey, InnerNode>, PhantomData<T>);

impl<T> Default for TreeNodeOverlay<T> {
	fn default() -> Self {
		Self(BTreeMap::new(), PhantomData)
	}
}

impl<T: Config> TreeNodeOverlay<T> {
	fn flush(self) {
		for (key, node) in self.0 {
			TreeNodes::<T>::insert(key, node);
		}
	}
}

impl<T: Config> NodeLookup for TreeNodeOverlay<T> {
	fn get_node(&self, key: &NodeKey) -> Option<InnerNode> {
		self.0.get(key).copied().or_else(|| TreeNodes::<T>::get(key))
	}
}

impl<T: Config> NodeStore for TreeNodeOverlay<T> {
	fn set_node(&mut self, key: NodeKey, node: InnerNode) {
		self.0.insert(key, node);
	}
}

/// Decodes to the length of an inherent's raw data, so other inherents can be sized without
/// knowing their types.
struct EncodedLen(usize);

impl codec::Decode for EncodedLen {
	fn decode<I: codec::Input>(input: &mut I) -> Result<Self, codec::Error> {
		Ok(Self(input.remaining_len()?.unwrap_or(0)))
	}
}

/// Result of evaluating an inbound channel item against admission rules.
struct AdmittedChannelItem {
	/// The frontier before the item: its root and leaf count.
	start: MmrRoot,
	start_leaf_count: u64,
	/// The channel state after the admitted prefix.
	state: InChannelState,
	payloads: Vec<Payload>,
	data_messages: Vec<(MessagePosition, Vec<u8>)>,
}

/// A register read that passed admission.
struct AdmittedRegisterRead {
	/// The read's gap from where the previous read ended, if there was one.
	skip: Option<(u64, u64)>,
	state: OutChannelState,
	sent: u64,
	register: Register,
	read_pos: MessagePosition,
	/// The frontier after the read.
	end: MmrFrontier,
}

impl<T: Config> Pallet<T> {
	/// Start this block's messaging state once: forget the previous block's root and consumption,
	/// and drain its sends. Returns the number drained.
	pub fn roll_over() -> u32 {
		let now = frame_system::Pallet::<T>::block_number();
		if let Some((at, drained)) = RolledOver::<T>::get() {
			if at == now {
				return drained;
			}
		}

		BlockStreamsRoot::<T>::kill();
		ConsumptionOutbox::<T>::kill();

		let is_first =
			CumulusDigestItem::find_block_bundle_info(&frame_system::Pallet::<T>::digest())
				.map_or(true, |info| info.index == 0);
		if is_first {
			BundleStreams::<T>::kill();
		}

		let drained = Self::drain_outbound_messages();
		RolledOver::<T>::put((now, drained));
		drained
	}

	fn drain_outbound_messages() -> u32 {
		SendsThisBlock::<T>::kill();
		let _ = OutboundMessages::<T>::clear(u32::MAX, None);
		let mut drained = 0u32;
		for (stream, hashes) in OutboundLeafHashes::<T>::drain() {
			let mut frontier = OutboundFrontier::<T>::get(stream);
			for hash in hashes {
				frontier.append(hash);
				drained = drained.saturating_add(1);
			}
			OutboundFrontier::<T>::insert(stream, frontier);
		}
		drained
	}

	/// Append an ordinary send and return its position.
	pub(crate) fn append_to_stream(
		stream: StreamId,
		payload: Vec<u8>,
	) -> Result<MessagePosition, Error<T>> {
		Self::roll_over();
		let sends = SendsThisBlock::<T>::get();
		ensure!(sends < T::MaxSendsPerBlock::get(), Error::<T>::TooManySends);
		let position = Self::append_leaf(stream, payload)?;
		SendsThisBlock::<T>::put(sends + 1);
		Ok(position)
	}

	fn append_leaf(stream: StreamId, payload: Vec<u8>) -> Result<MessagePosition, Error<T>> {
		let payload: BoundedVec<u8, T::MaxEncodedLeafSize> =
			payload.try_into().map_err(|_| Error::<T>::MessageTooBig)?;

		ensure!(!BlockStreamsRoot::<T>::exists(), Error::<T>::RootCommitted);
		let hash = leaf_hash_with_version(LEAF_VERSION, &payload);
		let index = OutboundMessages::<T>::decode_len(stream).unwrap_or(0) as u64;
		OutboundMessages::<T>::try_append(stream, payload)
			.map_err(|()| Error::<T>::TooManyMessages)?;
		OutboundLeafHashes::<T>::try_append(stream, hash)
			.map_err(|()| Error::<T>::TooManyMessages)?;

		Ok(MessagePosition(OutboundFrontier::<T>::get(stream).leaf_count() + index))
	}

	/// Fold this block's sends into the [`StreamsRoot`], memoize it, and deposit the digest.
	pub fn commit_streams_root() -> Option<StreamsRoot> {
		Self::roll_over();
		if let Some(committed) = BlockStreamsRoot::<T>::get() {
			return committed;
		}

		Self::publish_pending_registers();

		let mut touched: BTreeMap<StreamId, Hash> = BTreeMap::new();
		for (stream, hashes) in OutboundLeafHashes::<T>::iter() {
			let mut frontier = OutboundFrontier::<T>::get(stream);
			for hash in hashes {
				frontier.append(hash);
			}
			touched.insert(stream, frontier.root().0);
		}
		if touched.is_empty() {
			BlockStreamsRoot::<T>::put(None::<StreamsRoot>);
			return None;
		}

		let root = match Self::fold_into_tree(&touched) {
			Ok(root) => root,
			Err(error) => {
				// Fail closed: a root from a corrupt cache would not commit the real stream roots.
				log::error!(
					target: LOG_TARGET,
					"Block {:?}: streams root not committed: {error:?}",
					frame_system::Pallet::<T>::block_number(),
				);
				BlockStreamsRoot::<T>::put(None::<StreamsRoot>);
				return None;
			},
		};
		BlockStreamsRoot::<T>::put(Some(root));
		frame_system::Pallet::<T>::deposit_log(DigestItem::Consensus(
			SPMS_ENGINE_ID,
			root.encode(),
		));
		log::debug!(
			target: LOG_TARGET,
			"Block {:?}: committed streams root {root:?} over {} touched streams",
			frame_system::Pallet::<T>::block_number(),
			touched.len(),
		);

		Some(root)
	}

	/// Fold the touched streams' roots into the node cache and return the new [`StreamsRoot`].
	/// On error, nothing is written.
	fn fold_into_tree(touched: &BTreeMap<StreamId, Hash>) -> Result<StreamsRoot, TreeError> {
		let mut entry = TreeRoot::<T>::get();
		let mut nodes = TreeNodeOverlay::<T>::default();
		let mut root = None;
		for (stream, stream_root) in touched {
			root = Some(update_tree_leaf(&mut entry, *stream, *stream_root, &mut nodes)?);
		}
		nodes.flush();
		TreeRoot::<T>::set(entry);
		Ok(root.expect("callers pass at least one touched stream; qed"))
	}

	/// This block's committed [`StreamsRoot`], if any.
	pub fn current_streams_root() -> Option<StreamsRoot> {
		BlockStreamsRoot::<T>::get().flatten()
	}

	/// Publish any pending ack registers for channels modified this block.
	fn publish_pending_registers() {
		for channel in PendingRegisterPublishes::<T>::take() {
			if let Some(mut state) =
				InChannels::<T>::get(channel.queue(), channel.num.to_be_bytes())
			{
				let current = Register {
					up_to: MessagePosition(state.frontier.leaf_count()),
					status: state.register_status(),
				};
				if state.published.as_ref() != Some(&current) {
					let stream = channel.ack_stream();
					Self::append_leaf(stream, current.encode())
						.expect("one bounded register per ACK stream before root commitment; qed");
					if state.is_watched() {
						state.published = Some(current);
						InChannels::<T>::insert(channel.queue(), channel.num.to_be_bytes(), &state);
					}
					Self::deposit_event(Event::RegisterPublished {
						channel,
						up_to: current.up_to,
						status: current.status,
					});
				}
				if state.status == InboundStatus::Closed {
					InChannels::<T>::remove(channel.queue(), channel.num.to_be_bytes());
				}
			}
		}
	}

	/// Weight of `send` for `data_len` bytes on `channel`, with the end-of-block work it
	/// causes. Callers charge it before the send: `send` is not a call. The commit folds a stream
	/// once per block, so only the stream's first send of the block pays for the fold.
	pub fn send_weight(channel: OutChannelId, data_len: u32) -> Weight {
		let now = frame_system::Pallet::<T>::block_number();
		// Before this block's roll-over, the stored hashes are the last block's.
		let touched = RolledOver::<T>::get().is_some_and(|(at, _)| at == now) &&
			OutboundLeafHashes::<T>::decode_len(channel.data_stream()).unwrap_or(0) > 0;
		let commit = if touched {
			// One more leaf appended to the stream's frontier, which the drain's slope covers: it
			// makes the same append and reads and writes the frontier too.
			T::WeightInfo::on_initialize(1).saturating_sub(T::WeightInfo::on_initialize(0))
		} else {
			commit_weight::<T>(1, 0)
		};
		T::WeightInfo::send(data_len).saturating_add(commit)
	}

	/// Whether `send` would accept `data_len` bytes on `channel` now: the block is
	/// initialized and its root not committed, the encoded `Data` leaf fits
	/// [`Config::MaxEncodedLeafSize`] and the lane's `max_message_size`, the channel is open with
	/// credit left, and the stream and the block have room. No side effects: before this block's
	/// [`Self::roll_over`], the stored root and sends are the last block's, so it reads them as
	/// the roll-over would leave them.
	pub fn can_send(channel: OutChannelId, data_len: usize) -> Result<(), Error<T>> {
		ensure!(frame_system::Pallet::<T>::execution_phase().is_some(), Error::<T>::NotInitialized);
		let now = frame_system::Pallet::<T>::block_number();
		let rolled_over = RolledOver::<T>::get().is_some_and(|(at, _)| at == now);
		ensure!(!rolled_over || !BlockStreamsRoot::<T>::exists(), Error::<T>::RootCommitted);

		Self::can_send_next_block(channel, data_len)?;
		if rolled_over {
			let queued = OutboundMessages::<T>::decode_len(channel.data_stream()).unwrap_or(0);
			ensure!(queued < T::MaxMessagesPerBlock::get() as usize, Error::<T>::TooManyMessages);
			ensure!(
				SendsThisBlock::<T>::get() < T::MaxSendsPerBlock::get(),
				Error::<T>::TooManySends
			);
		}
		Ok(())
	}

	/// Check only the encoded size, open lane and remaining credit for a send in the next block.
	fn can_send_next_block(channel: OutChannelId, data_len: usize) -> Result<(), Error<T>> {
		// The `Data` leaf is a variant byte, the compact length and the bytes.
		let len = u32::try_from(data_len).map_err(|_| Error::<T>::MessageTooBig)?;
		let leaf_len = (data_len as u64)
			.saturating_add(1)
			.saturating_add(Compact(len).encoded_size() as u64);
		ensure!(leaf_len <= u64::from(T::MaxEncodedLeafSize::get()), Error::<T>::MessageTooBig);

		let state = OutChannels::<T>::get(channel).ok_or(Error::<T>::NotOpen)?;
		let max_size = state.send_size_limit().ok_or(Error::<T>::NotOpen)?;
		ensure!(leaf_len <= u64::from(max_size), Error::<T>::MessageTooBig);

		let sent = Self::sent_count(channel.data_stream());
		let up_to = state.register.map(|r| r.register.up_to.0).unwrap_or(0);
		ensure!(sent.saturating_sub(up_to) < T::MaxInFlight::get() as u64, Error::<T>::NoCredit);

		Ok(())
	}

	/// Send `data` on an outbound channel.
	pub(crate) fn send(channel: OutChannelId, data: Vec<u8>) -> Result<MessagePosition, Error<T>> {
		Self::can_send(channel, data.len())?;
		Self::append_to_stream(channel.data_stream(), ChannelMessage::Data(data).encode())
	}

	/// Append `Close` to an outbound lane that is still open from our side and mark it closed.
	fn close_outbound(channel: OutChannelId, mut state: OutChannelState) -> Result<(), Error<T>> {
		state.want_open = false;
		Self::append_to_stream(channel.data_stream(), ChannelMessage::Close.encode())?;
		OutChannels::<T>::insert(channel, state);
		Self::deposit_event(Event::ChannelClosed { channel });
		Ok(())
	}

	pub fn outbound_xcm_lane(peer: ParaId) -> OutChannelId {
		OutChannelId {
			recipient: peer,
			domain: XCM_CHANNEL_DOMAIN,
			num: LastOutboundLane::<T>::get((peer, XCM_CHANNEL_DOMAIN)).unwrap_or_default(),
		}
	}

	/// Checks the stream and source caps for touching `stream`, and returns the proof bytes the
	/// candidate attaches for it after the block is built. `skip` is a lossy read's gap from where
	/// the previous read ended. It costs bytes only when the bundle already read the stream, which
	/// only a block authored elsewhere does: `create_inherent` reads a register once per bundle.
	fn lift_reservation(
		budget: &BundleBudget,
		stream: (ParaId, StreamId),
		skip: Option<(u64, u64)>,
	) -> Result<u64, Error<T>> {
		ensure!(budget.touched < T::MaxTouchedStreams::get(), Error::<T>::TooManyStreams);
		ensure!(
			budget.streams.contains(&stream) ||
				budget.streams.len() < T::MaxBundleStreams::get() as usize,
			Error::<T>::TooManyStreams
		);
		let new_source = !budget.sources.contains(&stream.0);
		ensure!(
			!new_source || budget.sources.len() < MAX_COMMITMENT_ENTRIES as usize,
			Error::<T>::MaxCommitmentEntriesExceeded
		);

		let mut bytes = 0usize;
		if budget.sources.is_empty() {
			bytes += Compact(MAX_COMMITMENT_ENTRIES).encoded_size();
		}
		if new_source {
			bytes += ParaId::max_encoded_len() + Compact::<u32>::max_encoded_len();
		}
		if !budget.streams.contains(&stream) {
			bytes += lift_len();
		} else if let Some((n1, n2)) = skip {
			bytes += MmrExtensionProof::encoded_len_for(n1, n2)
				.unwrap_or_else(MmrExtensionProof::max_encoded_len);
		}
		Ok(bytes as u64)
	}

	fn other_inherent_bytes(inherent_data: &InherentData) -> (u64, u64) {
		use cumulus_primitives_parachain_inherent as para;

		// Allow for the extrinsic wrapper and collection prefixes beyond the raw input.
		const FRAMING_ALLOWANCE: u64 = 32;
		// Parachain-system can flatten HRMP senders and replace even a tiny message with a hash.
		const BYTES_PER_INBOUND_MESSAGE: u64 = 40;
		let validation = inherent_data
			.get_data::<para::ParachainInherentData>(&para::INHERENT_IDENTIFIER)
			.ok()
			.flatten()
			.or_else(|| {
				inherent_data
					.get_data::<para::v0::ParachainInherentData>(
						&para::PARACHAIN_INHERENT_IDENTIFIER_V0,
					)
					.ok()
					.flatten()
					.map(Into::into)
			});
		let message_overhead = validation.map_or(0, |data| {
			let messages = data.downward_messages.len() +
				data.horizontal_messages.values().map(Vec::len).sum::<usize>();
			messages as u64 * BYTES_PER_INBOUND_MESSAGE
		});
		inherent_data
			.identifiers()
			.filter(|id| **id != INHERENT_IDENTIFIER)
			.filter_map(|id| inherent_data.get_data::<EncodedLen>(id).ok().flatten())
			.fold((0u64, message_overhead), |(data, overhead), len| {
				(data.saturating_add(len.0 as u64), overhead.saturating_add(FRAMING_ALLOWANCE))
			})
	}

	/// Admit a prefix of payloads for an inbound channel.
	///
	/// Shared between `create_inherent` (which cuts before the first non-admitted payload)
	/// and `consume_channel_item` / dispatch (which requires the admitted prefix to be the
	/// whole item).
	fn admit_channel_item(
		channel_id: InChannelId,
		payloads: &[Payload],
	) -> Option<AdmittedChannelItem> {
		let queue = channel_id.queue();
		let num = channel_id.num.to_be_bytes();
		if InChannels::<T>::iter_key_prefix(queue).next()? != num {
			return None;
		}
		let mut state = InChannels::<T>::get(queue, num)?;
		let ready_pages = T::QueueFootprint::ready_pages(&queue);
		if !state.is_watched() || ready_pages >= T::MaxQueueFootprint::get() {
			return None;
		}
		// One message adds at most one page.
		let data_room = (T::MaxQueueFootprint::get() - ready_pages) as usize;
		let start = state.frontier.root();
		let start_leaf_count = state.frontier.leaf_count();
		let max_item_msgs = T::MaxInboundMessagesPerItem::get() as usize;

		let mut admitted_payloads = Vec::new();
		let mut data_messages = Vec::new();

		for payload in payloads.iter().take(max_item_msgs) {
			if payload.len() > T::MaxEncodedLeafSize::get() as usize {
				break;
			}
			let Ok(msg) = ChannelMessage::decode_all(&mut &payload[..]) else {
				break;
			};

			let pending_data = match msg {
				ChannelMessage::Data(data) => {
					if payload.len() > state.max_message_size as usize ||
						data_messages.len() >= data_room
					{
						break;
					}
					Some(data)
				},
				ChannelMessage::Close => {
					state.status = InboundStatus::Closed;
					None
				},
			};

			let pos = MessagePosition(state.frontier.leaf_count());
			if state
				.frontier
				.try_append(leaf_hash_with_version(LEAF_VERSION, payload))
				.is_err()
			{
				break;
			}

			if let Some(data) = pending_data {
				data_messages.push((pos, data));
			}
			admitted_payloads.push(payload.clone());

			if state.status == InboundStatus::Closed {
				// A close is the final leaf on this lane.
				break;
			}
		}

		Some(AdmittedChannelItem {
			start,
			start_leaf_count,
			state,
			payloads: admitted_payloads,
			data_messages,
		})
	}

	fn sent_count(stream: StreamId) -> u64 {
		OutboundFrontier::<T>::get(stream).leaf_count() +
			OutboundMessages::<T>::decode_len(stream).unwrap_or(0) as u64
	}

	/// Validate a register read for admission.
	fn admit_register_read(
		channel_id: OutChannelId,
		lossy: &LossyRead,
	) -> Result<AdmittedRegisterRead, Error<T>> {
		let Some(state) = OutChannels::<T>::get(channel_id) else {
			return Err(Error::<T>::UnknownChannel);
		};
		let cursor = state.register_cursor().ok_or(Error::<T>::NotAdmitted)?;
		let [payload] = lossy.payloads.as_slice() else {
			return Err(Error::<T>::BadRegister);
		};
		let register =
			Register::decode_all(&mut &payload[..]).map_err(|_| Error::<T>::BadRegister)?;

		let mut frontier = lossy.frontier.clone();
		let read_pos = MessagePosition(frontier.leaf_count());
		frontier
			.try_append(leaf_hash_with_version(LEAF_VERSION, payload))
			.map_err(|_| Error::<T>::BadFrontier)?;

		ensure!(read_pos >= cursor, Error::<T>::NotAdmitted);
		let sent = Self::sent_count(channel_id.data_stream());
		// A final register retires the lane even if either peer lost state and the
		// watermark falls outside the sender's history.
		if register.status != RegisterStatus::Closed {
			let prev_up_to = state.register.map(|r| r.register.up_to).unwrap_or_default();
			ensure!(register.up_to >= prev_up_to, Error::<T>::NotAdmitted);
			ensure!(register.up_to.0 <= sent, Error::<T>::NotAdmitted);
		}

		if let (Some(previous), RegisterStatus::Open { max_message_size }) =
			(state.register, register.status)
		{
			match previous.register.status {
				RegisterStatus::Open { max_message_size: prev } if max_message_size >= prev => {},
				_ => return Err(Error::<T>::BadRegister),
			}
		}
		let skip = state.register.map(|r| (r.position.0 + 1, read_pos.0));
		Ok(AdmittedRegisterRead { skip, state, sent, register, read_pos, end: frontier })
	}

	/// Consume an inbound channel item in `enact_messages`.
	fn consume_channel_item(
		channel_id: InChannelId,
		payloads: Vec<Payload>,
	) -> Result<(), Error<T>> {
		let admitted =
			Self::admit_channel_item(channel_id, &payloads).ok_or(Error::<T>::NotAdmitted)?;
		ensure!(admitted.payloads.len() == payloads.len(), Error::<T>::NotAdmitted);

		let foreign_stream = channel_id.sender_data_stream(T::SelfParaId::get());

		for (pos, data) in admitted.data_messages {
			T::DataHandler::on_data(channel_id.sender, foreign_stream.1, pos, data);
		}

		let start_pos = MessagePosition(admitted.start_leaf_count);
		for idx in 0..admitted.payloads.len() {
			Self::deposit_event(Event::MessageConsumed {
				source: channel_id.sender,
				stream: foreign_stream.1,
				position: MessagePosition(start_pos.0 + idx as u64),
			});
		}

		InChannels::<T>::insert(channel_id.queue(), channel_id.num.to_be_bytes(), &admitted.state);
		ConsumptionOutbox::<T>::append((
			channel_id.sender,
			foreign_stream.1,
			Interval { start: admitted.start, end: admitted.state.frontier },
		));
		PendingRegisterPublishes::<T>::mutate(|set| set.insert(channel_id));
		Ok(())
	}

	/// Consume a register read item in `enact_messages`. Returns the read's gap
	/// ([`AdmittedRegisterRead::skip`]).
	fn consume_register_item(
		channel_id: OutChannelId,
		lossy: LossyRead,
	) -> Result<Option<(u64, u64)>, Error<T>> {
		let AdmittedRegisterRead { skip, mut state, sent, register, read_pos, end } =
			Self::admit_register_read(channel_id, &lossy)?;
		let start = lossy.frontier.root();
		let previous = state.register.map(|r| r.register.up_to).unwrap_or_default();
		xcm_transport::lower_fee_on_ack::<T>(channel_id, previous, register.up_to, sent);

		if register.status == RegisterStatus::Closed {
			OutChannels::<T>::remove(channel_id);
			Self::deposit_event(Event::OutboundChannelRetired {
				channel: channel_id,
				reported_up_to: register.up_to,
				sent: MessagePosition(sent),
			});
		} else {
			if register.status == RegisterStatus::Closing && state.want_open {
				Self::append_leaf(channel_id.data_stream(), ChannelMessage::Close.encode())?;
				state.want_open = false;
			}
			state.register = Some(AppliedRegister { position: read_pos, register });
			OutChannels::<T>::insert(channel_id, state);
		}
		let foreign_ack = channel_id.peer_ack_stream(T::SelfParaId::get());
		ConsumptionOutbox::<T>::append((foreign_ack.0, foreign_ack.1, Interval { start, end }));
		Ok(skip)
	}

	/// This block's outbound sends per stream, in [`StreamId`] order.
	pub fn outbound_messages() -> Vec<(StreamId, Vec<Vec<u8>>)> {
		let mut messages: Vec<(StreamId, Vec<Vec<u8>>)> = OutboundMessages::<T>::iter()
			.map(|(stream, payloads)| {
				(stream, payloads.into_iter().map(BoundedVec::into_inner).collect())
			})
			.collect();
		messages.sort_by_key(|(stream, _)| *stream);
		messages
	}

	/// Every outbound stream's frontier after this block's sends, in [`StreamId`] order. A stream
	/// first sent in this block has no [`OutboundFrontier`] entry until the next roll-over.
	pub fn outbound_frontiers() -> Vec<(StreamId, MmrFrontier)> {
		let mut frontiers: BTreeMap<StreamId, MmrFrontier> =
			OutboundFrontier::<T>::iter().collect();
		for (stream, hashes) in OutboundLeafHashes::<T>::iter() {
			let frontier = frontiers.entry(stream).or_default();
			for hash in hashes {
				frontier.append(hash);
			}
		}
		frontiers.into_iter().collect()
	}

	/// Last applied ACK for each outbound lane.
	pub fn outbound_up_to() -> BTreeMap<OutChannelId, MessagePosition> {
		OutChannels::<T>::iter()
			.map(|(lane, state)| {
				(lane, state.register.map(|r| r.register.up_to).unwrap_or_default())
			})
			.collect()
	}

	/// The inbound streams and registers the node should fetch.
	pub fn consumed_streams() -> ConsumedStreams {
		let mut consumed = ConsumedStreams::default();
		let mut previous = None;
		for (queue, num, state) in InChannels::<T>::iter() {
			if previous.replace(queue) == Some(queue) {
				continue;
			}
			if state.is_watched() &&
				T::QueueFootprint::ready_pages(&queue) < T::MaxQueueFootprint::get()
			{
				let channel = InChannelId {
					sender: queue.sender,
					domain: queue.domain,
					num: u16::from_be_bytes(num),
				};
				consumed.channels.insert(channel, state.frontier);
			}
		}
		for (channel, state) in OutChannels::<T>::iter() {
			if let Some(cursor) = state.register_cursor() {
				consumed.registers.insert(channel, cursor);
			}
		}
		consumed
	}

	/// This block's consumption record.
	pub fn consumption_record() -> ConsumptionRecord {
		let outbox = ConsumptionOutbox::<T>::get();
		let mut record = ConsumptionRecord::default();
		for (source, stream, interval) in outbox {
			record.entries.entry(source).or_default().push((stream, interval));
		}
		// No dedup: a duplicate must reach requires synthesis and fail there.
		for streams in record.entries.values_mut() {
			streams.sort_by_key(|(stream, _)| *stream);
		}
		record
	}
}

impl<T: Config> ProvideConsumptionRecord for Pallet<T> {
	const ENABLED: bool = true;

	fn consumption_record() -> ConsumptionRecord {
		Self::consumption_record()
	}
}
