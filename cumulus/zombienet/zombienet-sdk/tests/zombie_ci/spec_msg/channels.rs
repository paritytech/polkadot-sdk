// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Channel ids, opening and accepting lanes, and reading channel state.

use super::*;

/// The XCM channel `SENDER -> RECEIVER`, as the receiver names it.
pub(super) fn in_channel() -> InChannelId {
	InChannelId { sender: SENDER.into(), domain: 0, num: 0 }
}

/// The XCM channel `SENDER -> RECEIVER`, as the sender names it.
pub(super) fn out_channel() -> OutChannelId {
	OutChannelId { recipient: RECEIVER.into(), domain: 0, num: 0 }
}

/// Whether `from -> to` lane `lane` is gone on both chains: the receiver published its final ACK
/// and the sender applied it.
pub(super) async fn lane_retired(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
	lane: u16,
) -> Result<bool, anyhow::Error> {
	let inbound = InChannelId { sender: from.into(), domain: 0, num: lane };
	let outbound = OutChannelId { recipient: to.into(), domain: 0, num: lane };
	Ok(!channel_map::<InChannelId, InChannelState>(receiver, "InChannels")
		.await?
		.contains_key(&inbound) &&
		!channel_map::<OutChannelId, OutChannelState>(sender, "OutChannels")
			.await?
			.contains_key(&outbound))
}

/// Penpal's `MaxEncodedLeafSize`: the largest leaf a channel carries.
pub(super) const MAX_LEAF: usize = 102_400;

/// A call on the receiver's queue for `SENDER`'s domain-0 lanes.
pub(super) fn queue_call(name: &str) -> Value {
	tx("SpecMessaging", name, vec![Value::u128(SENDER.into()), Value::u128(0)]).into_value()
}

/// Wait until both chains' finalized blocks hold the open lane `lane` of `from -> to`. The open is
/// seen first on best blocks, which a reorg can drop: a step that reads finalized state, or a send
/// that must land after the open, waits for this.
pub(super) async fn wait_open_finalized(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
	lane: u16,
) -> Result<(), anyhow::Error> {
	let outbound = OutChannelId { recipient: to.into(), domain: 0, num: lane };
	let inbound = InChannelId { sender: from.into(), domain: 0, num: lane };
	wait_for("both chains to finalize the open channel", || async {
		let at = sender.blocks().at_latest().await?.hash();
		let out =
			channel_map_at::<OutChannelId, OutChannelState>(sender, "OutChannels", at).await?;
		let at = receiver.blocks().at_latest().await?.hash();
		let ins = channel_map_at::<InChannelId, InChannelState>(receiver, "InChannels", at).await?;
		Ok(out.get(&outbound).is_some_and(is_open) && ins.contains_key(&inbound))
	})
	.await
}

pub(super) fn is_open(state: &OutChannelState) -> bool {
	state.want_open &&
		state
			.register
			.is_some_and(|r| matches!(r.register.status, RegisterStatus::Open { .. }))
}

pub(super) async fn open_spec_msg_channel(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
	lane: u16,
) -> Result<(), anyhow::Error> {
	// A rerun against the same network finds the channel open: skip the open and send again.
	let (_, out_channels) = channel_states(sender, receiver).await?;
	if out_channels
		.get(&OutChannelId { recipient: to.into(), domain: 0, num: lane })
		.is_some_and(is_open)
	{
		log::info!("Channel {from} -> {to} is already open: skipping the open");
	} else {
		submit_open(sender, receiver, from, to, lane).await?;
		wait_opened(sender, receiver, to, lane).await?;
	}
	wait_open_finalized(sender, receiver, from, to, lane).await?;

	let (in_channels, out_channels) = channel_states(sender, receiver).await?;
	if let (Some(in_state), Some(out_state)) = (
		in_channels.get(&InChannelId { sender: from.into(), domain: 0, num: lane }),
		out_channels.get(&OutChannelId { recipient: to.into(), domain: 0, num: lane }),
	) {
		if let Some(read) = out_state.register {
			log::info!(
				"Checkpoint 1/6, channel: {from} -> {to} is open ({to} consumed \
				 {from}'s stream up to leaf {}, {from} read the `Ack` register at leaf {}: \
				 up to {}, lane {lane})",
				in_state.frontier.leaf_count(),
				read.position.0,
				read.register.up_to.0,
			);
		}
	}
	Ok(())
}

/// Submit the sender's `open_channel` and the receiver's `accept_open_channel` for the XCM
/// channel.
pub(super) async fn submit_open(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
	lane: u16,
) -> Result<(), anyhow::Error> {
	log::info!("Opening channel {from} -> {to}");
	// Either order works, so submit both at once; the wait below polls best blocks.
	tokio::try_join!(
		sudo_in_block(sender, open_call(to, lane)),
		sudo_in_block(receiver, accept_call(from, lane))
	)?;
	Ok(())
}

/// The sender's `open_channel` for the XCM lane `lane` to `to`.
pub(super) fn open_call(to: u32, lane: u16) -> Value {
	open_tx(to, lane).into_value()
}

pub(super) fn open_tx(to: u32, lane: u16) -> subxt::tx::DynamicPayload {
	tx(
		"SpecMessaging",
		"open_channel",
		vec![Value::u128(to.into()), Value::u128(0), Value::u128(lane.into())],
	)
}

/// The receiver's `accept_open_channel` for the XCM lane `lane` from `from`, at `MAX_LEAF`.
pub(super) fn accept_call(from: u32, lane: u16) -> Value {
	accept_tx(from, lane).into_value()
}

pub(super) fn accept_tx(from: u32, lane: u16) -> subxt::tx::DynamicPayload {
	tx(
		"SpecMessaging",
		"accept_open_channel",
		vec![
			Value::u128(from.into()),
			Value::u128(0),
			Value::u128(lane.into()),
			Value::u128(MAX_LEAF as u128),
		],
	)
}

/// Wait until the outbound channel carries sends.
pub(super) async fn wait_opened(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
	to: u32,
	lane: u16,
) -> Result<(), anyhow::Error> {
	wait_for("the sender to read the receiver's opening register", || async {
		let (_, out_channels) = channel_states(sender, receiver).await?;
		Ok(out_channels
			.get(&OutChannelId { recipient: to.into(), domain: 0, num: lane })
			.is_some_and(is_open))
	})
	.await
}

/// The receiver's inbound and the sender's outbound channel states at their best blocks.
pub(super) async fn channel_states(
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<
	(BTreeMap<InChannelId, InChannelState>, BTreeMap<OutChannelId, OutChannelState>),
	anyhow::Error,
> {
	let in_channels = channel_map(receiver, "InChannels").await?;
	let out_channels = channel_map(sender, "OutChannels").await?;
	Ok((in_channels, out_channels))
}

/// Every entry of a `SpecMessaging` channel map at the best block.
pub(super) async fn channel_map<K: ChannelKey, V: Decode>(
	client: &OnlineClient<PolkadotConfig>,
	map: &str,
) -> Result<BTreeMap<K, V>, anyhow::Error> {
	channel_map_at(client, map, best_hash(client).await?).await
}

pub(super) async fn channel_map_at<K: ChannelKey, V: Decode>(
	client: &OnlineClient<PolkadotConfig>,
	map: &str,
	hash: H256,
) -> Result<BTreeMap<K, V>, anyhow::Error> {
	let query = subxt::dynamic::storage("SpecMessaging", map, Vec::<Value>::new());
	let storage = client.storage().at(hash);
	let mut entries = storage.iter(query).await?;
	let mut out = BTreeMap::new();
	while let Some(entry) = entries.next().await {
		let entry = entry?;
		out.insert(
			K::from_storage_key(&entry.key_bytes)?,
			V::decode(&mut &entry.value.into_encoded()[..])?,
		);
	}
	Ok(out)
}

/// The key of a `Twox64Concat` map entry, which follows the 32-byte prefix and the 8-byte hash.
pub(super) fn map_key<K: Decode>(key_bytes: &[u8]) -> Result<K, anyhow::Error> {
	let key = key_bytes.get(40..).ok_or_else(|| anyhow!("short storage key"))?;
	Ok(K::decode(&mut &key[..])?)
}

/// A `SpecMessaging` channel map key, decoded from a full storage key.
pub(super) trait ChannelKey: Ord + Sized {
	fn from_storage_key(key_bytes: &[u8]) -> Result<Self, anyhow::Error>;
}

impl ChannelKey for OutChannelId {
	fn from_storage_key(key_bytes: &[u8]) -> Result<Self, anyhow::Error> {
		map_key(key_bytes)
	}
}

/// `InChannels` is keyed by the hashed queue, then the big-endian lane number.
impl ChannelKey for InChannelId {
	fn from_storage_key(key_bytes: &[u8]) -> Result<Self, anyhow::Error> {
		let mut key = key_bytes.get(40..).ok_or_else(|| anyhow!("short storage key"))?;
		let queue = InboundQueueId::decode(&mut key)?;
		let num = u16::from_be_bytes(<[u8; 2]>::decode(&mut key)?);
		Ok(Self { sender: queue.sender, domain: queue.domain, num })
	}
}

/// Whether the relay chain has an HRMP channel `from -> to`.
pub(super) async fn hrmp_channel_open(
	relay: &OnlineClient<PolkadotConfig>,
	from: u32,
	to: u32,
) -> Result<bool, anyhow::Error> {
	let key = Value::named_composite([
		("sender", Value::u128(from.into())),
		("recipient", Value::u128(to.into())),
	]);
	let query = subxt::dynamic::storage("Hrmp", "HrmpChannels", vec![key]);
	Ok(relay.storage().at_latest().await?.fetch(&query).await?.is_some())
}
