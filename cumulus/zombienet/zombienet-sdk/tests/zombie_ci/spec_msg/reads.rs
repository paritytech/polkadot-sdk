// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Runtime API, storage and event reads.

use super::*;

/// Other sends can share the finalized block. Match the batch's IDs in dispatch order.
pub(super) async fn batch_positions(
	sender: &OnlineClient<PolkadotConfig>,
	hash: H256,
	ids: &[Vec<u8>],
) -> anyhow::Result<std::ops::Range<u64>> {
	let mut positions = Vec::new();
	for event in sender.blocks().at(hash).await?.events().await?.iter() {
		let event = event?;
		if event.pallet_name() == "SpecMessaging" && event.variant_name() == "XcmSent" {
			let (channel, position, id) =
				<(OutChannelId, u64, [u8; 32])>::decode_all(&mut event.field_bytes())?;
			if channel == out_channel() &&
				ids.get(positions.len()).is_some_and(|expected| expected.as_slice() == id)
			{
				positions.push(position);
			}
		}
	}
	anyhow::ensure!(
		!ids.is_empty() && positions.len() == ids.len(),
		"missing batch positions in {hash:#x}"
	);
	let start = positions[0];
	let end = positions[positions.len() - 1] + 1;
	anyhow::ensure!(
		positions.into_iter().eq(start..end),
		"noncontiguous batch positions in {hash:#x}"
	);
	Ok(start..end)
}

/// The ids of the XCMs that `extrinsic` sent in `block`, if `block` holds it, in event order.
pub(super) async fn sent_by(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	extrinsic: H256,
) -> Result<Option<Vec<Vec<u8>>>, anyhow::Error> {
	for xt in block.extrinsics().await?.iter() {
		if xt.hash() != extrinsic {
			continue;
		}
		let mut ids = Vec::new();
		for event in xt.events().await?.iter() {
			let event = event?;
			if (event.pallet_name(), event.variant_name()) == ("PolkadotXcm", "Sent") {
				let id = event.field_values()?.at("message_id").map(flatten);
				ids.push(id.ok_or_else(|| anyhow!("send without id"))?);
			}
		}
		anyhow::ensure!(!ids.is_empty(), "send extrinsic in block {:?} sent no XCM", block.hash());
		return Ok(Some(ids));
	}
	Ok(None)
}

/// The block hash and sent ids on the chain from `head` down to just above `floor`, if a block
/// there holds `extrinsic`. A send block can be abandoned and the extrinsic re-authored on another
/// fork, so the extrinsic hash identifies the send.
pub(super) async fn fork_send(
	client: &OnlineClient<PolkadotConfig>,
	mut head: H256,
	floor: u32,
	extrinsic: H256,
) -> Result<Option<(H256, Vec<Vec<u8>>)>, anyhow::Error> {
	loop {
		let block = client.blocks().at(head).await?;
		if block.number() <= floor {
			return Ok(None);
		}
		if let Some(ids) = sent_by(&block, extrinsic).await? {
			return Ok(Some((block.hash(), ids)));
		}
		head = block.header().parent_hash;
	}
}

/// The ids among `ids` that `block` executed successfully from the sender's channel, in order.
/// Any other outcome for a watched id is an error.
pub(super) async fn delivered_ids(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	ids: &[Vec<u8>],
) -> Result<Vec<Vec<u8>>, anyhow::Error> {
	let mut delivered = Vec::new();
	for event in block.events().await?.iter() {
		let event = event?;
		if event.pallet_name() != "MessageQueue" {
			continue;
		}
		// Every settling event starts with the message id.
		let Ok(id) = <[u8; 32]>::decode(&mut event.field_bytes()) else { continue };
		if !ids.contains(&id.to_vec()) {
			continue;
		}
		anyhow::ensure!(
			event.variant_name() == "Processed",
			"XCM {:#x} at block #{}: {}",
			H256::from(id),
			block.number(),
			event.variant_name(),
		);
		let (_, origin, _, success) =
			<(H256, AggregateMessageOrigin, frame_support::weights::Weight, bool)>::decode_all(
				&mut event.field_bytes(),
			)?;
		anyhow::ensure!(
			origin == AggregateMessageOrigin::SpecMsg(in_channel().queue()) && success,
			"XCM {:#x} at block #{}: origin {origin:?}, success {success}",
			H256::from(id),
			block.number(),
		);
		delivered.push(id.to_vec());
	}
	Ok(delivered)
}

/// The leaves the receiver consumed from the sender's channel, at its best block.
pub(super) async fn inbound_count(
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<u64, anyhow::Error> {
	inbound_count_at(receiver, best_hash(receiver).await?).await
}

pub(super) async fn inbound_count_at(
	receiver: &OnlineClient<PolkadotConfig>,
	hash: H256,
) -> Result<u64, anyhow::Error> {
	channel_map_at::<InChannelId, InChannelState>(receiver, "InChannels", hash)
		.await?
		.get(&in_channel())
		.map(|state| state.frontier.leaf_count())
		.ok_or_else(|| anyhow!("{RECEIVER} has no inbound channel from {SENDER}"))
}

/// The leaves the sender has sent on the channel, at its best block.
pub(super) async fn sent_count(
	sender: &OnlineClient<PolkadotConfig>,
	lane: u16,
) -> Result<u64, anyhow::Error> {
	sent_count_at(sender, lane, best_hash(sender).await?).await
}

pub(super) async fn sent_count_at(
	sender: &OnlineClient<PolkadotConfig>,
	lane: u16,
	hash: H256,
) -> Result<u64, anyhow::Error> {
	let stream = OutChannelId { num: lane, ..out_channel() }.data_stream();
	let frontiers: Vec<(StreamId, MmrFrontier)> =
		call_at(sender, Some(hash), "SpecMsgApi_outbound_frontiers", &[]).await?;
	Ok(frontiers
		.iter()
		.find_map(|(s, frontier)| (*s == stream).then(|| frontier.leaf_count()))
		.unwrap_or_default())
}

/// The messages the receiver's queue for the channel holds, at its best block.
pub(super) async fn queued(receiver: &OnlineClient<PolkadotConfig>) -> Result<u64, anyhow::Error> {
	queued_at(receiver, best_hash(receiver).await?).await
}

pub(super) async fn queued_at(
	receiver: &OnlineClient<PolkadotConfig>,
	hash: H256,
) -> Result<u64, anyhow::Error> {
	let Some(book) = queue_book_at(receiver, hash).await? else { return Ok(0) };
	book.at("message_count")
		.and_then(|count| count.as_u128())
		.map(|count| count as u64)
		.ok_or_else(|| anyhow!("no `message_count` in the queue's book"))
}

pub(super) async fn queue_book_at(
	receiver: &OnlineClient<PolkadotConfig>,
	hash: H256,
) -> Result<Option<Value<u32>>, anyhow::Error> {
	let origin = Value::unnamed_variant(
		"SpecMsg",
		[Value::named_composite([
			("sender", Value::u128(SENDER.into())),
			("domain", Value::u128(0)),
		])],
	);
	let query = subxt::dynamic::storage("MessageQueue", "BookStateFor", vec![origin]);
	let book = receiver.storage().at(hash).fetch(&query).await?;
	book.map(|value| value.to_value()).transpose().map_err(Into::into)
}

/// The first `pallet::variant` event's `field` in `block`.
pub(super) async fn event_field(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	pallet: &str,
	variant: &str,
	field: &str,
) -> Result<Option<Value<u32>>, anyhow::Error> {
	for event in block.events().await?.iter() {
		let event = event?;
		if event.pallet_name() == pallet && event.variant_name() == variant {
			return Ok(event.field_values()?.at(field).cloned());
		}
	}
	Ok(None)
}

/// A block's relay parent number.
pub(super) async fn relay_parent(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
) -> Result<u32, anyhow::Error> {
	let query = subxt::dynamic::storage(
		"ParachainSystem",
		"LastRelayChainBlockNumber",
		Vec::<Value>::new(),
	);
	let value = block
		.storage()
		.fetch(&query)
		.await?
		.ok_or_else(|| anyhow!("ParachainSystem::LastRelayChainBlockNumber is empty"))?;
	Ok(u32::decode(&mut &value.into_encoded()[..])?)
}

/// All integers in `value`, depth first, as bytes: a byte array or hash of any nesting.
pub(super) fn flatten(value: &Value<u32>) -> Vec<u8> {
	match &value.value {
		ValueDef::Primitive(Primitive::U128(n)) => vec![*n as u8],
		ValueDef::Composite(composite) => composite.values().flat_map(flatten).collect(),
		_ => Vec::new(),
	}
}

/// The hash of a chain's latest best block.
pub(super) async fn best_hash(
	client: &OnlineClient<PolkadotConfig>,
) -> Result<H256, anyhow::Error> {
	let mut blocks = client.blocks().subscribe_best().await?;
	let block = blocks.next().await.ok_or_else(|| anyhow!("the best block stream ended"))??;
	Ok(block.hash())
}

/// Call a runtime API with SCALE-encoded `args` at block `at`, or the latest if `None`, and decode
/// its result.
pub(super) async fn call_at<T: Decode>(
	client: &OnlineClient<PolkadotConfig>,
	at: Option<H256>,
	method: &str,
	args: &[u8],
) -> Result<T, anyhow::Error> {
	let api = match at {
		Some(hash) => client.runtime_api().at(hash),
		None => client.runtime_api().at_latest().await?,
	};
	let bytes = api.call_raw(method, Some(args)).await?;
	Ok(T::decode(&mut &bytes[..])?)
}

/// The `StreamsRoot` a block commits in its SPMS digest, if it sent anything.
pub(super) fn committed_root(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
) -> Option<H256> {
	block.header().digest.logs.iter().find_map(|item| match item {
		DigestItem::Consensus(id, payload) if *id == SPMS_ENGINE_ID => {
			H256::decode(&mut &payload[..]).ok()
		},
		_ => None,
	})
}

/// The number of the block on `client`'s best chain, at or after `from`, that committed `root`.
pub(super) async fn committed_since(
	client: &OnlineClient<PolkadotConfig>,
	root: H256,
	from: u32,
) -> Result<Option<u32>, anyhow::Error> {
	let mut block = client.blocks().at(best_hash(client).await?).await?;
	loop {
		if block.number() < from {
			return Ok(None);
		}
		if committed_root(&block) == Some(root) {
			return Ok(Some(block.number()));
		}
		block = client.blocks().at(block.header().parent_hash).await?;
	}
}

/// The stream frontiers a block's `StreamsRoot` commits.
pub(super) async fn committed_stream_roots(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
) -> Result<BTreeMap<StreamId, MmrFrontier>, anyhow::Error> {
	let storage = block.storage();
	let mut frontiers = BTreeMap::new();
	let query = subxt::dynamic::storage("SpecMessaging", "OutboundFrontier", Vec::<Value>::new());
	let mut entries = storage.iter(query).await?;
	while let Some(entry) = entries.next().await {
		let entry = entry?;
		let frontier = MmrFrontier::decode(&mut &entry.value.into_encoded()[..])?;
		frontiers.insert(map_key(&entry.key_bytes)?, frontier);
	}
	Ok(frontiers)
}
