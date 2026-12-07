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

use crate::{mock::*, *};
use codec::{Compact, Encode, MaxEncodedLen};
use cumulus_primitives_core::{BlockBundleInfo, CumulusDigestItem, ParaId};
use cumulus_primitives_spec_messaging::{
	leaf_hash_with_version,
	lift::{build_requires_entry, RequiresLift},
	streams_root::{gen_stream_proof, read_streams_root, streams_root},
	Interval, MessagePosition, MmrExtensionProof, MmrFrontier, MmrRoot, StreamId, StreamProof,
	StreamsRoot, TreeRootEntry, LEAF_VERSION,
};
use cumulus_primitives_spec_messaging_protocol::{
	AppliedRegister, ChannelMessage, InChannelId, LossyRead, MessagingInherentData, OutChannelId,
	Register, RegisterStatus,
};
use frame_support::{
	assert_err, assert_noop, assert_ok,
	dispatch::DispatchClass,
	inherent::{InherentData, ProvideInherent},
	pallet_prelude::Weight,
	traits::{OnFinalize, OnInitialize, OnRuntimeUpgrade},
};
use sp_runtime::traits::Dispatchable;
use std::collections::{BTreeMap, BTreeSet};

fn out_channel() -> OutChannelId {
	OutChannelId { recipient: ParaId::from(1000u32), domain: 0, num: 0 }
}

fn in_channel() -> InChannelId {
	InChannelId { sender: ParaId::from(1000u32), domain: 0, num: 0 }
}

fn stream(num: u16) -> StreamId {
	StreamId::Channel { recipient: ParaId::from(SELF_PARA), domain: 0, num }
}

/// Replaces the bundle's touched streams with `count` streams from `make`.
fn fill_bundle_streams(count: u32, make: impl Fn(u32) -> (ParaId, StreamId)) {
	let streams: BTreeSet<_> = (0..count).map(make).collect();
	BundleStreams::<Test>::put(BoundedBTreeSet::try_from(streams).unwrap());
}

/// Fills the bundle's touched streams up to `MaxBundleStreams`, with `taken` of them left to the
/// caller.
fn fill_bundle_to_bound(taken: u32) {
	fill_bundle_streams(MaxBundleStreams::get() - taken, |i| {
		(
			ParaId::from(9000),
			StreamId::Channel { recipient: ParaId::from(9000), domain: 0, num: i as u16 },
		)
	});
}

fn src() -> ParaId {
	ParaId::from(1000u32)
}

fn roll_one_block() {
	let n = System::block_number();
	SpecMessaging::on_finalize(n);
	let next = n + 1;
	System::initialize(&next, &Default::default(), &Default::default());
	SpecMessaging::on_initialize(next);
	SpecMessaging::pre_inherents();
}

fn expected_root(entries: &[(StreamId, &[&[u8]])]) -> StreamsRoot {
	let map: BTreeMap<StreamId, polkadot_core_primitives::Hash> = entries
		.iter()
		.map(|(s, payloads)| {
			let mut f = MmrFrontier::new();
			for p in payloads.iter() {
				f.append(leaf_hash_with_version(LEAF_VERSION, p));
			}
			(*s, f.root().0)
		})
		.collect();
	streams_root(&map).unwrap()
}

fn interval_of(source: ParaId, stream: StreamId) -> Interval {
	SpecMessaging::consumption_record().entries[&source]
		.iter()
		.find(|(s, _)| *s == stream)
		.map(|(_, interval)| interval.clone())
		.expect("the block recorded the stream")
}

fn sent_on(stream: StreamId) -> Vec<Vec<u8>> {
	SpecMessaging::outbound_messages()
		.into_iter()
		.find(|(s, _)| *s == stream)
		.map(|(_, payloads)| payloads)
		.unwrap_or_default()
}

#[test]
fn append_positions_are_stable_in_a_block_and_advance_across_blocks() {
	new_test_ext().execute_with(|| {
		let s = stream(0);
		assert_eq!(SpecMessaging::append_to_stream(s, b"a".to_vec()).unwrap(), MessagePosition(0));
		assert_eq!(SpecMessaging::append_to_stream(s, b"b".to_vec()).unwrap(), MessagePosition(1));

		roll_one_block();
		assert_eq!(OutboundFrontier::<Test>::get(s).leaf_count(), 2);
		assert_eq!(SpecMessaging::append_to_stream(s, b"c".to_vec()).unwrap(), MessagePosition(2));
	});
}

#[test]
fn lowering_the_send_cap_preserves_the_committed_frontier() {
	new_test_ext().execute_with(|| {
		let stream = stream(0);
		let messages: Vec<_> = (0u8..17).map(|i| vec![i]).collect();
		let payloads: Vec<_> = messages.iter().map(Vec::as_slice).collect();
		for payload in &messages[..9] {
			assert_ok!(SpecMessaging::append_to_stream(stream, payload.clone()));
		}
		SpecMessaging::on_finalize(1);
		assert_eq!(
			read_streams_root(&System::digest()),
			Some(expected_root(&[(stream, &payloads[..9])]))
		);

		let committed = SpecMessaging::outbound_frontiers();
		MaxMessagesPerBlock::set(8);
		assert_eq!(sent_on(stream), messages[..9]);
		assert_eq!(SpecMessaging::outbound_frontiers(), committed);
		System::initialize(&2, &Default::default(), &Default::default());
		SpecMessaging::on_runtime_upgrade();
		SpecMessaging::on_initialize(2);
		for (i, payload) in messages.iter().enumerate().skip(9) {
			assert_eq!(
				SpecMessaging::append_to_stream(stream, payload.clone()),
				Ok(MessagePosition(i as u64))
			);
		}
		assert_err!(
			SpecMessaging::append_to_stream(stream, vec![17]),
			Error::<Test>::TooManyMessages
		);
		SpecMessaging::on_finalize(2);
		assert_eq!(
			read_streams_root(&System::digest()),
			Some(expected_root(&[(stream, &payloads)]))
		);
	});
}

#[test]
fn a_send_before_on_initialize_belongs_to_its_own_block() {
	new_test_ext().execute_with(|| {
		let s = stream(0);
		SpecMessaging::append_to_stream(s, b"a".to_vec()).unwrap();
		SpecMessaging::on_initialize(1);
		assert_eq!(sent_on(s), vec![b"a".to_vec()]);
	});
}

#[test]
fn a_send_after_the_root_is_committed_is_rejected() {
	new_test_ext().execute_with(|| {
		let s = stream(0);
		SpecMessaging::append_to_stream(s, b"a".to_vec()).unwrap();
		SpecMessaging::commit_streams_root();
		assert_err!(
			SpecMessaging::append_to_stream(s, b"b".to_vec()),
			Error::<Test>::RootCommitted
		);
	});
}

#[test]
fn caps_are_enforced() {
	new_test_ext().execute_with(|| {
		let s = stream(0);
		let big = vec![0u8; MaxEncodedLeafSize::get() as usize + 1];
		assert_err!(SpecMessaging::append_to_stream(s, big), Error::<Test>::MessageTooBig);

		for _ in 0..MaxMessagesPerBlock::get() {
			assert_ok!(SpecMessaging::append_to_stream(s, b"ok".to_vec()));
		}
		assert_err!(
			SpecMessaging::append_to_stream(s, b"one-more".to_vec()),
			Error::<Test>::TooManyMessages
		);
	});
}

#[test]
fn ordinary_sends_stop_at_the_block_cap() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		let per_stream = MaxMessagesPerBlock::get();
		for i in 0..MaxSendsPerBlock::get() {
			assert_ok!(SpecMessaging::append_to_stream(
				stream((i / per_stream) as u16),
				b"x".to_vec()
			));
		}
		assert_err!(
			SpecMessaging::append_to_stream(stream(9), b"x".to_vec()),
			Error::<Test>::TooManySends
		);

		SpecMessaging::commit_streams_root();
		assert_eq!(sent_on(ch.ack_stream()).len(), 1);
		roll_one_block();
		assert_ok!(SpecMessaging::append_to_stream(stream(9), b"x".to_vec()));
	});
}

#[test]
fn commit_streams_root_matches_canonical_and_is_memoized() {
	new_test_ext().execute_with(|| {
		let s = stream(0);
		SpecMessaging::append_to_stream(s, b"a".to_vec()).unwrap();
		SpecMessaging::append_to_stream(s, b"b".to_vec()).unwrap();

		let root = SpecMessaging::commit_streams_root().expect("root exists");
		assert_eq!(root, expected_root(&[(s, &[b"a", b"b"])]));
		assert_eq!(SpecMessaging::commit_streams_root(), Some(root));
	});
}

#[test]
fn root_accumulates_across_blocks_and_multiple_streams() {
	new_test_ext().execute_with(|| {
		let s0 = stream(0);
		let s1 = stream(1);
		SpecMessaging::append_to_stream(s0, b"a".to_vec()).unwrap();
		roll_one_block();

		SpecMessaging::append_to_stream(s1, b"x".to_vec()).unwrap();
		let root = SpecMessaging::commit_streams_root().unwrap();
		assert_eq!(root, expected_root(&[(s0, &[b"a"]), (s1, &[b"x"])]));
	});
}

/// The root over every stream's frontier with this block's sends folded in, built from scratch.
fn scratch_root() -> Option<StreamsRoot> {
	let mut entries: BTreeMap<StreamId, polkadot_core_primitives::Hash> =
		OutboundFrontier::<Test>::iter().map(|(s, f)| (s, f.root().0)).collect();
	for (stream, payloads) in SpecMessaging::outbound_messages() {
		let mut frontier = OutboundFrontier::<Test>::get(stream);
		for payload in &payloads {
			frontier.append(leaf_hash_with_version(LEAF_VERSION, payload));
		}
		entries.insert(stream, frontier.root().0);
	}
	streams_root(&entries)
}

#[test]
fn the_tree_cache_commits_the_from_scratch_root_across_blocks() {
	new_test_ext().execute_with(|| {
		let mut seed = 0x9E37_79B9_7F4A_7C15u64;
		let mut rng = || {
			seed ^= seed << 13;
			seed ^= seed >> 7;
			seed ^= seed << 17;
			seed
		};
		for _ in 0..30 {
			for _ in 0..rng() % 6 {
				let x = rng();
				let (recipient, num) = (ParaId::from((x >> 8) as u32 % 64), (x >> 16) as u16 % 4);
				let stream = if x % 2 == 0 {
					StreamId::Channel { recipient, domain: 0, num }
				} else {
					StreamId::Ack { recipient, domain: 0, num }
				};
				SpecMessaging::append_to_stream(stream, x.encode()).unwrap();
			}
			let expected =
				if SpecMessaging::outbound_messages().is_empty() { None } else { scratch_root() };
			assert_eq!(SpecMessaging::commit_streams_root(), expected);
			roll_one_block();
		}
		assert!(OutboundFrontier::<Test>::iter().count() > 20);
	});
}

#[test]
fn a_missing_tree_node_commits_no_root_and_writes_nothing() {
	new_test_ext().execute_with(|| {
		for num in 0..3 {
			SpecMessaging::append_to_stream(stream(num), b"a".to_vec()).unwrap();
		}
		roll_one_block();
		let Some(TreeRootEntry::Node { key, .. }) = TreeRoot::<Test>::get() else {
			panic!("three streams have an inner root node");
		};
		TreeNodes::<Test>::remove(key);
		let (entry, nodes) =
			(TreeRoot::<Test>::get(), TreeNodes::<Test>::iter().collect::<Vec<_>>());

		SpecMessaging::append_to_stream(stream(0), b"b".to_vec()).unwrap();
		assert_eq!(SpecMessaging::commit_streams_root(), None);
		assert_eq!(read_streams_root(&System::digest()), None);
		assert_eq!(TreeRoot::<Test>::get(), entry);
		assert_eq!(TreeNodes::<Test>::iter().collect::<Vec<_>>(), nodes);
	});
}

#[test]
fn idle_block_emits_no_root_and_rejects_a_later_send() {
	new_test_ext().execute_with(|| {
		assert_eq!(SpecMessaging::commit_streams_root(), None);
		assert_err!(
			SpecMessaging::append_to_stream(stream(0), b"late".to_vec()),
			Error::<Test>::RootCommitted
		);
	});
}

#[test]
fn commit_deposits_the_streams_root_digest() {
	new_test_ext().execute_with(|| {
		SpecMessaging::append_to_stream(stream(0), b"x".to_vec()).unwrap();
		let root = SpecMessaging::commit_streams_root();
		assert!(root.is_some());
		assert_eq!(read_streams_root(&System::digest()), root);
	});
}

#[test]
fn outbound_messages_lists_this_blocks_sends_sorted() {
	new_test_ext().execute_with(|| {
		let s1 = stream(1);
		let s0 = stream(0);
		SpecMessaging::append_to_stream(s1, b"1".to_vec()).unwrap();
		SpecMessaging::append_to_stream(s0, b"0".to_vec()).unwrap();

		let msgs = SpecMessaging::outbound_messages();
		assert_eq!(msgs.len(), 2);
		assert_eq!(msgs[0].0, s0);
		assert_eq!(msgs[1].0, s1);
	});
}

#[test]
fn outbound_frontiers_are_what_the_next_roll_over_stores() {
	new_test_ext().execute_with(|| {
		let (old, new) = (stream(0), stream(1));
		SpecMessaging::append_to_stream(old, b"a".to_vec()).unwrap();
		roll_one_block();
		SpecMessaging::append_to_stream(old, b"b".to_vec()).unwrap();
		SpecMessaging::append_to_stream(new, b"c".to_vec()).unwrap();
		assert!(!OutboundFrontier::<Test>::contains_key(new));

		let frontiers = SpecMessaging::outbound_frontiers();
		roll_one_block();
		let stored: Vec<_> = [old, new].map(|s| (s, OutboundFrontier::<Test>::get(s))).into();
		assert_eq!(frontiers, stored);
		assert_eq!(frontiers[0].1.leaf_count(), 2);
	});
}

#[test]
fn a_fresh_open_register_enables_data_without_a_handshake() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		assert_ok!(SpecMessaging::open_channel(
			RuntimeOrigin::root(),
			ch.recipient,
			ch.domain,
			ch.num
		));
		assert_err!(SpecMessaging::send(ch, vec![1]), Error::<Test>::NotOpen);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), register_read(0)));
		assert!(sent_on(ch.data_stream()).is_empty());
		assert_ok!(SpecMessaging::send(ch, vec![1]));
		assert_eq!(sent_on(ch.data_stream()), vec![data(&[1])]);
	});
}

#[test]
fn max_in_flight_gate_blocks_data_but_exempts_close() {
	new_test_ext().execute_with(|| {
		let out_ch = out_channel();
		assert_ok!(SpecMessaging::open_channel(
			RuntimeOrigin::root(),
			out_ch.recipient,
			out_ch.domain,
			out_ch.num
		));
		let mut out_st = OutChannels::<Test>::get(out_ch).unwrap();
		out_st.register = Some(AppliedRegister {
			position: MessagePosition(0),
			register: Register {
				up_to: MessagePosition(0),
				status: RegisterStatus::Open { max_message_size: 1024 },
			},
		});
		OutChannels::<Test>::insert(out_ch, out_st);

		// Fill the in-flight gate:
		for _ in 0..4 {
			assert_ok!(SpecMessaging::send(out_ch, b"msg".to_vec()));
		}
		// The next send is rejected by the gate:
		assert_err!(SpecMessaging::send(out_ch, b"5th".to_vec()), Error::<Test>::NoCredit);

		// `CloseChannel` is exempt from the gate.
		assert_ok!(SpecMessaging::close_channel(
			RuntimeOrigin::root(),
			out_ch.recipient,
			out_ch.domain,
			out_ch.num
		));
		let sent = sent_on(out_ch.data_stream());
		assert_eq!(sent.len(), 5);
		let close = ChannelMessage::decode_all(&mut &sent[4][..]).unwrap();
		assert_eq!(close, ChannelMessage::Close);
	});
}

#[test]
fn outbound_up_to_tracks_a_closing_lane_until_its_final_ack() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		assert_ok!(SpecMessaging::open_channel(RuntimeOrigin::root(), ch.recipient, ch.domain, 0));
		assert_eq!(SpecMessaging::outbound_up_to()[&ch], MessagePosition(0));
		let mut frontier = MmrFrontier::new();
		let open = next_register(ch, &mut frontier, open_register());
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), open));
		assert_ok!(SpecMessaging::send(ch, vec![1]));
		assert_ok!(SpecMessaging::close_channel(
			RuntimeOrigin::root(),
			ch.recipient,
			ch.domain,
			ch.num
		));
		assert_eq!(sent_on(ch.data_stream()), vec![data(&[1]), ChannelMessage::Close.encode()]);
		assert_ok!(SpecMessaging::open_channel(RuntimeOrigin::root(), ch.recipient, ch.domain, 1));
		let watches = SpecMessaging::consumed_streams().registers;
		assert_eq!(watches[&ch], MessagePosition(1));
		assert_eq!(watches[&OutChannelId { num: 1, ..ch }], MessagePosition(0));

		roll_one_block();
		let closing = Register { status: RegisterStatus::Closing, up_to: MessagePosition(1) };
		let read = next_register(ch, &mut frontier, closing);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		assert_eq!(SpecMessaging::outbound_up_to()[&ch], MessagePosition(1));
		assert!(sent_on(ch.data_stream()).is_empty());
		assert_eq!(SpecMessaging::sent_count(ch.data_stream()), 2);
		assert_eq!(SpecMessaging::consumed_streams().registers[&ch], MessagePosition(2));

		roll_one_block();
		let closed = Register { status: RegisterStatus::Closed, up_to: MessagePosition(2) };
		let read = next_register(ch, &mut frontier, closed);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		System::assert_has_event(
			Event::<Test>::OutboundChannelRetired {
				channel: ch,
				reported_up_to: closed.up_to,
				sent: MessagePosition(2),
			}
			.into(),
		);
		assert!(!SpecMessaging::outbound_up_to().contains_key(&ch));
		assert!(!SpecMessaging::consumed_streams().registers.contains_key(&ch));
	});
}

#[test]
fn a_peer_force_close_releases_a_wanted_lane_without_sending_a_close_marker() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		let open =
			|num| SpecMessaging::open_channel(RuntimeOrigin::root(), ch.recipient, ch.domain, num);
		assert_ok!(open(ch.num));
		let mut frontier = MmrFrontier::new();
		let read = next_register(ch, &mut frontier, open_register());
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		assert_ok!(SpecMessaging::send(ch, vec![1]));

		roll_one_block();
		let closed = Register { status: RegisterStatus::Closed, up_to: MessagePosition(0) };
		let read = next_register(ch, &mut frontier, closed);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		assert!(sent_on(ch.data_stream()).is_empty());
		assert_err!(SpecMessaging::send(ch, vec![2]), Error::<Test>::NotOpen);
		assert_ok!(open(ch.num + 1));
		assert!(sent_on(ch.data_stream()).is_empty());
	});
}

#[test]
fn a_terminal_partial_ack_retires_the_lane_and_ends_the_watch() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let mut frontier = MmrFrontier::new();
		let open = next_register(ch, &mut frontier, open_register());
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), open));
		assert_ok!(SpecMessaging::send(ch, vec![1]));
		assert_ok!(SpecMessaging::close_channel(RuntimeOrigin::root(), ch.recipient, ch.domain, 0));

		roll_one_block();
		let closed = Register { status: RegisterStatus::Closed, up_to: MessagePosition(1) };
		let read = next_register(ch, &mut frontier, closed);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		System::assert_has_event(
			Event::<Test>::OutboundChannelRetired {
				channel: ch,
				reported_up_to: closed.up_to,
				sent: MessagePosition(2),
			}
			.into(),
		);
		assert!(!SpecMessaging::outbound_up_to().contains_key(&ch));
		assert!(!SpecMessaging::consumed_streams().registers.contains_key(&ch));

		roll_one_block();
		let read =
			next_register(ch, &mut frontier, Register { up_to: MessagePosition(2), ..closed });
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), read),
			Error::<Test>::UnknownChannel
		);
	});
}

#[test]
fn a_terminal_watermark_outside_sender_history_retires_only_after_a_fresh_read() {
	for terminal in [0, 3] {
		new_test_ext().execute_with(|| {
			let ch = out_channel();
			want_open(ch);
			let mut frontier = MmrFrontier::new();
			let open = next_register(ch, &mut frontier, open_register());
			assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), open));
			assert_ok!(SpecMessaging::send(ch, vec![1]));
			assert_ok!(SpecMessaging::close_channel(
				RuntimeOrigin::root(),
				ch.recipient,
				ch.domain,
				ch.num
			));
			roll_one_block();
			// A nonterminal ACK covering even the Close marker must not end the watch.
			let ack = Register { status: RegisterStatus::Closing, up_to: MessagePosition(2) };
			let read = next_register(ch, &mut frontier, ack);
			assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
			roll_one_block();
			assert_eq!(SpecMessaging::outbound_up_to()[&ch], ack.up_to);
			assert_eq!(SpecMessaging::consumed_streams().registers[&ch], MessagePosition(2));
			let written = SpecMessaging::outbound_frontiers();
			let factor = sp_runtime::FixedU128::from_u32(2);
			DeliveryFeeFactor::<Test>::insert(ch.recipient, factor);
			let closed =
				Register { status: RegisterStatus::Closed, up_to: MessagePosition(terminal) };
			let stale = next_register(ch, &mut MmrFrontier::new(), closed);
			assert_eq!(created(&stale), None);
			assert_noop!(
				SpecMessaging::enact_messages(RuntimeOrigin::none(), stale),
				Error::<Test>::NotAdmitted
			);

			let read = next_register(ch, &mut frontier, closed);
			assert_eq!(created(&read), Some(read.clone()));
			assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
			let (peer, stream) = ch.peer_ack_stream(SelfParaId::get());
			assert_eq!(interval_of(peer, stream).end, frontier);
			assert!(!OutChannels::<Test>::contains_key(ch));
			assert!(!SpecMessaging::outbound_up_to().contains_key(&ch));
			assert_eq!(SpecMessaging::outbound_frontiers(), written);
			assert_eq!(DeliveryFeeFactor::<Test>::get(ch.recipient), factor);
			System::assert_has_event(
				Event::<Test>::OutboundChannelRetired {
					channel: ch,
					reported_up_to: MessagePosition(terminal),
					sent: MessagePosition(2),
				}
				.into(),
			);
		});
	}
}

#[test]
fn sender_force_close_retires_without_appending_a_marker() {
	for closing in [false, true] {
		new_test_ext().execute_with(|| {
			let ch = out_channel();
			let root = RuntimeOrigin::root;
			assert_ok!(SpecMessaging::open_channel(root(), ch.recipient, ch.domain, ch.num));
			if closing {
				assert_ok!(SpecMessaging::close_channel(root(), ch.recipient, ch.domain, ch.num));
			}
			assert_eq!(SpecMessaging::outbound_up_to()[&ch], MessagePosition(0));
			assert_eq!(SpecMessaging::consumed_streams().registers[&ch], MessagePosition(0));
			if !closing {
				let read = next_register(ch, &mut MmrFrontier::new(), open_register());
				assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
				assert_ok!(SpecMessaging::send(ch, vec![1]));
			}
			let leaves = sent_on(ch.data_stream());
			let frontiers = SpecMessaging::outbound_frontiers();
			assert_noop!(
				SpecMessaging::force_close(
					RuntimeOrigin::signed(1),
					ch.recipient,
					ch.domain,
					ch.num
				),
				sp_runtime::DispatchError::BadOrigin
			);
			assert_ok!(SpecMessaging::force_close(root(), ch.recipient, ch.domain, ch.num));
			System::assert_last_event(
				Event::<Test>::OutboundChannelForceClosed {
					channel: ch,
					last_observed_up_to: (!closing).then_some(MessagePosition(0)),
					sent: MessagePosition(1),
				}
				.into(),
			);
			assert!(!OutChannels::<Test>::contains_key(ch));
			assert!(!SpecMessaging::outbound_up_to().contains_key(&ch));
			assert!(!SpecMessaging::consumed_streams().registers.contains_key(&ch));
			assert_err!(SpecMessaging::send(ch, vec![1]), Error::<Test>::NotOpen);
			assert_noop!(
				SpecMessaging::force_close(root(), ch.recipient, ch.domain, ch.num),
				Error::<Test>::UnknownChannel
			);
			assert_noop!(
				SpecMessaging::open_channel(root(), ch.recipient, ch.domain, ch.num),
				Error::<Test>::UnexpectedLaneNumber
			);
			assert_ok!(SpecMessaging::open_channel(root(), ch.recipient, ch.domain, ch.num + 1));
			assert_eq!(sent_on(ch.data_stream()), leaves);
			assert_eq!(SpecMessaging::outbound_frontiers(), frontiers);
		});
	}
}

#[test]
fn sender_force_close_reports_the_last_ack_and_includes_same_block_sends() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let mut frontier = MmrFrontier::new();
		let open = next_register(ch, &mut frontier, open_register());
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), open));
		assert_ok!(SpecMessaging::send(ch, vec![1]));

		roll_one_block();
		let ack = Register { up_to: MessagePosition(1), ..open_register() };
		let read = next_register(ch, &mut frontier, ack);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		assert_ok!(SpecMessaging::send(ch, vec![2]));
		assert_ok!(SpecMessaging::force_close(
			RuntimeOrigin::root(),
			ch.recipient,
			ch.domain,
			ch.num
		));
		System::assert_last_event(
			Event::<Test>::OutboundChannelForceClosed {
				channel: ch,
				last_observed_up_to: Some(MessagePosition(1)),
				sent: MessagePosition(2),
			}
			.into(),
		);
	});
}

#[test]
fn register_validation_rejects_up_to_greater_than_sent() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		assert_ok!(SpecMessaging::open_channel(
			RuntimeOrigin::root(),
			ch.recipient,
			ch.domain,
			ch.num
		));

		// Attacker sends up_to = 1000 when we have sent 0 leaves:
		let reg = Register {
			up_to: MessagePosition(1000),
			status: RegisterStatus::Open { max_message_size: 1024 },
		};
		let mut data = MessagingInherentData::default();
		data.registers
			.insert(ch, LossyRead { frontier: MmrFrontier::new(), payloads: vec![reg.encode()] });
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), data),
			Error::<Test>::NotAdmitted
		);
	});
}

#[test]
fn register_validation_rejects_up_to_less_than_prev_up_to() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let mut frontier = MmrFrontier::new();
		let open = open_register();
		let read = next_register(ch, &mut frontier, open);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		for i in 0..3 {
			assert_ok!(SpecMessaging::send(ch, vec![i]));
		}

		roll_one_block();
		let ack = Register { up_to: MessagePosition(2), ..open };
		let read = next_register(ch, &mut frontier, ack);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));

		roll_one_block();
		let read = next_register(ch, &mut frontier, Register { up_to: MessagePosition(1), ..ack });
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), read),
			Error::<Test>::NotAdmitted
		);
		assert_eq!(SpecMessaging::outbound_up_to()[&ch], ack.up_to);
	});
}

#[test]
fn an_open_register_can_raise_but_not_lower_the_advertised_size() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let mut frontier = MmrFrontier::new();
		let initial = Register {
			up_to: MessagePosition(0),
			status: RegisterStatus::Open { max_message_size: 10 },
		};
		let read = next_register(ch, &mut frontier, initial);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		assert_ok!(SpecMessaging::send(ch, vec![0; 8]));
		assert_err!(SpecMessaging::send(ch, vec![0; 9]), Error::<Test>::MessageTooBig);

		// A smaller `Open` is omitted by authoring, rejected at import, and leaves cursor intact.
		roll_one_block();
		let smaller = Register {
			up_to: MessagePosition(0),
			status: RegisterStatus::Open { max_message_size: 9 },
		};
		let bad = next_register(ch, &mut frontier.clone(), smaller);
		assert_eq!(created(&bad), None);
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), bad),
			Error::<Test>::BadRegister
		);
		assert_eq!(
			OutChannels::<Test>::get(ch).and_then(|state| state.register),
			Some(AppliedRegister { position: MessagePosition(0), register: initial })
		);

		// Equal `Open` is allowed and keeps the same limit.
		let equal = next_register(ch, &mut frontier, initial);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), equal));
		assert_err!(SpecMessaging::send(ch, vec![0; 9]), Error::<Test>::MessageTooBig);

		// Larger `Open` raises the send limit once applied.
		roll_one_block();
		let raised = Register {
			up_to: MessagePosition(1),
			status: RegisterStatus::Open { max_message_size: 20 },
		};
		let read = next_register(ch, &mut frontier, raised);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		assert_ok!(SpecMessaging::send(ch, vec![0; 18]));
		assert_err!(SpecMessaging::send(ch, vec![0; 19]), Error::<Test>::MessageTooBig);
	});
}

#[test]
fn lossy_read_highwater_rule_rejects_non_monotonic_positions() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		assert_ok!(SpecMessaging::open_channel(
			RuntimeOrigin::root(),
			ch.recipient,
			ch.domain,
			ch.num
		));
		let mut st = OutChannels::<Test>::get(ch).unwrap();
		st.register = Some(AppliedRegister {
			position: MessagePosition(10),
			register: Register {
				up_to: MessagePosition(0),
				status: RegisterStatus::Open { max_message_size: 1024 },
			},
		});
		OutChannels::<Test>::insert(ch, st);

		// Read at position 10 <= highwater 10 is rejected:
		let reg = Register {
			up_to: MessagePosition(0),
			status: RegisterStatus::Open { max_message_size: 1024 },
		};
		let f = MmrFrontier::from_parts(
			vec![
				polkadot_core_primitives::Hash::default(),
				polkadot_core_primitives::Hash::default(),
			],
			10,
		)
		.unwrap();
		let mut data = MessagingInherentData::default();
		data.registers
			.insert(ch, LossyRead { frontier: f, payloads: vec![reg.encode()] });
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), data),
			Error::<Test>::NotAdmitted
		);
	});
}

#[test]
fn lossy_read_rejects_empty_and_multiple_payloads() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		assert_ok!(SpecMessaging::open_channel(
			RuntimeOrigin::root(),
			ch.recipient,
			ch.domain,
			ch.num
		));

		// Empty payloads:
		let mut data = MessagingInherentData::default();
		data.registers
			.insert(ch, LossyRead { frontier: MmrFrontier::new(), payloads: vec![] });
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), data),
			Error::<Test>::BadRegister
		);

		// 2 payloads:
		let reg = Register {
			up_to: MessagePosition(0),
			status: RegisterStatus::Open { max_message_size: 1024 },
		};
		let mut data2 = MessagingInherentData::default();
		data2.registers.insert(
			ch,
			LossyRead { frontier: MmrFrontier::new(), payloads: vec![reg.encode(), reg.encode()] },
		);
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), data2),
			Error::<Test>::BadRegister
		);
	});
}

#[test]
fn opening_a_successor_closes_a_wanted_predecessor_once_across_domains() {
	new_test_ext().execute_with(|| {
		let recipient = out_channel().recipient;
		for domain in [0u8, 7u8] {
			let first = OutChannelId { recipient, domain, num: 0 };
			let second = OutChannelId { recipient, domain, num: 3 };
			let third = OutChannelId { recipient, domain, num: 4 };
			let fourth = OutChannelId { recipient, domain, num: 5 };
			let fifth = OutChannelId { recipient, domain, num: 6 };
			let open =
				|num| SpecMessaging::open_channel(RuntimeOrigin::root(), recipient, domain, num);

			assert_ok!(open(first.num));
			let mut frontier = MmrFrontier::new();
			let read = next_register(first, &mut frontier, open_register());
			assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
			for i in 0..MaxInFlight::get() {
				assert_ok!(SpecMessaging::send(first, vec![i as u8]));
			}
			assert_err!(SpecMessaging::send(first, b"full".to_vec()), Error::<Test>::NoCredit);

			System::reset_events();
			assert_ok!(open(second.num));
			assert!(!OutChannels::<Test>::get(first).unwrap().want_open);
			assert!(OutChannels::<Test>::get(second).unwrap().want_open);
			assert_eq!(LastOutboundLane::<Test>::get((recipient, domain)), Some(second.num));
			let first_sent = sent_on(first.data_stream());
			assert_eq!(first_sent.len(), MaxInFlight::get() as usize + 1);
			assert_eq!(first_sent.last(), Some(&ChannelMessage::Close.encode()));
			let events: Vec<_> = System::events().into_iter().map(|r| r.event).collect();
			assert_eq!(
				events,
				vec![
					RuntimeEvent::SpecMessaging(Event::ChannelClosed { channel: first }),
					RuntimeEvent::SpecMessaging(Event::ChannelOpened { channel: second }),
				]
			);
			assert_err!(
				SpecMessaging::close_channel(RuntimeOrigin::root(), recipient, domain, first.num),
				Error::<Test>::AlreadyClosed
			);

			// Explicit close before opening the next lane must not append a second marker.
			assert_ok!(SpecMessaging::close_channel(
				RuntimeOrigin::root(),
				recipient,
				domain,
				second.num
			));
			assert_eq!(sent_on(second.data_stream()), vec![ChannelMessage::Close.encode()]);
			assert_ok!(open(third.num));
			assert_eq!(sent_on(second.data_stream()), vec![ChannelMessage::Close.encode()]);

			// Peer `Closing` already appended `Close`; opening the next lane adds none.
			roll_one_block();
			let mut third_ack = MmrFrontier::new();
			let closing = Register { status: RegisterStatus::Closing, up_to: MessagePosition(0) };
			assert_ok!(SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				next_register(third, &mut third_ack, closing)
			));
			assert_eq!(sent_on(third.data_stream()), vec![ChannelMessage::Close.encode()]);
			assert_ok!(open(fourth.num));
			assert_eq!(sent_on(third.data_stream()), vec![ChannelMessage::Close.encode()]);

			// Absent predecessor record (e.g. after sender force-close / retirement) adds none.
			OutChannels::<Test>::remove(fourth);
			assert_ok!(open(fifth.num));
			assert!(sent_on(fourth.data_stream()).is_empty());
			roll_one_block();
		}
	});
}

#[test]
fn opening_a_successor_rolls_back_when_the_predecessor_close_cannot_be_sent() {
	new_test_ext().execute_with(|| {
		let first = out_channel();
		let second = OutChannelId { num: 1, ..first };
		assert_ok!(SpecMessaging::open_channel(
			RuntimeOrigin::root(),
			first.recipient,
			first.domain,
			first.num
		));
		roll_one_block();
		System::reset_events();

		for i in 0..MaxSendsPerBlock::get() {
			let other =
				StreamId::Channel { recipient: ParaId::from(9999u32), domain: 1, num: i as u16 };
			assert_ok!(SpecMessaging::append_to_stream(other, vec![0]));
		}
		assert_noop!(
			RuntimeCall::SpecMessaging(Call::open_channel {
				recipient: second.recipient,
				domain: second.domain,
				num: second.num,
			})
			.dispatch(RuntimeOrigin::root()),
			Error::<Test>::TooManySends
		);
		assert!(OutChannels::<Test>::get(first).unwrap().want_open);
		assert!(sent_on(first.data_stream()).is_empty());
		assert_eq!(LastOutboundLane::<Test>::get((first.recipient, first.domain)), Some(0));
		assert!(!OutChannels::<Test>::contains_key(second));
		assert!(System::events().is_empty());

		roll_one_block();
		System::reset_events();
		assert_eq!(SpecMessaging::commit_streams_root(), None);
		assert_noop!(
			RuntimeCall::SpecMessaging(Call::open_channel {
				recipient: second.recipient,
				domain: second.domain,
				num: second.num,
			})
			.dispatch(RuntimeOrigin::root()),
			Error::<Test>::RootCommitted
		);
		assert!(OutChannels::<Test>::get(first).unwrap().want_open);
		assert!(sent_on(first.data_stream()).is_empty());
		assert_eq!(LastOutboundLane::<Test>::get((first.recipient, first.domain)), Some(0));
		assert!(!OutChannels::<Test>::contains_key(second));
		assert!(System::events().is_empty());

		roll_one_block();
		assert_ok!(RuntimeCall::SpecMessaging(Call::open_channel {
			recipient: second.recipient,
			domain: second.domain,
			num: second.num,
		})
		.dispatch(RuntimeOrigin::root()));
		assert!(!OutChannels::<Test>::get(first).unwrap().want_open);
		assert_eq!(sent_on(first.data_stream()), vec![ChannelMessage::Close.encode()]);
		assert!(OutChannels::<Test>::get(second).unwrap().want_open);
	});
}

#[test]
fn only_the_oldest_lane_can_be_consumed_until_its_terminal_ack_is_published() {
	new_test_ext().execute_with(|| {
		let first = InChannelId { num: 255, ..in_channel() };
		let next = InChannelId { num: 256, ..first };
		let last = InChannelId { num: 300, ..first };
		for lane in [first, next, last] {
			accept(lane);
		}
		let eligible =
			|| SpecMessaging::consumed_streams().channels.into_keys().collect::<Vec<_>>();
		assert_eq!(eligible(), [first]);
		let close = channel_item(first, vec![data(b"tail"), ChannelMessage::Close.encode()]);
		let mut both = close.clone();
		both.channels.insert(next, vec![data(b"early")]);
		assert_eq!(created(&both), Some(close.clone()));
		assert_noop!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), both),
			Error::<Test>::NotAdmitted
		);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), close));
		assert!(eligible().is_empty());
		assert_noop!(
			SpecMessaging::force_close_inbound(
				RuntimeOrigin::root(),
				first.sender,
				first.domain,
				first.num
			),
			Error::<Test>::AlreadyClosed
		);
		roll_one_block();
		READY_PAGES.with(|p| p.set(MaxQueueFootprint::get()));
		assert!(eligible().is_empty());
		READY_PAGES.with(|p| p.set(1));
		assert_eq!(eligible(), [next]);
		assert_ok!(SpecMessaging::close_inbound_channel(
			RuntimeOrigin::root(),
			next.sender,
			next.domain,
			next.num
		));
		assert_ok!(SpecMessaging::force_close_inbound(
			RuntimeOrigin::root(),
			next.sender,
			next.domain,
			next.num
		));
		roll_one_block();
		assert_eq!(eligible(), [last]);
	});
}

#[test]
fn offboarding_preserves_the_shared_pause_after_the_last_lane_retires() {
	new_test_ext().execute_with(|| {
		let lane = in_channel();
		let root = RuntimeOrigin::root;
		accept(lane);
		assert_ok!(SpecMessaging::pause_inbound_channel(root(), lane.sender, lane.domain));
		assert_ok!(SpecMessaging::force_close_inbound(root(), lane.sender, lane.domain, lane.num));
		roll_one_block();
		assert!(!InChannels::<Test>::contains_key(lane.queue(), lane.num.to_be_bytes()));
		assert!(PausedInbound::<Test>::contains_key(lane.queue()));
		assert_ok!(SpecMessaging::clean_offboarded_peer(root(), lane.sender, Default::default()));
		assert!(PausedInbound::<Test>::contains_key(lane.queue()));
	});
}

#[test]
fn either_peer_can_resume_on_a_higher_lane_after_state_loss() {
	let peer = src();
	let open = |num| SpecMessaging::open_channel(RuntimeOrigin::root(), peer, 0, num);
	let accept = |num| {
		SpecMessaging::accept_open_channel(
			RuntimeOrigin::root(),
			peer,
			0,
			num,
			MaxEncodedLeafSize::get(),
		)
	};

	for sender_reset in [true, false] {
		let mut sender = new_test_ext();
		let mut receiver = new_test_ext();
		if sender_reset {
			receiver.execute_with(|| {
				assert_ok!(accept(7));
				assert_ok!(SpecMessaging::force_close_inbound(RuntimeOrigin::root(), peer, 0, 7));
			});
		} else {
			sender.execute_with(|| {
				assert_ok!(open(7));
			});
		}
		sender.execute_with(|| {
			assert_ok!(open(12));
			if !sender_reset {
				let prior = OutChannelId { recipient: peer, domain: 0, num: 7 };
				assert!(!OutChannels::<Test>::get(prior).unwrap().want_open);
				assert_eq!(sent_on(prior.data_stream()), vec![ChannelMessage::Close.encode()]);
			}
			for old in [12, 11] {
				assert_err!(open(old), Error::<Test>::UnexpectedLaneNumber);
			}
		});
		receiver.execute_with(|| {
			assert_ok!(accept(12));
			for old in [12, 11] {
				assert_err!(accept(old), Error::<Test>::UnexpectedLaneNumber);
			}
		});
	}
}

#[test]
fn lane_numbers_are_not_reused_after_cleanup_or_exhaustion() {
	new_test_ext().execute_with(|| {
		let peer = src();
		let root = RuntimeOrigin::root();
		accept(in_channel());
		assert_ok!(SpecMessaging::open_channel(root.clone(), peer, 0, 0));
		assert_ok!(SpecMessaging::clean_offboarded_peer(
			root.clone(),
			peer,
			vec![(0, 0)].try_into().unwrap()
		));
		for last in [0, u16::MAX] {
			if last != 0 {
				LastInboundLane::<Test>::insert((peer, 0), last);
				LastOutboundLane::<Test>::insert((peer, 0), last);
			}
			assert_err!(
				SpecMessaging::accept_open_channel(
					root.clone(),
					peer,
					0,
					0,
					MaxEncodedLeafSize::get()
				),
				Error::<Test>::UnexpectedLaneNumber
			);
			assert_err!(
				SpecMessaging::open_channel(root.clone(), peer, 0, 0),
				Error::<Test>::UnexpectedLaneNumber
			);
		}
	});
}

#[test]
fn force_close_abandons_the_old_tail_and_allows_the_replacement() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		assert_err!(
			SpecMessaging::force_close_inbound(RuntimeOrigin::none(), ch.sender, 0, 0),
			sp_runtime::DispatchError::BadOrigin
		);
		assert_ok!(SpecMessaging::force_close_inbound(RuntimeOrigin::root(), ch.sender, 0, 0));
		assert_err!(
			SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				channel_item(ch, vec![data(b"tail")])
			),
			Error::<Test>::NotAdmitted
		);
		READY_PAGES.with(|p| p.set(1));
		accept(InChannelId { num: 1, ..ch });
	});
}

#[test]
fn bundle_streams_retained_across_bundle_blocks_and_reset_on_index_0() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		assert_ok!(SpecMessaging::accept_open_channel(
			RuntimeOrigin::root(),
			ch.sender,
			ch.domain,
			ch.num,
			MaxEncodedLeafSize::get()
		));

		// Index 0 block:
		let first_leaf = ChannelMessage::Data(vec![1]);
		let mut data = MessagingInherentData::default();
		data.channels.insert(ch, vec![first_leaf.encode()]);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), data));
		assert_eq!(BundleStreams::<Test>::get().len(), 1);

		// Roll over to block 2 with an index-1 digest: retained.
		SpecMessaging::on_finalize(1);
		let mut digest1 = sp_runtime::generic::Digest::default();
		let info1 = BlockBundleInfo { index: 1, is_last: true };
		digest1.push(CumulusDigestItem::BlockBundleInfo(info1).to_digest_item());
		System::initialize(&2, &Default::default(), &digest1);
		SpecMessaging::on_initialize(2);
		assert_eq!(BundleStreams::<Test>::get().len(), 1);

		// Roll over to block 3 with an index-0 digest: reset.
		SpecMessaging::on_finalize(2);
		let mut digest0 = sp_runtime::generic::Digest::default();
		let info0 = BlockBundleInfo { index: 0, is_last: false };
		digest0.push(CumulusDigestItem::BlockBundleInfo(info0).to_digest_item());
		System::initialize(&3, &Default::default(), &digest0);
		SpecMessaging::on_initialize(3);
		assert_eq!(BundleStreams::<Test>::get().len(), 0);
	});
}

#[test]
fn create_inherent_cuts_at_violation_and_drops_empty_items() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		assert_ok!(SpecMessaging::accept_open_channel(
			RuntimeOrigin::root(),
			ch.sender,
			ch.domain,
			ch.num,
			MaxEncodedLeafSize::get()
		));

		// The close ends this lane even if the same item contains more data.
		let close = ChannelMessage::Close;
		let late = ChannelMessage::Data(vec![1]);

		let mut data = MessagingInherentData::default();
		data.channels.insert(ch, vec![close.encode(), late.encode()]);

		let mut inh_data = InherentData::new();
		inh_data.put_data(INHERENT_IDENTIFIER, &data).unwrap();

		let call = <SpecMessaging as ProvideInherent>::create_inherent(&inh_data).unwrap();
		let Call::enact_messages { data: filtered } = call else { panic!("wrong call") };

		// Authoring keeps only the terminal close.
		assert_eq!(filtered.channels.get(&ch).unwrap().len(), 1);
		assert_eq!(filtered.channels.get(&ch).unwrap()[0], close.encode());

		// Uncut item fails dispatch because dispatch requires admitted prefix to be the whole item:
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), data),
			Error::<Test>::NotAdmitted
		);

		// Cut item matches the admitted prefix exactly and succeeds:
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), filtered));
	});
}

#[test]
fn send_fails_with_not_initialized_when_execution_phase_unset() {
	new_test_ext().execute_with(|| {
		let out_ch = out_channel();
		assert_ok!(SpecMessaging::open_channel(
			RuntimeOrigin::root(),
			out_ch.recipient,
			out_ch.domain,
			out_ch.num
		));
		opened(out_ch, 1024);
		// Clear execution phase (simulates on_runtime_upgrade before block initialization):
		let _ = System::finalize();
		assert_err!(SpecMessaging::send(out_ch, b"early".to_vec()), Error::<Test>::NotInitialized);
	});
}

#[test]
fn an_undecodable_consumption_record_never_reads_as_empty() {
	new_test_ext().execute_with(|| {
		ConsumptionOutbox::<Test>::put(vec![(
			src(),
			stream(0),
			Interval {
				start: MmrRoot(polkadot_core_primitives::Hash::default()),
				end: MmrFrontier::new(),
			},
		)]);
		let rec = SpecMessaging::consumption_record();
		assert!(!rec.entries.is_empty());
	});
}

#[test]
fn the_consumption_record_sorts_each_source_and_keeps_duplicates() {
	new_test_ext().execute_with(|| {
		let interval = Interval {
			start: MmrRoot(polkadot_core_primitives::Hash::default()),
			end: MmrFrontier::new(),
		};
		let entry = |num| (src(), stream(num), interval.clone());
		ConsumptionOutbox::<Test>::put(vec![entry(2), entry(1), entry(2)]);
		let streams: Vec<_> = SpecMessaging::consumption_record().entries[&src()]
			.iter()
			.map(|(stream, _)| *stream)
			.collect();
		assert_eq!(streams, vec![stream(1), stream(2), stream(2)]);
	});
}

#[test]
fn register_read_interval_starts_before_payload_and_stitches() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		OutChannels::<Test>::insert(ch, OutChannelState { want_open: true, register: None });

		let initial_frontier = MmrFrontier::new();
		let initial_root = initial_frontier.root();

		let reg1 = Register {
			status: RegisterStatus::Open { max_message_size: 1024 },
			up_to: MessagePosition(0),
		};
		let lossy1 =
			LossyRead { frontier: initial_frontier.clone(), payloads: vec![reg1.encode()] };
		let data1 = MessagingInherentData {
			channels: BTreeMap::new(),
			registers: BTreeMap::from([(ch, lossy1)]),
		};
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), data1));

		let outbox1 = ConsumptionOutbox::<Test>::get();
		assert_eq!(outbox1.len(), 1);
		let (peer, stream, interval1) = outbox1[0].clone();
		assert_eq!(peer, ch.recipient);
		assert_eq!(stream, ch.peer_ack_stream(SELF_PARA.into()).1);
		// `start` is the root before the read's payload is appended:
		assert_eq!(interval1.start, initial_root);
		assert_ne!(interval1.start, interval1.end.root());
		assert_eq!(interval1.end.leaf_count(), 1);

		// Second contiguous register read starting exactly from interval1.end in the next block:
		let reg2 = Register {
			status: RegisterStatus::Open { max_message_size: 1024 },
			up_to: MessagePosition(0),
		};
		let lossy2 = LossyRead { frontier: interval1.end.clone(), payloads: vec![reg2.encode()] };
		roll_one_block();
		let data2 = MessagingInherentData {
			channels: BTreeMap::new(),
			registers: BTreeMap::from([(ch, lossy2)]),
		};
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), data2));

		let outbox2 = ConsumptionOutbox::<Test>::get();
		assert_eq!(outbox2.len(), 1);
		let (_, _, interval2) = outbox2[0].clone();
		// `start` equals `interval1`'s end root:
		assert_eq!(interval2.start, interval1.end.root());
		assert_eq!(interval2.end.leaf_count(), 2);

		// Contiguous register reads must stitch with zero advance proofs:
		let stitched =
			cumulus_primitives_spec_messaging::lift::stitch(&[interval1, interval2.clone()], &[]);
		assert_eq!(stitched.unwrap(), interval2.end);
	});
}

fn roll_in_bundle(index: u8) {
	let n = System::block_number();
	SpecMessaging::on_finalize(n);
	let mut digest = sp_runtime::generic::Digest::default();
	let info = BlockBundleInfo { index, is_last: false };
	digest.push(CumulusDigestItem::BlockBundleInfo(info).to_digest_item());
	System::initialize(&(n + 1), &Default::default(), &digest);
	SpecMessaging::on_initialize(n + 1);
	SpecMessaging::pre_inherents();
}

fn reserved_proof() -> u64 {
	System::block_weight().get(DispatchClass::Mandatory).proof_size()
}

/// A bundle's first lift: the transport's outer prefix, the source's framing and one lift.
fn first_lift_bytes() -> u64 {
	(Compact(polkadot_primitives::v9::MAX_COMMITMENT_ENTRIES).encoded_size() +
		ParaId::max_encoded_len() +
		Compact::<u32>::max_encoded_len() +
		2 + MmrExtensionProof::max_encoded_len() +
		StreamProof::max_encoded_len()) as u64
}

fn open_register() -> Register {
	Register { up_to: MessagePosition(0), status: RegisterStatus::Open { max_message_size: 1024 } }
}

fn registers(ch: OutChannelId, read: LossyRead) -> MessagingInherentData {
	MessagingInherentData { registers: BTreeMap::from([(ch, read)]), ..Default::default() }
}

fn next_register(
	ch: OutChannelId,
	frontier: &mut MmrFrontier,
	register: Register,
) -> MessagingInherentData {
	let payload = register.encode();
	let before = frontier.clone();
	frontier.append(leaf_hash_with_version(LEAF_VERSION, &payload));
	registers(ch, LossyRead { frontier: before, payloads: vec![payload] })
}

fn want_open(ch: OutChannelId) {
	OutChannels::<Test>::insert(ch, OutChannelState { want_open: true, ..Default::default() });
}

#[test]
fn enact_reserves_one_lift_per_stream_and_bundle() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		assert_ok!(SpecMessaging::accept_open_channel(
			RuntimeOrigin::root(),
			ch.sender,
			ch.domain,
			ch.num,
			MaxEncodedLeafSize::get()
		));
		let first_leaf = ChannelMessage::Data(vec![1]).encode();
		let data = MessagingInherentData {
			channels: BTreeMap::from([(ch, vec![first_leaf])]),
			..Default::default()
		};
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), data));
		assert_eq!(reserved_proof(), first_lift_bytes());

		// A later block of the same bundle: the candidate's one lift already covers the channel.
		roll_in_bundle(1);
		let msg = ChannelMessage::Data(b"x".to_vec()).encode();
		let data = MessagingInherentData {
			channels: BTreeMap::from([(ch, vec![msg])]),
			..Default::default()
		};
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), data));
		assert_eq!(reserved_proof(), 0);
	});
}

#[test]
fn enact_reserves_the_exact_skip_proof_for_a_later_register_read() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let read =
			LossyRead { frontier: MmrFrontier::new(), payloads: vec![open_register().encode()] };
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), registers(ch, read)));
		assert_eq!(reserved_proof(), first_lift_bytes());

		// The previous read ended at 1 leaf; this one starts at 5, so the lift needs a skip proof.
		// `create_inherent` never reads a register twice in a bundle, but a block authored
		// elsewhere may, and import accepts it.
		roll_in_bundle(1);
		let mut frontier = MmrFrontier::new();
		for i in 0u8..5 {
			frontier.append(leaf_hash_with_version(LEAF_VERSION, &[i]));
		}
		let read = LossyRead { frontier, payloads: vec![open_register().encode()] };
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), registers(ch, read)));
		let skip = MmrExtensionProof::encoded_len_for(1, 5).unwrap() as u64;
		assert!(skip > 0);
		assert_eq!(reserved_proof(), skip);
	});
}

fn peer_registers() -> [Register; 3] {
	[open_register(), open_register(), open_register()]
}

/// A read of the peer's register at `position` of [`peer_registers`].
fn register_read(position: usize) -> MessagingInherentData {
	let all = peer_registers();
	let mut frontier = MmrFrontier::new();
	for register in &all[..position] {
		frontier.append(leaf_hash_with_version(LEAF_VERSION, &register.encode()));
	}
	registers(out_channel(), LossyRead { frontier, payloads: vec![all[position].encode()] })
}

/// What `create_inherent` keeps of `data`.
fn created(data: &MessagingInherentData) -> Option<MessagingInherentData> {
	let mut inherent = InherentData::new();
	inherent.put_data(INHERENT_IDENTIFIER, data).unwrap();
	SpecMessaging::create_inherent(&inherent).map(|call| match call {
		Call::enact_messages { data } => data,
		_ => panic!("`create_inherent` builds `enact_messages`"),
	})
}

fn applied_position(ch: OutChannelId) -> MessagePosition {
	OutChannels::<Test>::get(ch).unwrap().register.unwrap().position
}

#[test]
fn create_inherent_reads_a_register_once_per_bundle() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let enact = |data| {
			assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), data));
		};

		roll_in_bundle(0);
		enact(created(&register_read(0)).expect("the bundle's first read is taken"));
		assert_eq!(applied_position(ch), MessagePosition(0));

		// Later in the bundle, newer registers are offered. The one at 2 skips a leaf, so the
		// candidate would need an advance over it. The one at 1 skips none and waits as well.
		roll_in_bundle(1);
		assert_eq!(created(&register_read(2)), None);
		assert_eq!(created(&register_read(1)), None);

		// The next bundle reads it.
		roll_in_bundle(0);
		enact(created(&register_read(2)).expect("a new bundle reads the register"));
		assert_eq!(applied_position(ch), MessagePosition(2));
	});
}

#[test]
fn without_bundle_info_create_inherent_reads_a_register_every_block() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		// Each block is its own candidate, so no two reads are stitched.
		roll_one_block();
		let first = created(&register_read(0)).expect("the first read is taken");
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), first));

		roll_one_block();
		let second = created(&register_read(2)).expect("the next block reads the register");
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), second));
		assert_eq!(applied_position(ch), MessagePosition(2));
	});
}

#[test]
fn create_inherent_trims_to_the_remaining_ref_time() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		want_open(out_channel());
		let payloads = vec![data(&[1]), data(b"a"), data(b"b")];
		let mut offered = channel_item(ch, payloads.clone());
		offered.registers = register_read(0).registers;
		let weight = |kept: usize, register: bool| {
			let mut data = channel_item(ch, payloads[..kept].to_vec());
			if kept == 0 {
				data.channels.clear();
			}
			if register {
				data.registers = offered.registers.clone();
			}
			(inherent_overhead::<Test>() + enact_weight::<Test>(&data)).ref_time()
		};
		let max = <Test as frame_system::Config>::BlockWeights::get().max_block.ref_time();
		// `(payloads kept, register kept)` with `left` ref time in the block.
		let kept = |left: u64| {
			frame_system::BlockWeight::<Test>::kill();
			System::register_extra_weight_unchecked(
				Weight::from_parts(max - left, 0),
				DispatchClass::Mandatory,
			);
			SpecMessaging::pre_inherents();
			created(&offered).map_or((0, false), |data| {
				(data.channels.get(&ch).map_or(0, Vec::len), !data.registers.is_empty())
			})
		};

		assert_eq!(kept(weight(3, true)), (3, true));
		// The register read goes first: the channel item is cut, not the read.
		assert_eq!(kept(weight(3, true) - 1), (2, true));
		assert_eq!(kept(weight(3, false) - 1), (2, false));
		assert_eq!(kept(weight(1, false) - 1), (0, false));
	});
}

#[test]
fn authoring_and_import_share_the_budget_captured_before_inherents() {
	for ref_time in [true, false] {
		new_test_ext().execute_with(|| {
			let ch = in_channel();
			accept(ch);
			let first = channel_item(ch, vec![data(b"first")]);
			let both = channel_item(ch, vec![data(b"first"), data(b"second")]);
			let booked = |data: &MessagingInherentData| {
				use frame_support::dispatch::GetDispatchInfo;
				let xt = frame_system::mocking::MockUncheckedExtrinsic::<Test>::new_bare(
					Call::<Test>::enact_messages { data: data.clone() }.into(),
				);
				frame_system::calculate_consumed_extrinsic_weight::<RuntimeCall>(
					&MockBlockWeights::get(),
					&xt.get_dispatch_info(),
					xt.encoded_size(),
				)
				.saturating_add_proof_size(first_lift_bytes())
			};
			let max = MockBlockWeights::get().max_block;
			let migration = booked(&both) - booked(&first);
			MigrationWeight::set(migration);
			OtherInherentsWeight::set(Weight::from_parts(20_000, 64));
			let busy = max - booked(&both) - OtherInherentsWeight::get();
			let used = if ref_time {
				Weight::from_parts(busy.ref_time(), 0)
			} else {
				Weight::from_parts(0, busy.proof_size())
			};
			System::register_extra_weight_unchecked(used, DispatchClass::Mandatory);
			SpecMessaging::pre_inherents();
			assert_eq!(created(&both), Some(both.clone()));

			Migrating::set(true);
			SpecMessaging::pre_inherents();
			let selected = created(&both).expect("one message fits exactly");
			assert_eq!(selected, first);
			System::register_extra_weight_unchecked(
				OtherInherentsWeight::get(),
				DispatchClass::Mandatory,
			);
			assert_err!(
				SpecMessaging::enact_messages(RuntimeOrigin::none(), both),
				Error::<Test>::InherentOverweight
			);
			assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), selected));
			Migrating::set(false);
			MigrationWeight::set(Weight::zero());
			OtherInherentsWeight::set(Weight::zero());
		});
	}
}

#[test]
fn create_inherent_trims_to_the_remaining_block_length() {
	use frame_support::dispatch::GetDispatchInfo;
	use frame_system::{mocking::MockUncheckedExtrinsic, CheckWeight};
	use sp_runtime::{traits::TransactionExtension, transaction_validity::InvalidTransaction};

	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		let first = channel_item(ch, vec![data(&[1; 64])]);
		let both = channel_item(ch, vec![data(&[1; 64]), data(b"second")]);
		let bare = |data| {
			MockUncheckedExtrinsic::<Test>::new_bare(Call::<Test>::enact_messages { data }.into())
		};
		let check = |xt: MockUncheckedExtrinsic<Test>| {
			CheckWeight::<Test>::bare_validate_and_prepare(
				&xt.function,
				&xt.get_dispatch_info(),
				xt.encoded_size(),
			)
		};
		let limits: frame_system::limits::BlockLength =
			<Test as frame_system::Config>::BlockLength::get();
		let limit = *limits.max.get(DispatchClass::Mandatory);
		let room = bare(first.clone()).encoded_size() as u32;
		frame_system::BlockSize::<Test>::put(limit - room);

		assert_eq!(check(bare(both.clone())), Err(InvalidTransaction::ExhaustsResources.into()));
		let selected = created(&both).expect("the first message fits");
		assert_eq!(selected, first);
		assert_ok!(check(bare(selected)));
		assert_eq!(System::block_size(), limit);
		frame_system::BlockSize::<Test>::put(limit - room + 1);
		assert!(created(&both).is_none());

		want_open(out_channel());
		let read = register_read(0);
		let mut mixed = first;
		mixed.registers.clone_from(&read.registers);
		let mixed_len = bare(mixed.clone()).encoded_size() as u32;
		frame_system::BlockSize::<Test>::put(limit - mixed_len + 1);
		assert_eq!(created(&mixed), Some(read.clone()));

		let mut inputs = InherentData::new();
		inputs.put_data(INHERENT_IDENTIFIER, &read).unwrap();
		let other = [0u8; 32];
		inputs.put_data(*b"other123", &other).unwrap();
		inputs.put_data(*b"other456", &()).unwrap();
		// Even an empty inherent input needs room for its extrinsic framing.
		let used = limit - bare(read.clone()).encoded_size() as u32 - other.len() as u32 - 2 * 32;
		frame_system::BlockSize::<Test>::put(used + 1);
		assert!(SpecMessaging::create_inherent(&inputs).is_none());
		frame_system::BlockSize::<Test>::put(used);
		assert_eq!(
			SpecMessaging::create_inherent(&inputs),
			Some(Call::enact_messages { data: read })
		);
	});
}

#[test]
fn integrity_bound_covers_encoded_channel_and_register_items() {
	use cumulus_primitives_spec_messaging::mmr::MAX_MMR_LEAF_COUNT;

	let payloads = vec![
		vec![0u8; MaxEncodedLeafSize::get() as usize];
		MaxInboundMessagesPerItem::get() as usize
	];
	let channel = (in_channel(), payloads);
	let leaves = MAX_MMR_LEAF_COUNT - 1;
	let frontier =
		MmrFrontier::from_parts(vec![Hash::default(); leaves.count_ones() as usize], leaves)
			.expect("one peak for each set bit");
	let read = (out_channel(), LossyRead { frontier, payloads: vec![open_register().encode()] });
	for registers in 0..=MaxTouchedStreams::get() {
		let channels = MaxTouchedStreams::get() - registers;
		let encoded = u64::from(channels) * channel.encoded_size() as u64 +
			u64::from(registers) * read.encoded_size() as u64;
		assert!(max_inherent_item_bytes::<Test>(channels, registers) >= encoded);
	}
}

#[test]
fn mixed_inherent_fits_the_weight_booked_for_its_bare_extrinsic() {
	use frame_support::dispatch::GetDispatchInfo;
	use frame_system::mocking::MockUncheckedExtrinsic;

	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		want_open(out_channel());
		let mut offered = channel_item(ch, vec![data(&[1]), data(b"a"), data(b"b")]);
		offered.registers = register_read(0).registers;
		assert_eq!(created(&offered), Some(offered.clone()));

		let xt = MockUncheckedExtrinsic::<Test>::new_bare(
			Call::<Test>::enact_messages { data: offered.clone() }.into(),
		);
		let weights = MockBlockWeights::get();
		let booked = frame_system::calculate_consumed_extrinsic_weight::<RuntimeCall>(
			&weights,
			&xt.get_dispatch_info(),
			xt.encoded_size(),
		);
		// Both streams belong to the same source.
		let needed = booked + Weight::from_parts(0, first_lift_bytes() + lift_len() as u64);
		let trimmed = [Weight::from_parts(1, 0), Weight::from_parts(0, 1)].map(|short| {
			frame_system::BlockWeight::<Test>::kill();
			System::register_extra_weight_unchecked(
				weights.max_block - needed + short,
				DispatchClass::Mandatory,
			);
			SpecMessaging::pre_inherents();
			created(&offered) != Some(offered.clone())
		});
		assert_eq!(trimmed, [true, true], "trim when ref time or proof size is one unit short");
	});
}

#[test]
fn create_inherent_counts_its_own_proof_size() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		want_open(out_channel());
		let payloads = vec![data(&[1]), data(&[1; 100]), data(&[2; 100])];
		let read = register_read(0);
		let max = <Test as frame_system::Config>::BlockWeights::get().max_block.proof_size();
		// What `data` takes of the block's proof: its lifts and encoded items, and the storage
		// proof the inherent is charged for.
		let needs = |data: &MessagingInherentData| {
			let streams = data.channels.len() + data.registers.len();
			enact_weight::<Test>(data).proof_size() +
				bare_extrinsic_len(data.encoded_size() as u64) +
				streams as u64 * first_lift_bytes()
		};
		let kept = |offered: &MessagingInherentData, left: u64| {
			frame_system::BlockWeight::<Test>::kill();
			System::register_extra_weight_unchecked(
				Weight::from_parts(0, max - left),
				DispatchClass::Mandatory,
			);
			SpecMessaging::pre_inherents();
			created(offered).unwrap_or_default()
		};

		let three = channel_item(ch, payloads.clone());
		let two = channel_item(ch, payloads[..2].to_vec());
		assert_eq!(kept(&three, needs(&three)), three);
		assert_eq!(kept(&three, needs(&three) - 1), two);
		assert_eq!(kept(&read, needs(&read)), read);
		assert_eq!(kept(&read, needs(&read) - 1), MessagingInherentData::default());
	});
}

#[test]
fn a_channel_item_that_fills_the_ref_time_leaves_room_for_the_register_read() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		want_open(out_channel());
		let payloads = vec![data(&[1]), data(b"a"), data(b"b"), data(b"c")];
		let mut offered = channel_item(ch, payloads.clone());
		offered.registers = register_read(0).registers;
		let channel_alone = enact_weight::<Test>(&channel_item(ch, payloads)).ref_time();
		let register_alone = enact_weight::<Test>(&register_read(0)).ref_time();
		let max = <Test as frame_system::Config>::BlockWeights::get().max_block.ref_time();
		// The block has room for the whole channel item, or for the register read, not both: a
		// backlogged channel offers that much in every block.
		frame_system::BlockWeight::<Test>::kill();
		System::register_extra_weight_unchecked(
			Weight::from_parts(
				max - inherent_overhead::<Test>().ref_time() - channel_alone.max(register_alone),
				0,
			),
			DispatchClass::Mandatory,
		);
		SpecMessaging::pre_inherents();
		let data = created(&offered).expect("something fits");
		// The register carries our flow-control grant: the sender stalls without it.
		assert!(!data.registers.is_empty(), "the register read is kept");
		assert!(enact_weight::<Test>(&data).ref_time() <= channel_alone.max(register_alone));
	});
}

#[test]
fn register_reads_share_slots_with_channels_and_reclaim_unused_slots() {
	new_test_ext().execute_with(|| {
		let read = register_read(0).registers.into_values().next().unwrap();
		let cap = MaxTouchedStreams::get() as usize;
		let mut offered = MessagingInherentData::default();
		for num in 0..cap as u16 {
			let out = OutChannelId { num, ..out_channel() };
			want_open(out);
			offered.registers.insert(out, read.clone());
			let ch = InChannelId { sender: ParaId::from(3000 + u32::from(num)), ..in_channel() };
			accept(ch);
			offered.channels.insert(ch, vec![data(&[1])]);
		}
		let mut read_channels = BTreeSet::new();
		for number in 1..=cap {
			System::set_block_number(number as u64);
			let selected = created(&offered).unwrap();
			assert_eq!(selected.registers.len(), cap / 2);
			assert_eq!(selected.channels.len(), cap - cap / 2);
			read_channels.extend(selected.registers.into_keys());
		}
		assert_eq!(read_channels.len(), cap, "registers rotate across blocks");

		offered.channels = BTreeMap::from([offered.channels.pop_first().unwrap()]);
		let selected = created(&offered).unwrap();
		assert_eq!(selected.channels, offered.channels);
		assert_eq!(selected.registers.len(), cap - 1);
	});
}

#[test]
fn registers_leave_a_new_source_slot_for_channels_in_a_nearly_full_bundle() {
	new_test_ext().execute_with(|| {
		let ch = InChannelId { sender: 3000u32.into(), ..in_channel() };
		accept(ch);
		fill_bundle_streams(MAX_COMMITMENT_ENTRIES - 1, |i| {
			(
				ParaId::from(5000 + i),
				StreamId::Channel { recipient: SelfParaId::get(), domain: 0, num: 0 },
			)
		});
		let new = out_channel();
		let existing = OutChannelId { recipient: 5000u32.into(), ..new };
		let read = register_read(0).registers.into_values().next().unwrap();
		let mut offered = channel_item(ch, vec![data(&[1])]);
		for id in [new, existing] {
			want_open(id);
			offered.registers.insert(id, read.clone());
		}
		let selected = created(&offered).unwrap();
		assert_eq!(selected.registers.into_keys().collect::<Vec<_>>(), vec![existing]);
		assert_eq!(selected.channels, offered.channels);

		offered.channels.clear();
		assert_eq!(created(&offered).unwrap().registers, offered.registers);
	});
}

#[test]
fn a_ref_time_trim_does_not_always_cut_the_same_channels() {
	new_test_ext().execute_with(|| {
		let channels: Vec<_> = (0..3)
			.map(|i| InChannelId { sender: ParaId::from(3000u32 + i), ..in_channel() })
			.collect();
		let mut offered = MessagingInherentData::default();
		for ch in &channels {
			accept(*ch);
			offered.channels.insert(*ch, vec![data(&[1]), data(b"a")]);
		}
		// Room for one channel item per block, in every block.
		let one = enact_weight::<Test>(&channel_item(channels[0], vec![data(&[1]), data(b"a")]));
		let max = <Test as frame_system::Config>::BlockWeights::get().max_block.ref_time();
		let mut served = BTreeSet::new();
		for n in 1..=6 {
			System::set_block_number(n);
			frame_system::BlockWeight::<Test>::kill();
			System::register_extra_weight_unchecked(
				Weight::from_parts(max - (inherent_overhead::<Test>() + one).ref_time(), 0),
				DispatchClass::Mandatory,
			);
			SpecMessaging::pre_inherents();
			let data = created(&offered).expect("one channel item fits");
			assert_eq!(data.channels.len(), 1);
			served.extend(data.channels.keys().copied());
		}
		assert_eq!(served.len(), 3, "every channel is served within six blocks");
	});
}

#[test]
fn enact_rejects_items_the_watching_rule_excludes() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		assert_ok!(SpecMessaging::accept_open_channel(
			RuntimeOrigin::root(),
			ch.sender,
			ch.domain,
			ch.num,
			MaxEncodedLeafSize::get()
		));
		let first_leaf = MessagingInherentData {
			channels: BTreeMap::from([(ch, vec![ChannelMessage::Data(vec![1]).encode()])]),
			..Default::default()
		};

		// A full delivery queue drops the channel from consumption.
		READY_PAGES.with(|p| p.set(MaxQueueFootprint::get()));
		assert!(SpecMessaging::consumed_streams().channels.is_empty());
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), first_leaf.clone()),
			Error::<Test>::NotAdmitted
		);
		READY_PAGES.with(|p| p.set(0));
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), first_leaf));

		let out = out_channel();
		let root = RuntimeOrigin::root;
		assert_ok!(SpecMessaging::open_channel(root(), out.recipient, out.domain, out.num));
		assert_ok!(SpecMessaging::force_close(root(), out.recipient, out.domain, out.num));
		roll_one_block();
		let read = next_register(out, &mut MmrFrontier::new(), open_register());
		assert_eq!(created(&read), None);
		assert_noop!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), read),
			Error::<Test>::UnknownChannel
		);
	});
}

fn channel_item(ch: InChannelId, payloads: Vec<Vec<u8>>) -> MessagingInherentData {
	MessagingInherentData { channels: BTreeMap::from([(ch, payloads)]), ..Default::default() }
}

fn accept(ch: InChannelId) {
	accept_with_size(ch, MaxEncodedLeafSize::get());
}

fn accept_with_size(ch: InChannelId, max_message_size: u32) {
	assert_ok!(SpecMessaging::accept_open_channel(
		RuntimeOrigin::root(),
		ch.sender,
		ch.domain,
		ch.num,
		max_message_size
	));
}

fn data(bytes: &[u8]) -> Vec<u8> {
	ChannelMessage::Data(bytes.to_vec()).encode()
}

fn opened(ch: OutChannelId, max_message_size: u32) {
	OutChannels::<Test>::insert(
		ch,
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

#[test]
fn channel_consumption_records_its_interval_and_resumes_next_block() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(ch, vec![data(&[1])])
		));
		let first = interval_of(ch.sender, ch.sender_data_stream(SELF_PARA.into()).1);
		assert_eq!(first.start, MmrFrontier::new().root());
		assert_eq!(first.end.leaf_count(), 1);

		roll_one_block();
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(ch, vec![data(b"a"), data(b"b")])
		));
		let second = interval_of(ch.sender, ch.sender_data_stream(SELF_PARA.into()).1);
		assert_eq!(second.start, first.end.root());
		assert_eq!(second.end.leaf_count(), 3);
		assert_eq!(
			InChannels::<Test>::get(ch.queue(), ch.num.to_be_bytes()).unwrap().frontier,
			second.end
		);
	});
}

#[test]
fn strict_on_import_rejects_bad_items() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		let enact = |data| SpecMessaging::enact_messages(RuntimeOrigin::none(), data);

		// Never accepted, so not consumed.
		assert_err!(enact(channel_item(ch, vec![data(&[1])])), Error::<Test>::NotAdmitted);
		roll_one_block();
		accept(ch);
		assert_err!(enact(channel_item(ch, vec![])), Error::<Test>::EmptyItem);
		roll_one_block();
		let too_many = vec![data(&[1]); MaxInboundMessagesPerItem::get() as usize + 1];
		assert_err!(enact(channel_item(ch, too_many)), Error::<Test>::TooManyInboundMessages);

		roll_one_block();
		assert_ok!(enact(channel_item(ch, vec![data(&[1])])));
		assert_err!(enact(MessagingInherentData::default()), Error::<Test>::AlreadyEnacted);
	});
}

#[test]
fn too_many_touched_streams_is_rejected() {
	new_test_ext().execute_with(|| {
		let max = MaxTouchedStreams::get() as u16;
		let read =
			|| LossyRead { frontier: MmrFrontier::new(), payloads: vec![open_register().encode()] };
		let mut data = MessagingInherentData::default();
		for num in 0..=max {
			let ch = OutChannelId { recipient: src(), domain: 0, num };
			want_open(ch);
			data.registers.insert(ch, read());
		}
		let mut inherent = InherentData::new();
		inherent.put_data(INHERENT_IDENTIFIER, &data).unwrap();
		let Some(Call::enact_messages { data: trimmed }) =
			SpecMessaging::create_inherent(&inherent)
		else {
			panic!("expected an inherent");
		};
		assert_eq!(trimmed.registers.len(), max as usize);

		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), data),
			Error::<Test>::TooManyStreams
		);
	});
}

#[test]
fn a_new_source_over_the_commitment_cap_is_rejected() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		SpecMessaging::roll_over();
		fill_bundle_streams(polkadot_primitives::v9::MAX_COMMITMENT_ENTRIES, |i| {
			(
				ParaId::from(5000 + i),
				StreamId::Channel { recipient: SelfParaId::get(), domain: 0, num: 0 },
			)
		});

		let mut inherent = InherentData::new();
		inherent
			.put_data(INHERENT_IDENTIFIER, &channel_item(ch, vec![data(&[1])]))
			.unwrap();
		assert!(SpecMessaging::create_inherent(&inherent).is_none());
		assert_err!(
			SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				channel_item(ch, vec![data(&[1])])
			),
			Error::<Test>::MaxCommitmentEntriesExceeded
		);
	});
}

#[test]
fn a_new_stream_over_the_bundle_bound_is_refused() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		SpecMessaging::roll_over();
		fill_bundle_to_bound(0);

		let mut inherent = InherentData::new();
		inherent
			.put_data(INHERENT_IDENTIFIER, &channel_item(ch, vec![data(&[1])]))
			.unwrap();
		assert!(SpecMessaging::create_inherent(&inherent).is_none());
		assert_err!(
			SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				channel_item(ch, vec![data(&[1])])
			),
			Error::<Test>::TooManyStreams
		);
	});
}

#[test]
fn a_stream_already_in_a_full_bundle_is_still_accepted() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		SpecMessaging::roll_over();
		fill_bundle_to_bound(1);
		let stream = ch.sender_data_stream(SelfParaId::get());
		BundleStreams::<Test>::mutate(|set| {
			set.try_insert(stream).unwrap();
		});
		assert_eq!(BundleStreams::<Test>::get().len() as u32, MaxBundleStreams::get());

		let mut inherent = InherentData::new();
		inherent
			.put_data(INHERENT_IDENTIFIER, &channel_item(ch, vec![data(&[1])]))
			.unwrap();
		assert!(SpecMessaging::create_inherent(&inherent).is_some());
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(ch, vec![data(&[1])])
		));
		assert_eq!(BundleStreams::<Test>::get().len() as u32, MaxBundleStreams::get());
	});
}

#[test]
fn inbound_data_must_fit_the_size_advertised_at_acceptance() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		let at_limit = data(&[0; 8]);
		let over_limit = data(&[0; 9]);
		accept_with_size(ch, at_limit.len() as u32);

		let offered = channel_item(ch, vec![at_limit.clone(), over_limit.clone()]);
		let admitted = channel_item(ch, vec![at_limit]);
		assert_eq!(created(&offered), Some(admitted.clone()));
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), offered),
			Error::<Test>::NotAdmitted
		);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), admitted));
		assert_eq!(
			InChannels::<Test>::get(ch.queue(), ch.num.to_be_bytes())
				.expect("accepted lane; qed")
				.frontier
				.leaf_count(),
			1
		);

		// Raising the size admits the previously oversize leaf in the next block.
		roll_one_block();
		assert_ok!(SpecMessaging::raise_max_message_size(
			RuntimeOrigin::root(),
			ch.sender,
			ch.domain,
			ch.num,
			over_limit.len() as u32,
		));
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(ch, vec![over_limit])
		));
		assert_eq!(
			InChannels::<Test>::get(ch.queue(), ch.num.to_be_bytes())
				.expect("accepted lane; qed")
				.frontier
				.leaf_count(),
			2
		);
	});
}

#[test]
fn accept_and_raise_enforce_size_bounds_and_open_status() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		let root = RuntimeOrigin::root;
		let leaf_cap = MaxEncodedLeafSize::get();

		// Accept checks `MaxEncodedLeafSize` (bounded by queue and protocol caps via
		// integrity_test).
		assert_noop!(
			SpecMessaging::accept_open_channel(root(), ch.sender, ch.domain, ch.num, leaf_cap + 1),
			Error::<Test>::MessageTooBig
		);
		assert_ok!(SpecMessaging::accept_open_channel(root(), ch.sender, ch.domain, ch.num, 64));
		assert_eq!(
			published_registers(ch),
			[Register {
				status: RegisterStatus::Open { max_message_size: 64 },
				up_to: MessagePosition(0)
			}]
		);

		// Raise checks origin, unknown lane, upper bound, and non-decreasing rule.
		roll_one_block();
		assert_err!(
			SpecMessaging::raise_max_message_size(
				RuntimeOrigin::signed(1),
				ch.sender,
				ch.domain,
				ch.num,
				64
			),
			sp_runtime::DispatchError::BadOrigin
		);
		assert_noop!(
			SpecMessaging::raise_max_message_size(root(), ch.sender, ch.domain, ch.num + 1, 64),
			Error::<Test>::UnknownChannel
		);
		assert_noop!(
			SpecMessaging::raise_max_message_size(
				root(),
				ch.sender,
				ch.domain,
				ch.num,
				leaf_cap + 1
			),
			Error::<Test>::MessageTooBig
		);
		assert_noop!(
			SpecMessaging::raise_max_message_size(root(), ch.sender, ch.domain, ch.num, 63),
			Error::<Test>::MaxMessageSizeDecreased
		);

		// Equal size is a no-op: no pending publish, no event, and no duplicate register.
		System::reset_events();
		assert_ok!(SpecMessaging::raise_max_message_size(root(), ch.sender, ch.domain, ch.num, 64));
		assert!(!PendingRegisterPublishes::<Test>::get().contains(&ch));
		assert!(System::events().is_empty());
		assert!(published_registers(ch).is_empty());

		// Larger size publishes the new `Open` register and emits an event.
		roll_one_block();
		System::reset_events();
		assert_ok!(SpecMessaging::raise_max_message_size(
			root(),
			ch.sender,
			ch.domain,
			ch.num,
			leaf_cap
		));
		assert!(System::events().iter().any(|r| {
			r.event ==
				RuntimeEvent::SpecMessaging(Event::InboundMaxMessageSizeRaised {
					channel: ch,
					max_message_size: leaf_cap,
				})
		}));
		assert_eq!(
			published_registers(ch),
			[Register {
				status: RegisterStatus::Open { max_message_size: leaf_cap },
				up_to: MessagePosition(0),
			}]
		);

		// Raising fails once the lane is Closing or Closed.
		roll_one_block();
		assert_ok!(SpecMessaging::close_inbound_channel(root(), ch.sender, ch.domain, ch.num));
		assert_noop!(
			SpecMessaging::raise_max_message_size(root(), ch.sender, ch.domain, ch.num, leaf_cap),
			Error::<Test>::AlreadyClosed
		);
		assert_ok!(SpecMessaging::force_close_inbound(root(), ch.sender, ch.domain, ch.num));
		assert_noop!(
			SpecMessaging::raise_max_message_size(root(), ch.sender, ch.domain, ch.num, leaf_cap),
			Error::<Test>::AlreadyClosed
		);
	});
}

#[test]
fn a_send_over_the_peers_max_message_size_is_refused() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		opened(ch, 10);
		// `Data` framing takes 2 bytes here, so 8 bytes of data fill the limit exactly.
		assert_ok!(SpecMessaging::send(ch, vec![0; 8]));
		assert_err!(SpecMessaging::send(ch, vec![0; 9]), Error::<Test>::MessageTooBig);
	});
}

#[test]
fn a_data_leaf_at_max_msg_len_is_the_largest_sendable() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		// A peer limit past `MaxEncodedLeafSize`, so the pallet's own bound decides.
		opened(ch, 4 * MaxEncodedLeafSize::get());
		// The bound is on the encoded leaf: at this size, a variant byte and a 2-byte compact
		// length.
		let max = MaxEncodedLeafSize::get() as usize;
		assert_err!(SpecMessaging::send(ch, vec![0; max - 2]), Error::<Test>::MessageTooBig);
		assert_ok!(SpecMessaging::send(ch, vec![0; max - 3]));
	});
}

fn published_registers(ch: InChannelId) -> Vec<Register> {
	SpecMessaging::commit_streams_root();
	sent_on(ch.ack_stream())
		.iter()
		.map(|leaf| Register::decode_all(&mut &leaf[..]).expect("ACK leaf encodes a register"))
		.collect()
}

#[test]
fn the_receiver_publishes_its_status_and_consumed_position_on_the_ack_stream() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		let open = RegisterStatus::Open { max_message_size: MaxEncodedLeafSize::get() };
		accept(ch);
		assert_eq!(published_registers(ch), [Register { status: open, up_to: MessagePosition(0) }]);

		roll_one_block();
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(ch, vec![data(b"first")])
		));
		assert_eq!(published_registers(ch), [Register { status: open, up_to: MessagePosition(1) }]);

		roll_one_block();
		assert_ok!(SpecMessaging::close_inbound_channel(
			RuntimeOrigin::root(),
			ch.sender,
			ch.domain,
			ch.num
		));
		assert_eq!(
			published_registers(ch),
			[Register { status: RegisterStatus::Closing, up_to: MessagePosition(1) }]
		);

		roll_one_block();
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(ch, vec![ChannelMessage::Close.encode()])
		));
		assert_eq!(
			published_registers(ch),
			[Register { status: RegisterStatus::Closed, up_to: MessagePosition(2) }]
		);

		roll_one_block();
		assert!(published_registers(ch).is_empty());

		roll_one_block();
		assert_err!(
			SpecMessaging::force_close_inbound(RuntimeOrigin::root(), ch.sender, ch.domain, ch.num),
			Error::<Test>::UnknownChannel
		);
		assert!(published_registers(ch).is_empty());
	});
}

#[test]
fn force_close_publishes_only_the_consumed_prefix() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		let first = data(b"consumed");
		let offered = channel_item(ch, vec![first.clone(), data(b"unread")]);
		READY_PAGES.with(|pages| pages.set(MaxQueueFootprint::get() - 1));
		let admitted = created(&offered).expect("one leaf fits the queue");
		assert_eq!(admitted, channel_item(ch, vec![first]));
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), admitted));
		roll_one_block();
		assert_ok!(SpecMessaging::force_close_inbound(
			RuntimeOrigin::root(),
			ch.sender,
			ch.domain,
			ch.num
		));
		assert_eq!(
			published_registers(ch),
			[Register { status: RegisterStatus::Closed, up_to: MessagePosition(1) }]
		);
	});
}

#[test]
fn a_closing_register_requests_one_close_marker() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let request = Register { up_to: MessagePosition(0), status: RegisterStatus::Closing };
		let read = LossyRead { frontier: MmrFrontier::new(), payloads: vec![request.encode()] };
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			registers(ch, read.clone())
		));
		assert_err!(
			SpecMessaging::close_channel(RuntimeOrigin::root(), ch.recipient, ch.domain, ch.num),
			Error::<Test>::AlreadyClosed
		);
		assert_eq!(sent_on(ch.data_stream()), vec![ChannelMessage::Close.encode()]);
		roll_one_block();
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), registers(ch, read)),
			Error::<Test>::NotAdmitted
		);
		assert_err!(SpecMessaging::send(ch, vec![0]), Error::<Test>::NotOpen);
	});
}

#[test]
fn a_closing_lane_rejects_an_open_register_and_still_accepts_its_final_ack() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let mut frontier = MmrFrontier::new();
		let closing = Register { status: RegisterStatus::Closing, up_to: MessagePosition(0) };
		let read = next_register(ch, &mut frontier, closing);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
		assert_eq!(sent_on(ch.data_stream()), vec![ChannelMessage::Close.encode()]);

		roll_one_block();
		let reopened = next_register(
			ch,
			&mut frontier,
			Register {
				status: RegisterStatus::Open { max_message_size: MaxEncodedLeafSize::get() },
				up_to: MessagePosition(0),
			},
		);
		assert_eq!(created(&reopened), None);
		assert_err!(
			SpecMessaging::enact_messages(RuntimeOrigin::none(), reopened),
			Error::<Test>::BadRegister
		);
		assert_eq!(SpecMessaging::consumed_streams().registers[&ch], MessagePosition(1));
		let closed = Register { status: RegisterStatus::Closed, up_to: MessagePosition(1) };
		let final_ack = next_register(ch, &mut frontier, closed);
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), final_ack));
		assert!(!SpecMessaging::outbound_up_to().contains_key(&ch));
		assert!(!SpecMessaging::consumed_streams().registers.contains_key(&ch));
	});
}

#[test]
fn a_forged_register_position_lifts_to_no_committed_root() {
	new_test_ext().execute_with(|| {
		let ch = out_channel();
		want_open(ch);
		let (peer, ack) = ch.peer_ack_stream(SELF_PARA.into());

		// The peer's `Ack` stream holds three registers, committed under its `StreamsRoot`.
		let register = open_register().encode();
		let mut before_head = MmrFrontier::new();
		for _ in 0..2 {
			before_head.append(leaf_hash_with_version(LEAF_VERSION, &register));
		}
		let mut head = before_head.clone();
		head.append(leaf_hash_with_version(LEAF_VERSION, &register));
		let entries = BTreeMap::from([(ack, head.root().0)]);
		let (committed, tree_proof) = gen_stream_proof(&entries, ack).unwrap();
		let lift = RequiresLift {
			advances: Vec::new(),
			extension: MmrExtensionProof::identity(&head),
			tree_proof,
		};

		let read = |frontier: MmrFrontier| {
			roll_one_block();
			let read = LossyRead { frontier, payloads: vec![register.clone()] };
			assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), registers(ch, read)));
			let streams = SpecMessaging::consumption_record().entries[&peer]
				.iter()
				.map(|(stream, interval)| (*stream, vec![interval.clone()]))
				.collect();
			build_requires_entry(&streams, &[lift.clone()])
		};

		// The true position lifts.
		assert_eq!(read(before_head.clone()), Ok(committed));
		// The same peaks fit position `2^47`. The runtime cannot tell, since it never sees the
		// peer's count, and applies the read. The lift rejects it, so no candidate carrying this
		// block can be backed.
		let forged = MmrFrontier::from_parts(before_head.peaks().to_vec(), 1 << 47).unwrap();
		assert_ne!(read(forged), Ok(committed));
		let applied = OutChannels::<Test>::get(ch).unwrap().register.unwrap();
		assert_eq!(applied.position, MessagePosition(1 << 47));
	});
}

#[test]
fn enact_charges_one_footprint_query_per_channel_item() {
	use crate::weights::WeightInfo as _;
	type W = ();

	let footprint = MockQueueFootprint::ready_pages_weight();
	assert!(footprint.all_gt(Weight::zero()));
	let mut two = MessagingInherentData::default();
	for num in 0..2 {
		two.channels
			.insert(InChannelId { num, ..in_channel() }, vec![Vec::new(), Vec::new()]);
	}
	let without = W::enact_channels(2)
		.saturating_add(W::enact_payloads(2).saturating_sub(W::enact_payloads(0)))
		.saturating_add(commit_weight::<Test>(0, 2));
	assert_eq!(enact_weight::<Test>(&two), without.saturating_add(footprint.saturating_mul(2)));
}

#[test]
fn enact_and_commit_weights_charge_the_fixed_cost_once() {
	use crate::weights::WeightInfo as _;
	type W = ();

	let publish = commit_weight::<Test>(0, 1);
	assert!(publish.all_gte(W::commit_publishes(1)));
	assert!(publish.all_gte(W::commit_retires(1)));
	let base = W::commit_sends(0).max(W::commit_publishes(0)).max(W::commit_retires(0));
	assert_eq!(commit_weight::<Test>(0, 0), base);
	let send = W::commit_sends(1).saturating_sub(W::commit_sends(0));
	assert_eq!(commit_weight::<Test>(1, 0), base.saturating_add(send));
	assert_eq!(commit_weight::<Test>(1, 1), publish.saturating_add(send));

	let channel_only = MessagingInherentData {
		channels: BTreeMap::from([(in_channel(), vec![Vec::new()])]),
		..Default::default()
	};
	let footprint = MockQueueFootprint::ready_pages_weight();
	assert_eq!(
		enact_weight::<Test>(&channel_only),
		W::enact_channels(1)
			.saturating_add(footprint)
			.saturating_add(commit_weight::<Test>(0, 1))
	);

	let mut registers_only = MessagingInherentData::default();
	registers_only.registers.insert(out_channel(), LossyRead::default());
	assert_eq!(
		enact_weight::<Test>(&registers_only),
		W::enact_registers(1).saturating_add(commit_weight::<Test>(1, 0))
	);
}

#[test]
fn the_queue_cap_cuts_the_admitted_payloads_after_each_item() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		let payloads = vec![data(b"a"), data(b"b"), data(b"c"), data(b"d")];
		let item = channel_item(ch, payloads.clone());

		for j in 1..MaxQueueFootprint::get() {
			READY_PAGES.with(|p| p.set(MaxQueueFootprint::get() - j));
			let kept = created(&item).unwrap().channels.remove(&ch).unwrap();
			assert_eq!(kept, payloads[..j as usize]);
			assert_err!(
				SpecMessaging::enact_messages(RuntimeOrigin::none(), item.clone()),
				Error::<Test>::NotAdmitted
			);
			assert_ok!(SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				channel_item(ch, kept)
			));
			roll_one_block();
		}
	});
}

fn check_saturated_block(ordinary_first: bool) {
	new_test_ext().execute_with(|| {
		let mut inherent = MessagingInherentData::default();
		let mut leaves = BTreeMap::<StreamId, Vec<Vec<u8>>>::new();
		let open = RegisterStatus::Open { max_message_size: MaxEncodedLeafSize::get() };
		let closing = Register { up_to: MessagePosition(0), status: RegisterStatus::Closing };
		for i in 0..MaxTouchedStreams::get() / 2 {
			let out = OutChannelId { recipient: ParaId::from(4000 + i), ..out_channel() };
			want_open(out);
			let read = LossyRead { frontier: MmrFrontier::new(), payloads: vec![closing.encode()] };
			inherent.registers.insert(out, read);
			leaves.insert(out.data_stream(), vec![ChannelMessage::Close.encode()]);

			let ch = InChannelId { sender: ParaId::from(3000 + i), ..in_channel() };
			accept(ch);
			inherent.channels.insert(ch, vec![data(b"m")]);
			leaves.insert(
				ch.ack_stream(),
				vec![Register { up_to: MessagePosition(1), status: open }.encode()],
			);
		}
		for i in 0..=MaxSendsPerBlock::get() {
			let ch = InChannelId { sender: ParaId::from(5000 + i), ..in_channel() };
			accept(ch);
			leaves.insert(
				ch.ack_stream(),
				vec![Register { up_to: MessagePosition(0), status: open }.encode()],
			);
		}

		let mut fill_ordinary = || {
			for i in 0..MaxSendsPerBlock::get() {
				let stream = stream((i / MaxMessagesPerBlock::get()) as u16);
				let payload = i.encode();
				assert_ok!(SpecMessaging::append_to_stream(stream, payload.clone()));
				leaves.entry(stream).or_default().push(payload);
			}
		};
		if ordinary_first {
			fill_ordinary();
		}
		assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), inherent));
		if !ordinary_first {
			assert_eq!(SendsThisBlock::<Test>::get(), 0);
			fill_ordinary();
		}
		let out = out_channel();
		want_open(out);
		assert_err!(
			SpecMessaging::close_channel(RuntimeOrigin::root(), out.recipient, out.domain, out.num),
			Error::<Test>::TooManySends
		);
		SpecMessaging::commit_streams_root();
		assert_eq!(SendsThisBlock::<Test>::get(), MaxSendsPerBlock::get());
		assert!(PendingRegisterPublishes::<Test>::get().is_empty());
		assert_eq!(
			SpecMessaging::outbound_messages(),
			leaves.clone().into_iter().collect::<Vec<_>>()
		);

		roll_one_block();
		let drained: usize = leaves.values().map(Vec::len).sum();
		assert_eq!(RolledOver::<Test>::get(), Some((System::block_number(), drained as u32)));
		assert_eq!(SendsThisBlock::<Test>::get(), 0);
		for (stream, payloads) in leaves {
			let mut frontier = MmrFrontier::new();
			for payload in payloads {
				frontier.append(leaf_hash_with_version(LEAF_VERSION, &payload));
			}
			assert_eq!(OutboundFrontier::<Test>::get(stream), frontier);
		}
	});
}

#[test]
fn a_full_ordinary_quota_still_publishes_closes_and_registers() {
	check_saturated_block(true);
}

#[test]
fn inherent_closes_leave_the_full_ordinary_quota_available() {
	check_saturated_block(false);
}

mod xcm_layer {
	use super::*;

	use ::xcm::{
		latest::{
			send_xcm, Instruction::ClearOrigin, Junction::Parachain, Location, SendError, SendXcm,
			Xcm,
		},
		VersionedLocation, VersionedXcm,
	};
	use sp_runtime::FixedU128;
	use xcm_builder::InspectMessageQueues;

	fn sibling() -> Location {
		Location::new(1, [Parachain(u32::from(out_channel().recipient))])
	}

	fn xcm() -> Xcm<()> {
		Xcm(vec![ClearOrigin])
	}

	fn xcm_in() -> InChannelId {
		InChannelId { sender: src(), domain: 0, num: 0 }
	}

	/// The outbound XCM channel to the peer, open with credit.
	fn open_xcm_channel() {
		opened(SpecMessaging::outbound_xcm_lane(out_channel().recipient), 1024);
	}

	/// `validate` declined: it says `NotApplicable` and hands both arguments back.
	fn declines(dest: Location) {
		let (mut d, mut m) = (Some(dest.clone()), Some(xcm()));
		assert!(matches!(Router::validate(&mut d, &mut m), Err(SendError::NotApplicable)));
		assert_eq!((d, m), (Some(dest), Some(xcm())));
	}

	#[test]
	fn xcm_channel_data_is_enqueued_under_its_channel() {
		new_test_ext().execute_with(|| {
			let ch = xcm_in();
			accept(ch);
			let payloads = vec![data(b"xcm-1"), data(b"xcm-2")];
			assert_ok!(SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				channel_item(ch, payloads)
			));
			// Payloads retain their stream order.
			assert_eq!(
				Enqueued::get(),
				vec![(ch.queue(), b"xcm-1".to_vec()), (ch.queue(), b"xcm-2".to_vec())]
			);
		});
	}

	#[test]
	fn the_xcm_handler_refuses_other_domains_at_acceptance() {
		new_test_ext().execute_with(|| {
			for (domain, num) in [(1, 0), (1, 1)] {
				let ch = InChannelId { sender: src(), domain, num };
				assert_err!(
					SpecMessaging::accept_open_channel(
						RuntimeOrigin::root(),
						ch.sender,
						domain,
						num,
						MaxEncodedLeafSize::get()
					),
					Error::<Test>::UnsupportedLane
				);
				assert!(!InChannels::<Test>::contains_key(ch.queue(), ch.num.to_be_bytes()));
				assert!(!PendingRegisterPublishes::<Test>::get().contains(&ch));
			}
		});
	}

	#[test]
	#[cfg_attr(debug_assertions, should_panic(expected = "spec-msg XCM payload exceeds"))]
	fn an_xcm_payload_over_the_queue_bound_is_dropped_defensively() {
		new_test_ext().execute_with(|| {
			let ch = xcm_in();
			accept(ch);
			// Within the pallet's `MaxEncodedLeafSize`, over the queue's `MaxMessageLen`.
			QueueMaxLen::set(512);
			assert_ok!(SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				channel_item(ch, vec![data(&[0u8; 600])]),
			));
			assert!(Enqueued::get().is_empty());
		});
	}

	#[test]
	fn enact_weight_includes_the_data_handlers_weight() {
		use crate::{OnSpecMsgData, WeightInfo};
		new_test_ext().execute_with(|| {
			let ch = xcm_in();
			let (small, big) = (data(b"a"), data(&[0u8; 500]));
			let (small_len, big_len) = (small.len() as u32, big.len() as u32);
			let weight = |payload| crate::enact_weight::<Test>(&channel_item(ch, vec![payload]));

			// One channel and one payload each, so the weights differ in the bytes and the
			// handler's share.
			let handler =
				|len| <<Test as Config>::DataHandler as OnSpecMsgData>::on_data_weight(len);
			let bytes = |len| <() as WeightInfo>::enact_bytes(len);
			assert_eq!(
				weight(big) - weight(small),
				bytes(big_len) - bytes(small_len) + handler(big_len) - handler(small_len)
			);
			assert_eq!(
				handler(big_len) - handler(small_len),
				Weight::from_parts(u64::from(big_len - small_len), 0)
			);
		});
	}

	#[test]
	fn a_full_delivery_queue_stops_consuming_its_channel() {
		new_test_ext().execute_with(|| {
			let ch = xcm_in();
			accept(ch);
			assert!(SpecMessaging::consumed_streams().channels.contains_key(&ch));
			READY_PAGES.with(|p| p.set(MaxQueueFootprint::get()));
			assert!(!SpecMessaging::consumed_streams().channels.contains_key(&ch));
		});
	}

	#[test]
	fn integrity_rejects_a_data_handler_smaller_than_max_msg_len() {
		new_test_ext().execute_with(|| {
			QueueMaxLen::set(MaxEncodedLeafSize::get());
			<SpecMessaging as frame_support::traits::Hooks<u64>>::integrity_test();
		});
	}

	#[test]
	#[should_panic(expected = "data handler's `max_len`")]
	fn integrity_fails_when_the_queue_cannot_hold_max_msg_len() {
		new_test_ext().execute_with(|| {
			QueueMaxLen::set(MaxEncodedLeafSize::get() - 1);
			<SpecMessaging as frame_support::traits::Hooks<u64>>::integrity_test();
		});
	}

	#[test]
	#[should_panic(expected = "the messaging inherent the caps allow")]
	fn integrity_fails_when_the_caps_allow_an_inherent_over_the_block() {
		new_test_ext().execute_with(|| {
			// A full inherent then charges more proof than the mock block holds.
			let payloads = MaxTouchedStreams::get() * MaxInboundMessagesPerItem::get();
			let max = <Test as frame_system::Config>::BlockWeights::get().max_block;
			EnqueueProof::set(max.proof_size() / u64::from(payloads) + 1);
			<SpecMessaging as frame_support::traits::Hooks<u64>>::integrity_test();
		});
	}

	#[test]
	fn hrmp_closing_needs_an_open_xcm_channel() {
		new_test_ext().execute_with(|| {
			let peer = out_channel().recipient;
			assert_err!(
				SpecMessaging::set_hrmp_closing(RuntimeOrigin::root(), peer),
				Error::<Test>::NotOpen
			);
			open_xcm_channel();
			assert!(SpecMessaging::set_hrmp_closing(RuntimeOrigin::signed(1), peer).is_err());

			// Setting and clearing are idempotent.
			for _ in 0..2 {
				assert_ok!(SpecMessaging::set_hrmp_closing(RuntimeOrigin::root(), peer));
				assert!(HrmpClosing::<Test>::contains_key(peer));
			}
			for _ in 0..2 {
				assert_ok!(SpecMessaging::clear_hrmp_closing(RuntimeOrigin::root(), peer));
				assert!(!HrmpClosing::<Test>::contains_key(peer));
			}
		});
	}

	#[test]
	fn pausing_a_sender_and_domain_covers_all_its_lanes() {
		use frame_support::traits::QueuePausedQuery;
		new_test_ext().execute_with(|| {
			let channel = xcm_in();
			let successor = InChannelId { num: channel.num + 1, ..channel };
			let other = InChannelId { sender: 701u32.into(), ..channel };
			let (sender, domain) = (channel.sender, channel.domain);
			assert!(SpecMessaging::pause_inbound_channel(RuntimeOrigin::signed(1), sender, domain)
				.is_err());
			assert!(SpecMessaging::resume_inbound_channel(
				RuntimeOrigin::signed(1),
				sender,
				domain
			)
			.is_err());
			assert!(!SpecMessaging::is_paused(&channel.queue()));

			// Pausing and resuming are idempotent.
			for _ in 0..2 {
				assert_ok!(SpecMessaging::pause_inbound_channel(
					RuntimeOrigin::root(),
					sender,
					domain
				));
				assert!(PausedInbound::<Test>::contains_key(channel.queue()));
				assert!(SpecMessaging::is_paused(&channel.queue()));
				assert!(SpecMessaging::is_paused(&successor.queue()));
				assert!(!SpecMessaging::is_paused(&other.queue()));
			}
			for _ in 0..2 {
				assert_ok!(SpecMessaging::resume_inbound_channel(
					RuntimeOrigin::root(),
					sender,
					domain
				));
				assert!(!SpecMessaging::is_paused(&channel.queue()));
			}
		});
	}

	#[test]
	fn other_destinations_are_not_applicable() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			declines(Location::parent());
			declines(Location::new(1, [Parachain(1), Parachain(2)]));
		});
	}

	#[test]
	fn hrmp_wins_while_it_exists() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			for state in [HrmpChannel::Ready, HrmpChannel::Full] {
				HrmpState::set(state);
				declines(sibling());
			}
		});
	}

	#[test]
	fn without_an_open_spec_msg_channel_it_falls_through() {
		new_test_ext().execute_with(|| {
			declines(sibling());
			// Wanted, but the peer has not accepted yet.
			want_open(SpecMessaging::outbound_xcm_lane(out_channel().recipient));
			declines(sibling());
		});
	}

	#[cfg(feature = "runtime-benchmarks")]
	#[test]
	fn benchmark_setup_routes_xcm_over_spec_msg() {
		use polkadot_runtime_parachains::EnsureForParachain;

		new_test_ext().execute_with(|| {
			SpecMessaging::ensure(xcm_out().recipient);
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(
				sent_on(xcm_out().data_stream()),
				vec![ChannelMessage::Data(VersionedXcm::<()>::from(xcm()).encode()).encode()]
			);
		});
	}

	#[test]
	fn the_router_switches_to_the_newest_lane_and_waits_for_its_open_and_credit() {
		new_test_ext().execute_with(|| {
			let first = xcm_out();
			let next = OutChannelId { num: 1, ..first };
			let root = RuntimeOrigin::root();
			let encoded = ChannelMessage::Data(VersionedXcm::<()>::from(xcm()).encode()).encode();

			assert_ok!(SpecMessaging::open_channel(root.clone(), first.recipient, 0, 0));
			assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), register_read(0)));
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_err!(
				SpecMessaging::open_channel(root.clone(), first.recipient, 0, 0),
				Error::<Test>::UnexpectedLaneNumber
			);

			// Opening lane 1 closes lane 0 and moves the router to lane 1; until B's `Open`
			// arrives on lane 1, the router declines sends instead of writing to lane 0.
			assert_ok!(SpecMessaging::open_channel(root, first.recipient, 0, 1));
			assert_eq!(SpecMessaging::outbound_xcm_lane(first.recipient), next);
			assert_eq!(
				sent_on(first.data_stream()),
				vec![encoded.clone(), ChannelMessage::Close.encode()]
			);
			declines(sibling());

			roll_one_block();
			declines(sibling());
			assert_ok!(SpecMessaging::enact_messages(
				RuntimeOrigin::none(),
				registers(
					next,
					LossyRead {
						frontier: MmrFrontier::new(),
						payloads: vec![open_register().encode()]
					}
				)
			));
			for _ in 0..MaxInFlight::get() {
				assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			}
			assert_eq!(sent_on(next.data_stream()).len(), MaxInFlight::get() as usize);
			assert!(sent_on(first.data_stream()).is_empty());
			assert!(matches!(send_xcm::<Router>(sibling(), xcm()), Err(SendError::Transport(_))));
		});
	}

	#[test]
	fn xcm_goes_over_the_open_channel_and_dry_runs_see_it() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			let encoded = VersionedXcm::<()>::from(xcm()).encode();
			let (message_id, _) = send_xcm::<Router>(sibling(), xcm()).unwrap();
			assert_eq!(message_id, sp_io::hashing::blake2_256(&encoded));
			System::assert_has_event(
				Event::<Test>::XcmSent {
					channel: xcm_out(),
					position: MessagePosition(0),
					message_id,
				}
				.into(),
			);

			// The leaf is the `VersionedXcm`, bare, as `Data` on the XCM channel.
			let sent =
				sent_on(SpecMessaging::outbound_xcm_lane(out_channel().recipient).data_stream());
			assert_eq!(sent.last(), Some(&ChannelMessage::Data(encoded).encode()));
			assert_eq!(
				Router::get_messages(),
				vec![(VersionedLocation::from(sibling()), vec![VersionedXcm::from(xcm())])]
			);
			Router::clear_messages();
			assert!(Router::get_messages().is_empty());
		});
	}

	fn expected_delivery_weight(len: u32) -> Weight {
		SpecMessaging::send_weight(xcm_out(), len) +
			<<Test as Config>::WeightInfo as WeightInfo>::outbound_xcm_lane() +
			MockDbWeight::get().reads_writes(1, 1)
	}

	#[test]
	fn a_delivery_charges_the_full_delivery_weight() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			let len = VersionedXcm::from(xcm()).encode().len() as u32;
			let first = expected_delivery_weight(len);
			let before = System::block_weight().total();
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(System::block_weight().total() - before, first);
		});
	}

	#[test]
	fn only_a_streams_first_send_of_the_block_pays_for_the_fold() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			let len = VersionedXcm::from(xcm()).encode().len() as u32;
			let first = expected_delivery_weight(len);
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));

			// The stream is touched now: a further send adds a leaf, not a fold.
			let again = expected_delivery_weight(len);
			assert!(again.all_lt(first));
			let before = System::block_weight().total();
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(System::block_weight().total() - before, again);

			// The next block folds the stream again.
			System::set_block_number(System::block_number() + 1);
			assert_eq!(expected_delivery_weight(len), first);
		});
	}

	/// The XCM channel to [`sibling`].
	fn xcm_out() -> OutChannelId {
		SpecMessaging::outbound_xcm_lane(out_channel().recipient)
	}

	#[test]
	fn a_dry_run_on_a_block_that_committed_a_root_can_send() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			// The block ends: its root is committed, as in the state a dry run executes on.
			SpecMessaging::on_finalize(System::block_number());
			assert!(BlockStreamsRoot::<Test>::exists());

			Router::clear_messages();
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
		});
	}

	/// `validate` on the router, its error or `Ok(())`.
	fn validate() -> Result<(), SendError> {
		let (mut d, mut m) = (Some(sibling()), Some(xcm()));
		Router::validate(&mut d, &mut m).map(|_| ())
	}

	#[test]
	fn validate_refuses_a_send_after_the_root_is_committed() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			let (ticket, _) = Router::validate(&mut Some(sibling()), &mut Some(xcm())).unwrap();
			SpecMessaging::commit_streams_root();
			let events = System::event_count();
			assert!(Router::deliver(ticket).is_err());
			assert_eq!(System::event_count(), events);
			// A pallet's `on_finalize` after ours: `deliver` would fail after fees were taken.
			assert!(validate().is_err());
			assert!(send_xcm::<Router>(sibling(), xcm()).is_err());
			assert!(sent_on(
				SpecMessaging::outbound_xcm_lane(out_channel().recipient).data_stream()
			)
			.is_empty());
		});
	}

	#[test]
	fn validate_refuses_a_send_before_initialization() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			// `on_runtime_upgrade` of the next block runs before `System::initialize`.
			SpecMessaging::on_finalize(System::block_number());
			let _ = System::finalize();
			frame_system::LastRuntimeUpgrade::<Test>::mutate_extant(|last| {
				last.spec_name = "previous-runtime".into();
			});
			BlockStreamsRoot::<Test>::kill();
			assert_err!(
				SpecMessaging::send(
					SpecMessaging::outbound_xcm_lane(out_channel().recipient),
					Vec::new()
				),
				Error::<Test>::NotInitialized
			);
			assert!(validate().is_err());
		});
	}

	#[test]
	fn a_dry_run_has_the_same_channel_credit_as_the_next_block() {
		for remaining in [0, 1] {
			for dry_run in [false, true] {
				new_test_ext().execute_with(|| {
					open_xcm_channel();
					for _ in remaining..MaxInFlight::get() {
						assert_ok!(send_xcm::<Router>(sibling(), xcm()));
					}
					let n = System::block_number();
					SpecMessaging::on_finalize(n);
					let _ = System::finalize();

					if dry_run {
						Router::clear_messages();
					} else {
						System::initialize(&(n + 1), &Default::default(), &Default::default());
						SpecMessaging::on_initialize(n + 1);
						SpecMessaging::pre_inherents();
						System::note_finished_initialize();
					}
					assert!(Router::get_messages().is_empty());
					for _ in 0..remaining {
						assert_ok!(send_xcm::<Router>(sibling(), xcm()));
					}
					assert_eq!(
						send_xcm::<Router>(sibling(), xcm()),
						Err(SendError::Transport("spec-msg XCM channel has no capacity"))
					);
					let messages: usize = Router::get_messages().iter().map(|(_, m)| m.len()).sum();
					assert_eq!(messages, remaining as usize);
				});
			}
		}
	}

	#[test]
	fn a_send_before_our_on_initialize_sees_a_fresh_block() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			let per_stream = MaxMessagesPerBlock::get();
			for i in 0..MaxSendsPerBlock::get() {
				assert_ok!(SpecMessaging::append_to_stream(
					stream((i / per_stream) as u16),
					b"x".to_vec()
				));
			}
			assert!(validate().is_err());

			// A pallet's `on_initialize` before ours, as `MessageQueue` servicing XCM: neither
			// the last block's root nor its sends are this block's.
			let n = System::block_number();
			SpecMessaging::on_finalize(n);
			System::initialize(&(n + 1), &Default::default(), &Default::default());
			assert_ok!(validate());
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
		});
	}

	#[test]
	fn a_closing_hrmp_channel_diverts_new_xcm_to_spec_msg() {
		new_test_ext().execute_with(|| {
			let peer = out_channel().recipient;
			open_xcm_channel();
			HrmpState::set(HrmpChannel::Ready);
			declines(sibling());

			// Flagged: HRMP only drains, new XCM goes over spec-msg.
			assert_ok!(SpecMessaging::set_hrmp_closing(RuntimeOrigin::root(), peer));
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(Router::get_messages().len(), 1);

			// Cleared (a rollback): HRMP wins again.
			assert_ok!(SpecMessaging::clear_hrmp_closing(RuntimeOrigin::root(), peer));
			declines(sibling());
		});
	}

	#[test]
	fn closing_spec_msg_during_cutover_refuses_new_sends_until_rollback() {
		new_test_ext().execute_with(|| {
			let peer = out_channel().recipient;
			HrmpState::set(HrmpChannel::Ready);
			open_xcm_channel();
			assert_ok!(SpecMessaging::set_hrmp_closing(RuntimeOrigin::root(), peer));
			let channel = SpecMessaging::outbound_xcm_lane(peer);
			assert_ok!(SpecMessaging::close_channel(
				RuntimeOrigin::root(),
				peer,
				channel.domain,
				channel.num
			));
			assert_eq!(
				send_xcm::<Router>(sibling(), xcm()),
				Err(SendError::Transport("spec-msg XCM channel is closed during HRMP cutover"))
			);

			assert_ok!(SpecMessaging::clear_hrmp_closing(RuntimeOrigin::root(), peer));
			declines(sibling());
		});
	}

	#[test]
	fn the_delivery_fee_rises_while_more_than_half_the_window_is_unconfirmed() {
		new_test_ext().execute_with(|| {
			let peer = out_channel().recipient;
			open_xcm_channel();
			let price = || {
				let (mut d, mut m) = (Some(sibling()), Some(xcm()));
				Router::validate(&mut d, &mut m).unwrap().1
			};
			let factor = || DeliveryFeeFactor::<Test>::get(peer);
			let (one, step) = (FixedU128::from_u32(1), FixedU128::from_rational(105, 100));
			let base = price();
			// `MaxInFlight` is 4: two unconfirmed sends are half of it.
			for _ in 0..2 {
				assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			}
			assert_eq!(factor(), one);
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(factor(), step);
			assert!(price() > base);
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(factor(), step * step);

			let mut frontier = MmrFrontier::new();
			frontier.append(leaf_hash_with_version(LEAF_VERSION, &open_register().encode()));
			let mut ack = |up_to| {
				roll_one_block();
				let read = next_register(
					xcm_out(),
					&mut frontier,
					Register { up_to: MessagePosition(up_to), ..open_register() },
				);
				assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
			};
			ack(1);
			assert_eq!(factor(), step * step);
			ack(3);
			assert_eq!(factor(), step);
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(factor(), step);
			ack(5);
			assert_eq!((factor(), price()), (one, base));
		});
	}

	#[test]
	fn a_terminal_ack_lowers_the_fee_only_for_the_xcm_domain() {
		for domain in [XCM_CHANNEL_DOMAIN, 1] {
			new_test_ext().execute_with(|| {
				let ch = OutChannelId { domain, ..xcm_out() };
				want_open(ch);
				assert_ok!(SpecMessaging::close_channel(
					RuntimeOrigin::root(),
					ch.recipient,
					domain,
					ch.num
				));
				let raised = FixedU128::from_rational(105, 100);
				DeliveryFeeFactor::<Test>::insert(ch.recipient, raised);
				let closed = Register { status: RegisterStatus::Closed, up_to: MessagePosition(1) };
				let read = next_register(ch, &mut MmrFrontier::new(), closed);
				assert_ok!(SpecMessaging::enact_messages(RuntimeOrigin::none(), read));
				let expected =
					if domain == XCM_CHANNEL_DOMAIN { FixedU128::from_u32(1) } else { raised };
				assert_eq!(DeliveryFeeFactor::<Test>::get(ch.recipient), expected);
			});
		}
	}

	#[test]
	fn an_open_channel_without_credit_is_a_hard_error() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			// `MaxInFlight` is 4, and nothing is confirmed.
			for _ in 0..MaxInFlight::get() {
				assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			}
			assert_eq!(
				send_xcm::<Router>(sibling(), xcm()),
				Err(SendError::Transport("spec-msg XCM channel has no capacity"))
			);
		});
	}

	#[test]
	fn a_send_past_the_block_limit_is_a_hard_error() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			// A transaction's send.
			System::note_finished_initialize();
			let weights: frame_system::limits::BlockWeights =
				<Test as frame_system::Config>::BlockWeights::get();
			let limit = weights.get(DispatchClass::Normal).max_total.unwrap();
			let len = VersionedXcm::from(xcm()).encode().len() as u32;
			let used = limit.saturating_sub(expected_delivery_weight(len));
			for excess in [Weight::from_parts(1, 0), Weight::from_parts(0, 1)] {
				frame_system::BlockWeight::<Test>::mutate(|w| {
					w.set(used + excess, DispatchClass::Normal)
				});
				assert_eq!(
					validate(),
					Err(SendError::Transport("block has no room for the spec-msg send"))
				);
			}
			frame_system::BlockWeight::<Test>::mutate(|w| w.set(used, DispatchClass::Normal));
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(*System::block_weight().get(DispatchClass::Normal), limit);
		});
	}

	#[test]
	fn a_send_past_the_block_weight_is_a_hard_error() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			// A transaction's send in a block that hooks filled: the normal class is empty, but the
			// block has room for one send only.
			System::note_finished_initialize();
			let weights: frame_system::limits::BlockWeights =
				<Test as frame_system::Config>::BlockWeights::get();
			let len = VersionedXcm::from(xcm()).encode().len() as u32;
			let used = weights.max_block.saturating_sub(expected_delivery_weight(len));
			for excess in [Weight::from_parts(1, 0), Weight::from_parts(0, 1)] {
				frame_system::BlockWeight::<Test>::mutate(|w| {
					w.set(used + excess, DispatchClass::Mandatory)
				});
				assert_eq!(
					validate(),
					Err(SendError::Transport("block has no room for the spec-msg send"))
				);
			}
			frame_system::BlockWeight::<Test>::mutate(|w| w.set(used, DispatchClass::Mandatory));
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(System::block_weight().total(), weights.max_block);
		});
	}

	/// The block's weight per class.
	fn used() -> frame_support::dispatch::PerDispatchClass<Weight> {
		frame_system::BlockWeight::<Test>::get()
	}

	#[test]
	fn a_hook_send_is_charged_to_the_mandatory_class_without_normal_room() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			// Transactions filled the normal class; `MessageQueue::on_idle` then services an XCM
			// that sends over spec-msg.
			let weights: frame_system::limits::BlockWeights =
				<Test as frame_system::Config>::BlockWeights::get();
			let normal = weights.get(DispatchClass::Normal).max_total.unwrap();
			frame_system::BlockWeight::<Test>::mutate(|w| w.set(normal, DispatchClass::Normal));
			System::note_finished_extrinsics();

			let before = used();
			let len = VersionedXcm::from(xcm()).encode().len() as u32;
			let send = expected_delivery_weight(len);
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(*used().get(DispatchClass::Normal), *before.get(DispatchClass::Normal));
			assert_eq!(
				*used().get(DispatchClass::Mandatory) - *before.get(DispatchClass::Mandatory),
				send
			);
		});
	}

	#[test]
	fn a_hook_send_past_the_block_weight_is_still_sent() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			// `MessageQueue::on_initialize` has already been charged the whole block: the XCM it
			// executes was metered there, and a refused send would trap its assets.
			let weights: frame_system::limits::BlockWeights =
				<Test as frame_system::Config>::BlockWeights::get();
			frame_system::BlockWeight::<Test>::mutate(|w| {
				w.set(weights.max_block, DispatchClass::Mandatory)
			});
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(Router::get_messages()[0].1.len(), 2);
			// The block's caps still bound it.
			for _ in 2..MaxInFlight::get() {
				assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			}
			assert_eq!(
				send_xcm::<Router>(sibling(), xcm()),
				Err(SendError::Transport("spec-msg XCM channel has no capacity"))
			);
		});
	}

	#[test]
	fn a_dry_run_after_a_full_block_can_send() {
		new_test_ext().execute_with(|| {
			open_xcm_channel();
			let weights: frame_system::limits::BlockWeights =
				<Test as frame_system::Config>::BlockWeights::get();
			frame_system::BlockWeight::<Test>::mutate(|w| {
				w.set(weights.max_block, DispatchClass::Normal)
			});
			SpecMessaging::on_finalize(System::block_number());
			let _ = System::finalize();

			// A dry run models a fresh block: the last block's weight is not its own.
			Router::clear_messages();
			assert_ok!(send_xcm::<Router>(sibling(), xcm()));
			assert_eq!(Router::get_messages().len(), 1);
		});
	}
}

#[cfg(feature = "try-runtime")]
#[test]
fn upgrade_preserves_the_inbound_size_until_the_lane_drains() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		let promised = MaxEncodedLeafSize::get();
		accept_with_size(ch, promised);
		assert_ok!(SpecMessaging::pre_upgrade());

		MaxEncodedLeafSize::set(promised - 1);
		assert!(SpecMessaging::pre_upgrade().is_err());
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(ch, vec![data(&[1])])
		));
		assert!(SpecMessaging::pre_upgrade().is_err());
		assert_ok!(SpecMessaging::close_inbound_channel(
			RuntimeOrigin::root(),
			ch.sender,
			ch.domain,
			ch.num
		));
		assert!(SpecMessaging::pre_upgrade().is_err());
		roll_one_block();
		let close = ChannelMessage::Close.encode();
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(ch, vec![close])
		));
		assert_ok!(SpecMessaging::pre_upgrade());
	});
}

#[cfg(feature = "try-runtime")]
#[test]
fn upgrade_keeps_a_handler_for_every_watched_lane() {
	new_test_ext().execute_with(|| {
		let ch = in_channel();
		accept(ch);
		// A lane accepted under an older handler that this runtime's handler drops.
		let unhandled = InChannelId { domain: 1, ..ch };
		InChannels::<Test>::insert(
			unhandled.queue(),
			unhandled.num.to_be_bytes(),
			InChannels::<Test>::get(ch.queue(), ch.num.to_be_bytes()).unwrap(),
		);
		assert!(SpecMessaging::pre_upgrade().is_err());
		assert_ok!(SpecMessaging::force_close_inbound(
			RuntimeOrigin::root(),
			unhandled.sender,
			unhandled.domain,
			unhandled.num
		));
		assert_ok!(SpecMessaging::pre_upgrade());
	});
}

#[test]
fn reserved_proof_bytes_cover_a_serialized_bundle_at_the_pov_limit() {
	use cumulus_primitives_core::ParachainBlockData;
	use cumulus_primitives_spec_messaging::{
		mmr::{MAX_MMR_HASHES, MAX_MMR_LEAF_COUNT},
		streams_root::TreeStep,
		LiftsBySource, STREAM_ID_LEN,
	};
	use polkadot_parachain_primitives::primitives::BlockData;
	use sp_runtime::testing::Header;

	new_test_ext().execute_with(|| {
		let limit = MockBlockWeights::get().max_block.proof_size() as usize;
		let gap = (1, MAX_MMR_LEAF_COUNT - 1);
		let proof = MmrExtensionProof {
			leaf_count: gap.1,
			connecting_nodes: vec![Default::default(); MAX_MMR_HASHES as usize].try_into().unwrap(),
		};
		assert_eq!(Some(proof.encoded_size()), MmrExtensionProof::encoded_len_for(gap.0, gap.1));
		let steps = (0..(STREAM_ID_LEN * 8) as u8)
			.rev()
			.map(|split_bit| TreeStep { split_bit, sibling: Default::default() })
			.collect::<Vec<_>>();
		// Maximize the skip and endpoint extension independently to bound any valid pair.
		let lift = RequiresLift {
			advances: vec![proof.clone()],
			extension: proof,
			tree_proof: StreamProof { steps: steps.try_into().unwrap() },
		};
		let register = StreamId::Ack { recipient: SELF_PARA.into(), domain: 0, num: 0 };
		let mut budget = BundleBudget::load::<Test>();
		let mut sources = BTreeMap::new();
		let mut blocks = Vec::new();
		for skip in [None, Some(gap)] {
			for i in 0..MAX_COMMITMENT_ENTRIES {
				if i % MaxTouchedStreams::get() == 0 {
					budget.touched = 0;
					blocks.push(frame_system::mocking::MockBlock::<Test> {
						header: Header::new_from_number(blocks.len() as u64 + 1),
						extrinsics: vec![],
					});
				}
				let source = ParaId::from(i);
				let bytes =
					SpecMessaging::lift_reservation(&budget, (source, register), skip).unwrap();
				budget.record((source, register), bytes);
				if skip.is_none() {
					sources.insert(source, vec![lift.clone()]);
				}
			}
		}

		let lifts = LiftsBySource::try_from(sources).unwrap();
		let reserved = budget.reserved as usize;
		let encoded_lifts = lifts.encoded_size();
		assert!(encoded_lifts <= reserved);
		let wire_len = |padding: usize| {
			let nodes = vec![vec![0u8; padding]].encode();
			let proof = codec::Decode::decode(&mut &nodes[..]).unwrap();
			let candidate =
				ParachainBlockData::new_with_lifts(blocks.clone(), proof, None, lifts.clone());
			BlockData(candidate.encode()).encode().len()
		};
		// Both sizes use the same compact length prefixes as the final storage proof.
		let padding = limit / 4;
		let fixed = wire_len(padding) - padding - encoded_lifts;
		let room = limit - fixed - reserved;
		assert_eq!(wire_len(room), limit - (reserved - encoded_lifts));
		assert!(wire_len(room + reserved - encoded_lifts + 1) > limit);
	});
}

#[test]
fn offboarding_removes_only_listed_channels_and_preserves_the_outbound_frontier() {
	new_test_ext().execute_with(|| {
		let peer = src();
		let other = ParaId::from(1001u32);
		for id in [peer, other] {
			accept(InChannelId { sender: id, domain: 0, num: 0 });
			assert_ok!(SpecMessaging::open_channel(RuntimeOrigin::root(), id, 0, 0));
		}
		// A non-XCM lane retained from a different data handler.
		InChannels::<Test>::insert(
			in_channel().queue(),
			1u16.to_be_bytes(),
			InChannels::<Test>::get(in_channel().queue(), 0u16.to_be_bytes()).unwrap(),
		);
		want_open(OutChannelId { recipient: peer, domain: 0, num: 1 });
		let stream = out_channel().data_stream();
		let mut frontier = MmrFrontier::new();
		frontier.append(leaf_hash_with_version(LEAF_VERSION, &[1]));
		OutboundFrontier::<Test>::insert(stream, frontier.clone());

		let lanes = BoundedVec::try_from(vec![(0, 0)]).unwrap();
		assert_err!(
			SpecMessaging::clean_offboarded_peer(RuntimeOrigin::none(), peer, lanes.clone()),
			sp_runtime::DispatchError::BadOrigin
		);
		assert_ok!(SpecMessaging::clean_offboarded_peer(
			RuntimeOrigin::root(),
			peer,
			lanes.clone()
		));
		System::assert_last_event(
			Event::<Test>::PeerChannelsRemoved { peer, channels: lanes }.into(),
		);
		roll_one_block();
		for (id, num, exists) in [(peer, 0, false), (peer, 1, true), (other, 0, true)] {
			assert_eq!(
				InChannels::<Test>::contains_key(
					InboundQueueId { sender: id, domain: 0 },
					u16::to_be_bytes(num)
				),
				exists
			);
			assert_eq!(
				OutChannels::<Test>::contains_key(OutChannelId { recipient: id, domain: 0, num }),
				exists
			);
		}
		assert_eq!(OutboundFrontier::<Test>::get(stream), frontier);
	});
}

#[test]
fn offboarding_keeps_xcm_paused_until_resumed_and_allows_other_queues_to_drain() {
	use cumulus_primitives_core::{AggregateMessageOrigin, XcmpMessageFormat, XcmpMessageHandler};
	use frame_support::traits::{QueueFootprintQuery as _, ServiceQueues};
	use xcm::latest::prelude::*;

	let message = |sender: ParaId, tag: u8| {
		xcm::VersionedXcm::<()>::from(Xcm(vec![
			ExpectOrigin(Some(Location::new(1, [Parachain(sender.into())]))),
			SetTopic([tag; 32]),
		]))
		.encode()
	};
	let processed = || {
		System::events()
			.into_iter()
			.filter_map(|record| match record.event {
				RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed {
					origin,
					id,
					success: true,
					..
				}) => Some((origin, id)),
				_ => None,
			})
			.collect::<Vec<_>>()
	};
	new_test_ext().execute_with(|| {
		let a = in_channel();
		let b = InChannelId { sender: ParaId::from(1001u32), ..a };
		let origin_a = AggregateMessageOrigin::SpecMsg(a.queue());
		let origin_b = AggregateMessageOrigin::SpecMsg(b.queue());
		let hrmp = AggregateMessageOrigin::Sibling(b.sender);
		let first = message(a.sender, 1);
		let second = message(b.sender, 2);
		let third = message(b.sender, 3);
		accept(a);
		accept(b);
		for peer in [a.sender, b.sender] {
			HrmpClosing::<Test>::insert(peer, ());
			DeliveryFeeFactor::<Test>::insert(peer, sp_runtime::FixedU128::from_u32(2));
		}
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(a, vec![data(&first)])
		));
		assert_ok!(SpecMessaging::pause_inbound_channel(RuntimeOrigin::root(), a.sender, a.domain));
		MessageQueue::service_queues(Weight::MAX);
		assert!(processed().is_empty());
		assert_eq!(MessageQueue::footprint(origin_a.clone()).ready_pages, 1);
		assert_ok!(SpecMessaging::clean_offboarded_peer(
			RuntimeOrigin::root(),
			a.sender,
			vec![(a.domain, a.num)].try_into().unwrap()
		));
		assert!(!InChannels::<Test>::contains_key(a.queue(), a.num.to_be_bytes()));
		assert!(!DeliveryFeeFactor::<Test>::contains_key(a.sender));
		assert!(!HrmpClosing::<Test>::contains_key(a.sender));
		assert!(HrmpClosing::<Test>::contains_key(b.sender));
		assert!(DeliveryFeeFactor::<Test>::contains_key(b.sender));
		assert_eq!(MessageQueue::footprint(origin_a.clone()).ready_pages, 1);
		roll_one_block();
		assert_ok!(SpecMessaging::enact_messages(
			RuntimeOrigin::none(),
			channel_item(b, vec![data(&second)])
		));
		let mut page = XcmpMessageFormat::ConcatenatedVersionedXcm.encode();
		page.extend_from_slice(&third);
		assert_eq!(
			XcmpQueue::handle_xcmp_messages([(b.sender, 1, &page[..])].into_iter(), Weight::MAX).0,
			1
		);
		let expected = [(origin_b, second), (hrmp, third)]
			.map(|(origin, bytes)| (origin, sp_io::hashing::blake2_256(&bytes).into()));
		MessageQueue::service_queues(Weight::MAX);
		let actual = processed();
		assert_eq!(actual.len(), expected.len());
		for item in &expected {
			assert!(actual.contains(item));
		}
		assert_eq!(MessageQueue::footprint(origin_a.clone()).ready_pages, 1);
		assert_ok!(SpecMessaging::resume_inbound_channel(
			RuntimeOrigin::root(),
			a.sender,
			a.domain
		));
		MessageQueue::service_queues(Weight::MAX);
		let after_resume = processed();
		assert_eq!(after_resume.len(), actual.len() + 1);
		assert_eq!(
			after_resume.last(),
			Some(&(origin_a, sp_io::hashing::blake2_256(&first).into()))
		);
	});
}
