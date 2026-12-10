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

//! Trusted delivery between emulated parachains, without proof or relay dependency checks.

use cumulus_pallet_spec_messaging::{Config, Pallet as SpecMessaging};
use cumulus_primitives_spec_messaging::{leaf_hash, MmrFrontier, StreamId};
use cumulus_primitives_spec_messaging_protocol::{
	LossyRead, MessagingInherentData, INHERENT_IDENTIFIER,
};
use frame_support::{
	dispatch::DispatchResult,
	inherent::{InherentData, ProvideInherent},
	traits::{Get, ServiceQueues},
	weights::Weight,
};
use sp_runtime::traits::Dispatchable;
use std::{cell::RefCell, collections::BTreeMap};
use xcm_emulator::AdditionalInherentCode;

thread_local! {
	static ARCHIVE: RefCell<BTreeMap<(u32, StreamId), Vec<Vec<u8>>>> = RefCell::new(BTreeMap::new());
}

fn frontier(leaves: &[Vec<u8>]) -> MmrFrontier {
	let mut frontier = MmrFrontier::new();
	leaves.iter().for_each(|leaf| frontier.append(leaf_hash(leaf)));
	frontier
}

fn inherent_data<T: Config>() -> MessagingInherentData {
	let us = T::SelfParaId::get();
	let consumed = SpecMessaging::<T>::consumed_streams();
	let mut data = MessagingInherentData::default();
	ARCHIVE.with(|archive| {
		let archive = archive.borrow();
		for (channel, stored) in consumed.channels {
			let (sender, stream) = channel.sender_data_stream(us);
			let Some(leaves) = archive.get(&(sender.into(), stream)) else { continue };
			let start = stored.leaf_count() as usize;
			if leaves.len() > start {
				assert_eq!(
					frontier(&leaves[..start]),
					stored,
					"{channel:?} diverged from its sender"
				);
				data.channels.insert(channel, leaves[start..].to_vec());
			}
		}
		for (channel, cursor) in consumed.registers {
			let (recipient, stream) = channel.peer_ack_stream(us);
			let Some(leaves) = archive.get(&(recipient.into(), stream)) else { continue };
			if leaves.len() as u64 > cursor.0 {
				let head = leaves.len() - 1;
				let read = LossyRead {
					frontier: frontier(&leaves[..head]),
					payloads: vec![leaves[head].clone()],
				};
				data.registers.insert(channel, read);
			}
		}
	});
	data
}

pub struct SpecMsgTransport<T>(std::marker::PhantomData<T>);

impl<T> AdditionalInherentCode for SpecMsgTransport<T>
where
	T: Config + pallet_message_queue::Config,
	T::RuntimeCall: From<cumulus_pallet_spec_messaging::Call<T>>,
{
	fn on_new_block() -> DispatchResult {
		let data = inherent_data::<T>();
		if data.is_empty() {
			return Ok(());
		}
		let mut inherent = InherentData::new();
		inherent.put_data(INHERENT_IDENTIFIER, &data).expect("encodes; qed");
		let Some(call) = <SpecMessaging<T> as ProvideInherent>::create_inherent(&inherent) else {
			return Ok(());
		};
		T::RuntimeCall::from(call)
			.dispatch(frame_system::RawOrigin::None.into())
			.map_err(|e| e.error)?;
		// Match the emulator's HRMP queue servicing.
		let _ = pallet_message_queue::Pallet::<T>::service_queues(Weight::MAX);
		Ok(())
	}

	fn on_finalize_block() {
		let us: u32 = T::SelfParaId::get().into();
		let sends = SpecMessaging::<T>::outbound_messages();
		ARCHIVE.with(|archive| {
			let mut archive = archive.borrow_mut();
			for (stream, leaves) in sends {
				archive.entry((us, stream)).or_default().extend(leaves);
			}
		});
	}
}
