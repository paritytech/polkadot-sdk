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

//! Benchmarks for the spec-messaging pallet. Each one sets up its worst case: the widest frontiers,
//! one stream per send, and commitment-tree paths 64 (`KEY_BITS`) nodes deep.

use super::*;
use alloc::vec;
use cumulus_primitives_spec_messaging::{
	streams_root::gen_stream_proof_from_nodes, StreamsTree, STREAM_ID_LEN,
};
use frame_benchmarking::v2::*;
use frame_support::traits::{EnsureOrigin, Hooks};
use frame_system::RawOrigin;

/// A sibling distinct from this chain, by index.
fn sibling<T: Config>(index: u32) -> ParaId {
	ParaId::from(u32::from(T::SelfParaId::get()).saturating_add(1).saturating_add(index))
}

/// The most peaks a frontier can hold and still take one item's payloads; appending a leaf merges
/// them all.
fn wide_frontier(peak: Hash) -> MmrFrontier {
	const LEAVES: u64 = (1 << 47) - 1;
	MmrFrontier::from_parts(vec![peak; LEAVES.count_ones() as usize], LEAVES)
		.expect("one peak per set bit, below the leaf cap; qed")
}

/// Distinct values keep the storage proof from sharing one frontier across streams.
fn set_outbound_frontier<T: Config>(stream: StreamId) {
	let peak = sp_io::hashing::blake2_256(&stream.to_bytes()).into();
	OutboundFrontier::<T>::insert(stream, wide_frontier(peak));
}

/// The block's roll-over has run, as `on_initialize` does before anything else touches the block.
fn mark_rolled_over<T: Config>() {
	let now = frame_system::Pallet::<T>::block_number().max(1u32.into());
	frame_system::Pallet::<T>::set_block_number(now);
	RolledOver::<T>::put((now, 0));
}

/// Fills the bundle's touched streams to the bound, leaving `room` for the benchmark's own. The
/// fillers are unrelated keys, so the benchmarked streams are still first touches.
fn fill_bundle_streams<T: Config>(room: u32) {
	Pallet::<T>::pre_inherents();
	let filler = ParaId::from(u32::MAX);
	let streams: BTreeSet<_> = (0..T::MaxBundleStreams::get().saturating_sub(room))
		.map(|i| (filler, deep_stream(i)))
		.collect();
	BundleStreams::<T>::put(BoundedBTreeSet::try_from(streams).expect("within the bound; qed"));
}

fn assert_bundle_full<T: Config>() {
	assert_eq!(BundleStreams::<T>::get().len() as u32, T::MaxBundleStreams::get());
}

/// Spread recipients over the high bits so the benchmarked streams share few tree nodes.
fn deep_stream(index: u32) -> StreamId {
	StreamId::Channel { recipient: index.reverse_bits().into(), domain: 0, num: 0 }
}

/// The valid keys one bit away from `stream`, skipping the bits in `skip`. Each splits `stream`'s
/// path at its own bit.
fn neighbours(stream: StreamId, skip: &[u8]) -> Vec<StreamId> {
	(0..STREAM_ID_LEN * 8)
		.rev()
		.filter(|bit| !skip.contains(&(*bit as u8)))
		.filter_map(|bit| {
			let mut other = stream.to_bytes();
			other[bit / 8] ^= 0x80 >> (bit % 8);
			StreamId::from_bytes(other).ok()
		})
		.collect()
}

/// Give every benchmarked stream a neighbour at each bit where valid keys can differ.
fn build_deep_tree<T: Config>(streams: &[StreamId]) {
	// Channel and Ack share the first seven bits of the kind byte.
	let depth = STREAM_ID_LEN as u32 * 8 - 7;
	let shape = StreamsTree::from_entries(&streams.iter().map(|s| (*s, Hash::zero())).collect());
	let mut touched = BTreeMap::new();
	for stream in streams {
		touched.insert(*stream, Hash::repeat_byte(2));
		let (_, proof) = shape.gen_stream_proof(*stream).expect("the stream is in the shape; qed");
		let shared: Vec<u8> = proof.steps.iter().map(|step| step.split_bit).collect();
		for other in neighbours(*stream, &shared) {
			touched.insert(other, Hash::repeat_byte(3));
		}
	}
	if !touched.is_empty() {
		Pallet::<T>::fold_into_tree(&touched).expect("an empty cache folds; qed");
		assert_eq!(longest_path::<T>(touched.keys()), depth);
	}
}

/// The most proof steps among `streams` in the node cache.
fn longest_path<'a, T: Config>(streams: impl Iterator<Item = &'a StreamId>) -> u32 {
	let (entry, nodes) = (TreeRoot::<T>::get(), TreeNodeOverlay::<T>::default());
	streams
		.filter_map(|stream| gen_stream_proof_from_nodes(&entry, *stream, &nodes))
		.map(|(_, proof)| proof.steps.len() as u32)
		.max()
		.unwrap_or(0)
}

/// Queue one send on `stream` directly: payload, leaf hash and the block's send count.
fn queue_send<T: Config>(stream: StreamId) {
	let payload: BoundedVec<u8, T::MaxEncodedLeafSize> =
		vec![0u8].try_into().expect("1 byte fits; qed");
	let hash = leaf_hash_with_version(LEAF_VERSION, &payload);
	OutboundMessages::<T>::set(stream, vec![payload].try_into().expect("one message fits; qed"));
	OutboundLeafHashes::<T>::set(stream, vec![hash].try_into().expect("one hash fits; qed"));
	SendsThisBlock::<T>::mutate(|sends| *sends = sends.saturating_add(1));
}

/// An inbound channel that is open and consuming, with a wide frontier.
fn open_inbound<T: Config>(channel: InChannelId) {
	let peak = sp_io::hashing::blake2_256(&channel.ack_stream().to_bytes()).into();
	InChannels::<T>::insert(
		channel.queue(),
		channel.num.to_be_bytes(),
		InChannelState {
			frontier: wide_frontier(peak),
			status: InboundStatus::Open,
			max_message_size: T::MaxEncodedLeafSize::get(),
		},
	);
}

impl<T: Config> polkadot_runtime_parachains::EnsureForParachain for Pallet<T> {
	fn ensure(para: ParaId) {
		if frame_system::Pallet::<T>::execution_phase().is_none() {
			frame_system::Pallet::<T>::note_finished_initialize();
		}
		mark_rolled_over::<T>();
		open_outbound::<T>(Pallet::<T>::outbound_xcm_lane(para));
	}
}

fn open_outbound<T: Config>(channel: OutChannelId) {
	LastOutboundLane::<T>::insert((channel.recipient, channel.domain), channel.num);
	OutChannels::<T>::insert(
		channel,
		OutChannelState {
			want_open: true,
			register: Some(AppliedRegister {
				position: MessagePosition(0),
				register: Register {
					up_to: MessagePosition(0),
					status: RegisterStatus::Open { max_message_size: T::MaxEncodedLeafSize::get() },
				},
			}),
		},
	);
}

fn pending_registers<T: Config>(p: u32, status: InboundStatus) -> Vec<InChannelId> {
	let channels: Vec<_> = (0..p)
		.map(|i| InChannelId { sender: sibling::<T>(i.reverse_bits() >> 8), domain: 0, num: 0 })
		.collect();
	let acks: Vec<_> = channels.iter().map(InChannelId::ack_stream).collect();
	build_deep_tree::<T>(&acks);
	for channel in &channels {
		open_inbound::<T>(*channel);
		InChannels::<T>::mutate(channel.queue(), channel.num.to_be_bytes(), |state| {
			state.as_mut().expect("lane was opened; qed").status = status;
		});
		set_outbound_frontier::<T>(channel.ack_stream());
		PendingRegisterPublishes::<T>::mutate(|set| set.insert(*channel));
	}
	mark_rolled_over::<T>();
	channels
}

#[benchmarks]
mod benchmarks {
	use super::*;

	/// Worst case: the predecessor lane is still open from our side, so opening its successor
	/// appends `Close` to the predecessor's stream.
	#[benchmark]
	fn open_channel() -> Result<(), BenchmarkError> {
		let origin = T::OpenChannelOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let prior = OutChannelId { recipient: sibling::<T>(0), domain: 0, num: 0 };
		let channel = OutChannelId { num: 1, ..prior };
		open_outbound::<T>(prior);
		set_outbound_frontier::<T>(prior.data_stream());
		mark_rolled_over::<T>();

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, channel.recipient, channel.domain, channel.num);

		assert!(!OutChannels::<T>::get(prior).expect("prior lane remains; qed").want_open);
		assert_eq!(OutboundLeafHashes::<T>::get(prior.data_stream()).len(), 1);
		assert!(OutChannels::<T>::get(channel).expect("successor opened; qed").want_open);
		Ok(())
	}

	/// The XCM channel to the peer is open, so the flag is set.
	#[benchmark]
	fn set_hrmp_closing() -> Result<(), BenchmarkError> {
		let origin = T::ChannelManagementOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let peer = sibling::<T>(0);
		open_outbound::<T>(Pallet::<T>::outbound_xcm_lane(peer));

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, peer);

		assert!(HrmpClosing::<T>::contains_key(peer));
		Ok(())
	}

	/// The flag is set, so the call removes an entry.
	#[benchmark]
	fn clear_hrmp_closing() -> Result<(), BenchmarkError> {
		let origin = T::ChannelManagementOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let peer = sibling::<T>(0);
		HrmpClosing::<T>::insert(peer, ());

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, peer);

		assert!(!HrmpClosing::<T>::contains_key(peer));
		Ok(())
	}

	/// The flag is not set yet, so the call inserts an entry.
	#[benchmark]
	fn pause_inbound_channel() -> Result<(), BenchmarkError> {
		let origin = T::ChannelManagementOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let channel = InChannelId { sender: sibling::<T>(0), domain: 0, num: 0 };

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, channel.sender, channel.domain);

		assert!(PausedInbound::<T>::contains_key(channel.queue()));
		Ok(())
	}

	/// The flag is set, so the call removes an entry.
	#[benchmark]
	fn resume_inbound_channel() -> Result<(), BenchmarkError> {
		let origin = T::ChannelManagementOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let channel = InChannelId { sender: sibling::<T>(0), domain: 0, num: 0 };
		PausedInbound::<T>::insert(channel.queue(), ());

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, channel.sender, channel.domain);

		assert!(!PausedInbound::<T>::contains_key(channel.queue()));
		Ok(())
	}

	#[benchmark]
	fn accept_open_channel() -> Result<(), BenchmarkError> {
		let origin = T::AcceptChannelOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let channel = InChannelId { sender: sibling::<T>(0), domain: 0, num: 0 };
		LastInboundLane::<T>::insert((channel.sender, channel.domain), channel.num);
		open_inbound::<T>(channel);
		let channel = InChannelId { num: 1, ..channel };

		#[extrinsic_call]
		_(
			origin as T::RuntimeOrigin,
			channel.sender,
			channel.domain,
			channel.num,
			T::MaxEncodedLeafSize::get(),
		);

		assert!(matches!(
			InChannels::<T>::get(channel.queue(), channel.num.to_be_bytes()).map(|s| s.status),
			Some(InboundStatus::Open)
		));
		Ok(())
	}

	/// Raising an open inbound lane's `max_message_size` queues a register publish.
	#[benchmark]
	fn raise_max_message_size() -> Result<(), BenchmarkError> {
		let origin = T::AcceptChannelOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let channel = InChannelId { sender: sibling::<T>(0), domain: 0, num: 0 };
		open_inbound::<T>(channel);
		let raised = T::MaxEncodedLeafSize::get();
		InChannels::<T>::mutate(channel.queue(), channel.num.to_be_bytes(), |state| {
			if let Some(state) = state {
				state.max_message_size = raised.saturating_sub(1);
			}
		});

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, channel.sender, channel.domain, channel.num, raised);

		assert_eq!(
			InChannels::<T>::get(channel.queue(), channel.num.to_be_bytes())
				.map(|s| s.max_message_size),
			Some(raised)
		);
		Ok(())
	}

	/// Closing an outbound lane appends its final leaf.
	#[benchmark]
	fn close_channel() -> Result<(), BenchmarkError> {
		let origin = T::OpenChannelOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let channel = OutChannelId { recipient: sibling::<T>(0), domain: 0, num: 0 };
		open_outbound::<T>(channel);
		set_outbound_frontier::<T>(channel.data_stream());
		mark_rolled_over::<T>();

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, channel.recipient, channel.domain, channel.num);

		assert_eq!(OutboundLeafHashes::<T>::get(channel.data_stream()).len(), 1);
		Ok(())
	}

	#[benchmark]
	fn force_close() -> Result<(), BenchmarkError> {
		let origin = T::OpenChannelOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let channel = OutChannelId { recipient: sibling::<T>(0), domain: 0, num: 0 };
		open_outbound::<T>(channel);
		let stream = channel.data_stream();
		set_outbound_frontier::<T>(stream);
		queue_send::<T>(stream);
		let sent = MessagePosition(OutboundFrontier::<T>::get(stream).leaf_count() + 1);

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, channel.recipient, channel.domain, channel.num);

		assert!(!OutChannels::<T>::contains_key(channel));
		frame_system::Pallet::<T>::assert_last_event(
			Event::<T>::OutboundChannelForceClosed {
				channel,
				last_observed_up_to: Some(MessagePosition(0)),
				sent,
			}
			.into(),
		);
		Ok(())
	}

	#[benchmark]
	fn close_inbound_channel() -> Result<(), BenchmarkError> {
		let origin = T::AcceptChannelOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let channel = InChannelId { sender: sibling::<T>(0), domain: 0, num: 0 };
		open_inbound::<T>(channel);

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, channel.sender, channel.domain, channel.num);

		assert!(InChannels::<T>::get(channel.queue(), channel.num.to_be_bytes())
			.is_some_and(|s| s.status == InboundStatus::Closing));
		Ok(())
	}

	#[benchmark]
	fn force_close_inbound() -> Result<(), BenchmarkError> {
		let origin = T::AcceptChannelOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let channel = InChannelId { sender: sibling::<T>(0), domain: 0, num: 0 };
		open_inbound::<T>(channel);
		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, channel.sender, channel.domain, channel.num);
		assert!(InChannels::<T>::get(channel.queue(), channel.num.to_be_bytes())
			.is_some_and(|lane| lane.status == InboundStatus::Closed));
		Ok(())
	}

	#[benchmark]
	fn outbound_xcm_lane() {
		let peer = sibling::<T>(0);
		LastOutboundLane::<T>::insert((peer, XCM_CHANNEL_DOMAIN), 1);
		#[block]
		{
			assert_eq!(Pallet::<T>::outbound_xcm_lane(peer).num, 1);
		}
	}

	/// `c` open inbound channels consumed, one message each. The `DataHandler` is not measured: its
	/// weight is added per payload.
	#[benchmark(pov_mode = Measured)]
	fn enact_channels(c: Linear<1, { T::MaxTouchedStreams::get() }>) {
		let mut data = MessagingInherentData::default();
		for i in 0..c {
			let channel = InChannelId { sender: sibling::<T>(i), domain: 0, num: 0 };
			open_inbound::<T>(channel);
			open_inbound::<T>(InChannelId { num: 1, ..channel });
			data.channels.insert(channel, vec![ChannelMessage::Data(Vec::new()).encode()]);
		}
		mark_rolled_over::<T>();
		fill_bundle_streams::<T>(c);

		#[extrinsic_call]
		enact_messages(RawOrigin::None, data);

		assert_eq!(ConsumptionOutbox::<T>::get().len() as u32, c);
		assert_bundle_full::<T>();
	}

	/// One channel consumed with `n` messages beyond the first.
	#[benchmark(pov_mode = Measured)]
	fn enact_payloads(
		n: Linear<
			0,
			{
				T::MaxInboundMessagesPerItem::get()
					.min(T::MaxQueueFootprint::get())
					.saturating_sub(1)
			},
		>,
	) {
		let channel = InChannelId { sender: sibling::<T>(0), domain: 0, num: 0 };
		open_inbound::<T>(channel);
		let payloads = (0..=n).map(|_| ChannelMessage::Data(Vec::new()).encode()).collect();
		let data = MessagingInherentData {
			channels: BTreeMap::from([(channel, payloads)]),
			..Default::default()
		};
		mark_rolled_over::<T>();
		fill_bundle_streams::<T>(1);

		#[extrinsic_call]
		enact_messages(RawOrigin::None, data);

		assert_eq!(ConsumptionOutbox::<T>::get().len(), 1);
		assert_bundle_full::<T>();
	}

	/// One channel consumed with a `b`-byte message.
	#[benchmark(pov_mode = Measured)]
	fn enact_bytes(b: Linear<0, { T::MaxEncodedLeafSize::get().saturating_sub(8) }>) {
		let channel = InChannelId { sender: sibling::<T>(0), domain: 0, num: 0 };
		open_inbound::<T>(channel);
		let data = MessagingInherentData {
			channels: BTreeMap::from([(
				channel,
				vec![ChannelMessage::Data(vec![0u8; b as usize]).encode()],
			)]),
			..Default::default()
		};
		mark_rolled_over::<T>();
		fill_bundle_streams::<T>(1);

		#[extrinsic_call]
		enact_messages(RawOrigin::None, data);

		assert_eq!(ConsumptionOutbox::<T>::get().len(), 1);
		assert_bundle_full::<T>();
	}

	/// Each register lowers its recipient's fee factor and appends a `Close` on a new stream.
	#[benchmark(pov_mode = Measured)]
	fn enact_registers(r: Linear<0, { T::MaxTouchedStreams::get() }>) {
		let raised = |j| sp_runtime::FixedU128::from_u32(2 + j);
		let mut data = MessagingInherentData::default();
		for j in 0..r {
			let channel = OutChannelId { recipient: sibling::<T>(j), domain: 0, num: 0 };
			set_outbound_frontier::<T>(channel.data_stream());
			let register = Register {
				up_to: MessagePosition(Pallet::<T>::sent_count(channel.data_stream())),
				status: RegisterStatus::Closing,
			};
			DeliveryFeeFactor::<T>::insert(channel.recipient, raised(j));
			OutChannels::<T>::insert(
				channel,
				OutChannelState {
					want_open: true,
					register: Some(AppliedRegister {
						position: MessagePosition(0),
						register: Register {
							up_to: MessagePosition(register.up_to.0 - 1),
							status: RegisterStatus::Open {
								max_message_size: T::MaxEncodedLeafSize::get(),
							},
						},
					}),
				},
			);
			let read = LossyRead {
				frontier: wide_frontier(Hash::repeat_byte(1)),
				payloads: vec![register.encode()],
			};
			data.registers.insert(channel, read);
		}
		mark_rolled_over::<T>();
		fill_bundle_streams::<T>(r);

		#[extrinsic_call]
		enact_messages(RawOrigin::None, data);

		assert_eq!(OutboundMessages::<T>::iter_keys().count(), r as usize);
		for j in 0..r {
			assert!(DeliveryFeeFactor::<T>::get(sibling::<T>(j)) < raised(j));
		}
		assert_bundle_full::<T>();
	}

	/// `on_initialize` draining `d` leaf hashes, each in its own stream with a wide frontier.
	#[benchmark(pov_mode = Measured)]
	fn on_initialize(d: Linear<0, { T::MaxSendsPerBlock::get() }>) {
		for i in 0..d {
			let stream = deep_stream(i);
			set_outbound_frontier::<T>(stream);
			queue_send::<T>(stream);
		}
		mark_rolled_over::<T>();

		// The sends were the previous block's.
		let next = frame_system::Pallet::<T>::block_number() + 1u32.into();
		frame_system::Pallet::<T>::set_block_number(next);

		#[block]
		{
			Pallet::<T>::on_initialize(next);
		}

		assert!(OutboundLeafHashes::<T>::iter().next().is_none());
	}

	/// The end-of-block work for `k` streams with one send each. Every frontier is wide, and every
	/// stream has a maximum-depth path.
	#[benchmark(pov_mode = Measured)]
	fn commit_sends(k: Linear<0, 16>) {
		let sends: Vec<StreamId> = (0..k).map(deep_stream).collect();
		build_deep_tree::<T>(&sends);
		for stream in &sends {
			set_outbound_frontier::<T>(*stream);
			queue_send::<T>(*stream);
		}
		mark_rolled_over::<T>();

		#[block]
		{
			Pallet::<T>::commit_streams_root();
		}

		assert_eq!(Pallet::<T>::current_streams_root().is_some(), k > 0);
	}

	/// The end-of-block work for `p` register publishes, each on its own maximum-depth path.
	#[benchmark(pov_mode = Measured)]
	fn commit_publishes(p: Linear<0, 16>) {
		let channels = pending_registers::<T>(p, InboundStatus::Open);

		#[block]
		{
			Pallet::<T>::commit_streams_root();
		}

		assert_eq!(Pallet::<T>::current_streams_root().is_some(), p > 0);
		for channel in channels {
			let state = InChannels::<T>::get(channel.queue(), channel.num.to_be_bytes())
				.expect("an open lane stays; qed");
			let expected = Register {
				up_to: MessagePosition(state.frontier.leaf_count()),
				status: RegisterStatus::Open { max_message_size: T::MaxEncodedLeafSize::get() },
			};
			let leaves = OutboundMessages::<T>::get(channel.ack_stream());
			assert_eq!(leaves.len(), 1);
			assert_eq!(leaves[0].as_slice(), expected.encode());
		}
	}

	/// Publishing the terminal register also removes the receiver's lane state.
	#[benchmark(pov_mode = Measured)]
	fn commit_retires(p: Linear<0, 16>) {
		let channels = pending_registers::<T>(p, InboundStatus::Closed);

		#[block]
		{
			Pallet::<T>::commit_streams_root();
		}

		assert_eq!(Pallet::<T>::current_streams_root().is_some(), p > 0);
		for channel in channels {
			assert!(!InChannels::<T>::contains_key(channel.queue(), channel.num.to_be_bytes()));
			assert_eq!(OutboundMessages::<T>::get(channel.ack_stream()).len(), 1);
		}
	}

	/// An XCM send without a topic on an open channel with a wide frontier.
	#[benchmark]
	fn send(b: Linear<0, { T::MaxEncodedLeafSize::get().saturating_sub(8) }>) {
		let channel = OutChannelId { recipient: sibling::<T>(0), domain: 0, num: 0 };
		open_outbound::<T>(channel);
		set_outbound_frontier::<T>(channel.data_stream());
		let position = MessagePosition(Pallet::<T>::sent_count(channel.data_stream()));
		OutChannels::<T>::mutate(channel, |state| {
			if let Some(AppliedRegister { register, .. }) =
				state.as_mut().and_then(|s| s.register.as_mut())
			{
				register.up_to = position;
			}
		});
		frame_system::Pallet::<T>::note_finished_initialize();
		mark_rolled_over::<T>();
		let data = vec![0u8; b as usize];
		let message_id = sp_io::hashing::blake2_256(&data);

		#[block]
		{
			xcm_transport::send_xcm_leaf::<T>(channel, data, None)
				.expect("the channel has credit; qed");
		}

		assert_eq!(OutboundLeafHashes::<T>::get(channel.data_stream()).len(), 1);
		frame_system::Pallet::<T>::assert_last_event(
			Event::<T>::XcmSent { channel, position, message_id }.into(),
		);
	}

	/// The end-of-block work of a block with nothing sent or published.
	#[benchmark]
	fn idle_commit() {
		mark_rolled_over::<T>();

		#[block]
		{
			Pallet::<T>::commit_streams_root();
		}

		assert!(Pallet::<T>::current_streams_root().is_none());
	}

	#[benchmark(pov_mode = Measured)]
	fn clean_offboarded_peer(n: Linear<0, MAX_CLEANUP_CHANNELS>) {
		let peer = sibling::<T>(0);
		HrmpClosing::<T>::insert(peer, ());
		DeliveryFeeFactor::<T>::insert(peer, sp_runtime::FixedU128::from_u32(2));
		let mut channels = BoundedVec::default();
		for domain in 1..=n as u8 {
			let channel = InChannelId { sender: peer, domain, num: 0 };
			PausedInbound::<T>::insert(channel.queue(), ());
			open_inbound::<T>(channel);
			open_outbound::<T>(OutChannelId { recipient: peer, domain, num: 0 });
			channels.try_push((domain, 0)).expect("benchmark range fits; qed");
		}

		#[extrinsic_call]
		_(RawOrigin::Root, peer, channels);

		assert!(!HrmpClosing::<T>::contains_key(peer));
		assert!(!DeliveryFeeFactor::<T>::contains_key(peer));

		for domain in 1..=n as u8 {
			let channel = InChannelId { sender: peer, domain, num: 0 };
			assert!(PausedInbound::<T>::contains_key(channel.queue()));
			assert!(!InChannels::<T>::contains_key(channel.queue(), channel.num.to_be_bytes()));
			assert!(!OutChannels::<T>::contains_key(OutChannelId {
				recipient: peer,
				domain,
				num: 0
			}));
		}
	}

	impl_benchmark_test_suite!(Pallet, crate::mock::new_test_ext(), crate::mock::Test);
}
