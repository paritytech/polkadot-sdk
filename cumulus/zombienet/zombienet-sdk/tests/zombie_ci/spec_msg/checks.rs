// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Following deliveries and checking what the chains finalize.

use super::*;

/// Send an XCM `SENDER -> RECEIVER` over the open channel and follow it to execution, logging
/// checkpoints 2 to 6. Return the message ID for observers on other nodes.
pub(super) async fn send_and_follow(
	relay: &OnlineClient<PolkadotConfig>,
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> anyhow::Result<Vec<u8>> {
	log::info!("Sending an XCM {SENDER} -> {RECEIVER}");
	// A competing fork can finalize the XCM below the pre-send best height.
	let before_send = finalized_number(receiver).await?;
	let receiver_blocks = receiver.blocks().subscribe_finalized().await?;
	let (hash, ids) = submit_sudo(sender, send_xcm_to(RECEIVER), true).await?;
	let [id] = ids.as_slice() else { return Err(anyhow!("expected one XCM send")) };
	anyhow::ensure!(id.len() == 32, "invalid sent XCM ID");
	let sent = sender.blocks().at(hash).await?;
	let root = committed_root(&sent)
		.ok_or_else(|| anyhow!("send block #{} commits no `StreamsRoot`", sent.number()))?;
	log::info!(
		"Checkpoint 2/6, send: {SENDER} block #{} holds `PolkadotXcm::Sent` with message id \
		 0x{} and commits `StreamsRoot` {root:?} in its SPMS digest, its `Provides`",
		sent.number(),
		hex::encode(id),
	);
	let committed = committed_stream_roots(&sent).await?;
	let entries = committed.iter().map(|(stream, f)| (*stream, f.root().0)).collect();
	if streams_root(&entries).map(|r| r.0 .0) != Some(root.0) {
		return Err(anyhow!("{SENDER}'s stream state does not rebuild the committed root"));
	}

	// A bundle provides only its last root, so the relay records that root or a later one.
	let newest_from_send = || async {
		let newest: Option<H256> = call_at(
			relay,
			None,
			"ParachainHost_newest_included_provides",
			&ParaId::from(SENDER).encode(),
		)
		.await?;
		match newest {
			Some(newest) => committed_since(sender, newest, sent.number()).await,
			None => Ok(None),
		}
	};
	wait_for("the relay chain to hold a root from the send block on", || async {
		Ok(newest_from_send().await?.is_some())
	})
	.await?;
	let provided_by = newest_from_send().await?.unwrap_or_default();
	log::info!(
		"Checkpoint 3/6, relay: at relay block #{}, `newest_included_provides({SENDER})` is the \
		 root {SENDER} block #{provided_by} committed, at or after the send: its candidate was \
		 included and its `Provides` recorded",
		relay.blocks().at_latest().await?.number(),
	);

	let target = committed
		.get(&out_channel().data_stream())
		.ok_or_else(|| anyhow!("the send block has no stream to {RECEIVER}"))?;
	follow_delivery(receiver, receiver_blocks, before_send, &ids, root, target).await?;
	Ok(id.clone())
}

pub(super) async fn check_destination(
	mut blocks: StreamOfResults<Block<PolkadotConfig, OnlineClient<PolkadotConfig>>>,
	dest: u32,
	routes: &BTreeMap<Vec<u8>, (u32, u32)>,
) -> Result<(), anyhow::Error> {
	let expected = routes.values().filter(|(_, to)| *to == dest).count();
	let mut received = BTreeSet::new();
	while let Some(block) = blocks.next().await {
		let block = block?;
		let complete_before = received.len() == expected;
		for event in block.events().await?.iter() {
			let event = event?;
			if event.pallet_name() != "MessageQueue" || event.variant_name() != "Processed" {
				continue;
			}
			let (id, origin, _, success) =
				<(H256, AggregateMessageOrigin, frame_support::weights::Weight, bool)>::decode_all(
					&mut event.field_bytes(),
				)?;
			let Some(&(from, to)) = routes.get(id.as_bytes()) else { continue };
			let queue = InboundQueueId { sender: from.into(), domain: 0 };
			anyhow::ensure!(
				dest == to && origin == AggregateMessageOrigin::SpecMsg(queue),
				"XCM {id:#x} expected {from} -> {to}, got {origin:?} on {dest}"
			);
			anyhow::ensure!(success && received.insert(id), "failed or repeated XCM {id:#x}");
			log::info!(
				"XCM {id:#x} finalized on route {from} -> {dest} at block #{}",
				block.number()
			);
		}
		if complete_before {
			return Ok(());
		}
	}
	Err(anyhow!("finalized block subscription ended on {dest}"))
}

pub(super) async fn wait_for_routed_messages(
	blocks: &mut StreamOfResults<Block<PolkadotConfig, OnlineClient<PolkadotConfig>>>,
	expected: &BTreeMap<Vec<u8>, &str>,
	received: &mut BTreeSet<Vec<u8>>,
) -> Result<(), anyhow::Error> {
	while let Some(block) = blocks.next().await {
		let block = block?;
		check_routed_block(&block, expected, received).await?;
		if received.len() == expected.len() {
			return Ok(());
		}
	}
	Err(anyhow!("destination block subscription ended"))
}

pub(super) async fn check_routed_block(
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	expected: &BTreeMap<Vec<u8>, &str>,
	received: &mut BTreeSet<Vec<u8>>,
) -> Result<(), anyhow::Error> {
	for event in block.events().await?.iter() {
		let event = event?;
		if event.pallet_name() != "MessageQueue" || event.variant_name() != "Processed" {
			continue;
		}
		let fields = event.field_values()?;
		let Some(id) = fields.at("id").map(flatten) else { continue };
		let Some(&route) = expected.get(&id) else { continue };
		let origin = fields.at("origin").ok_or_else(|| anyhow!("missing message origin"))?;
		anyhow::ensure!(
			matches!(&origin.value, ValueDef::Variant(v) if v.name == route),
			"expected {route} for {id:?}, got {origin:?}"
		);
		anyhow::ensure!(
			fields.at("success").and_then(|v| v.as_bool()) == Some(true),
			"execution failed for {id:?}"
		);
		anyhow::ensure!(received.insert(id.clone()), "repeated {id:?}");
		log::info!(
			"XCM 0x{} finalized via {route} at receiver block #{}",
			hex::encode(id),
			block.number()
		);
	}
	Ok(())
}

/// The test relay supports both versions. Penpal's scheduling verifier selects one.
pub(super) async fn receiver_version(
	receiver: &OnlineClient<PolkadotConfig>,
) -> anyhow::Result<CandidateDescriptorVersion> {
	let v3 = call_at(receiver, None, "SchedulingV3EnabledApi_scheduling_v3_enabled", &[]).await?;
	Ok(if v3 { CandidateDescriptorVersion::V3 } else { CandidateDescriptorVersion::V2 })
}

#[derive(Default)]
pub(super) struct ReceiverReceipts {
	verified: BTreeSet<CandidateHash>,
	included: BTreeMap<CandidateHash, CandidateDescriptorVersion>,
}

impl ReceiverReceipts {
	pub(super) fn check_included(
		&self,
		expected: CandidateDescriptorVersion,
	) -> anyhow::Result<()> {
		let count = self
			.verified
			.iter()
			.filter(|hash| self.included.get(*hash) == Some(&expected))
			.count();
		anyhow::ensure!(
			count > 0,
			"no finalized inclusion of a {expected:?} receiver candidate with verified Requires"
		);
		log::info!("Verified Requires for {count} included {expected:?} receiver candidates");
		Ok(())
	}
}

#[test]
fn verified_receipt_must_match_the_included_hash_and_scheduling_version() {
	use CandidateDescriptorVersion::{V2, V3};
	for (expected, other) in [(V2, V3), (V3, V2)] {
		let mut receipts = ReceiverReceipts::default();
		let hash = CandidateHash(H256::repeat_byte(1));
		receipts.verified.insert(hash);
		receipts.included.insert(CandidateHash(H256::repeat_byte(2)), expected);
		receipts.included.insert(hash, other);
		assert!(receipts.check_included(expected).is_err());
		receipts.included.insert(hash, expected);
		assert!(receipts.check_included(expected).is_ok());
	}
}

pub(super) struct BackedRead {
	pub(super) receipt: CandidateReceiptV2<H256>,
	pub(super) required: H256,
	pub(super) newest: Option<H256>,
}

/// Read consuming receiver receipts and verify each requirement at its own submission context.
pub(super) async fn backed_reads(
	relay: &OnlineClient<PolkadotConfig>,
	block: &Block<PolkadotConfig, OnlineClient<PolkadotConfig>>,
	relay_parent_offset: u32,
) -> anyhow::Result<Vec<BackedRead>> {
	let mut reads = Vec::new();
	for xt in block.extrinsics().await?.iter() {
		if xt.pallet_name()? != "ParaInherent" || xt.variant_name()? != "enter" {
			continue;
		}
		let inherent: polkadot_primitives::InherentData =
			DecodeAll::decode_all(&mut xt.field_bytes())?;
		for backed in inherent.backed_candidates {
			let candidate = backed.candidate();
			if candidate.descriptor.para_id() != RECEIVER.into() {
				continue;
			}
			let signals = candidate.commitments.ump_signals().map_err(|e| anyhow!("{e:?}"))?;
			let Some(required) = signals.requires().and_then(|set| set.get(SENDER.into())) else {
				continue;
			};
			let mut at = candidate.descriptor.scheduling_parent();
			if candidate.descriptor.version() == CandidateDescriptorVersion::V3 {
				for _ in 0..relay_parent_offset {
					at = relay.blocks().at(at).await?.header().parent_hash;
				}
			}
			let newest: Option<polkadot_primitives::StreamsRoot> = call_at(
				relay,
				Some(at),
				"ParachainHost_newest_included_provides",
				&ParaId::from(SENDER).encode(),
			)
			.await?;
			if newest.as_ref() != Some(required) {
				let window: Vec<polkadot_primitives::StreamsRoot> = call_at(
					relay,
					Some(at),
					"ParachainHost_recent_provides",
					&ParaId::from(SENDER).encode(),
				)
				.await?;
				anyhow::ensure!(
					window.contains(required),
					"receiver requires {required:?} outside the sender's window at {at:?}"
				);
			}
			reads.push(BackedRead {
				receipt: candidate.to_plain(),
				required: required.0,
				newest: newest.map(|root| root.0),
			});
		}
	}
	Ok(reads)
}

/// Check the receiver's Requires against the roots eligible at each submission parent.
pub(super) async fn check_fork_requires(
	relay: &OnlineClient<PolkadotConfig>,
	checked_through: &mut u32,
	relay_parent_offset: u32,
	receipts: &mut ReceiverReceipts,
) -> anyhow::Result<(usize, usize)> {
	let mut block = relay.blocks().at_latest().await?;
	let finalized = block.number();
	let mut newest_count = 0;
	let mut older_count = 0;
	while block.number() > *checked_through {
		for event in block.events().await?.iter() {
			let event = event?;
			if event.pallet_name() == "ParaInclusion" && event.variant_name() == "CandidateIncluded"
			{
				let receipt = CandidateReceiptV2::<H256>::decode(&mut event.field_bytes())?;
				if receipt.descriptor.para_id() == RECEIVER.into() {
					receipts.included.insert(receipt.hash(), receipt.descriptor.version());
				}
			}
		}
		for read in backed_reads(relay, &block, relay_parent_offset).await? {
			if read.newest == Some(read.required) {
				newest_count += 1;
			} else {
				older_count += 1;
			}
			receipts.verified.insert(read.receipt.hash());
		}
		block = relay.blocks().at(block.header().parent_hash).await?;
	}
	*checked_through = finalized;
	Ok((newest_count, older_count))
}

/// Poll `check` until it holds, or fail.
pub(super) async fn wait_for<F, Fut>(what: &str, check: F) -> Result<(), anyhow::Error>
where
	F: Fn() -> Fut,
	Fut: Future<Output = Result<bool, anyhow::Error>>,
{
	log::info!("Waiting for {what}");
	for _ in 0..50 {
		if check().await? {
			log::info!("Done: {what}");
			return Ok(());
		}
		tokio::time::sleep(Duration::from_secs(6)).await;
	}
	Err(anyhow!("timed out waiting for {what}"))
}

/// Check consumption and execution separately because the queue can execute the XCM later.
async fn follow_delivery(
	receiver: &OnlineClient<PolkadotConfig>,
	mut blocks: StreamOfResults<Block<PolkadotConfig, OnlineClient<PolkadotConfig>>>,
	before_send: u32,
	ids: &[Vec<u8>],
	root: H256,
	target: &MmrFrontier,
) -> anyhow::Result<()> {
	log::info!("Following {RECEIVER}'s finalized blocks");
	let mut consumed = false;
	let follow = async {
		while let Some(block) = blocks.next().await {
			let block = block?;
			if block.number() <= before_send {
				continue;
			}
			if !consumed {
				let record: ConsumptionRecord =
					call_at(receiver, Some(block.hash()), "SpecMsgApi_consumption_record", &[])
						.await?;
				let stream = out_channel().data_stream();
				if let Some((_, interval)) = record
					.entries
					.get(&ParaId::from(SENDER))
					.and_then(|streams| streams.iter().find(|(s, _)| *s == stream))
				{
					// Earlier sends can still be awaiting finality when we subscribe.
					let end = interval.end.leaf_count();
					if end >= target.leaf_count() {
						anyhow::ensure!(
							end > target.leaf_count() || interval.end.root() == target.root(),
							"{RECEIVER} block #{} consumed a different prefix of {stream:?}",
							block.number()
						);
						log::info!(
							"Checkpoint 4/6, consume: {RECEIVER} block #{} consumed {stream:?} up \
							 to leaf {end}, reaching the entry that {root:?} commits",
							block.number(),
						);
						log::info!(
							"Checkpoint 5/6: the consuming block finalized, so the relay matched \
							 its candidate's `Requires` against the sender's provides window",
						);
						consumed = true;
					}
				}
			}
			let delivered = delivered_ids(&block, ids).await?;
			if !delivered.is_empty() {
				anyhow::ensure!(consumed, "XCM executed before its stream was consumed");
				anyhow::ensure!(
					delivered.len() == 1,
					"XCM executed twice in block #{}",
					block.number()
				);
				log::info!(
					"Checkpoint 6/6, execute: {RECEIVER} block #{} `MessageQueue::Processed`: id \
					 0x{}, origin SpecMsg, success true",
					block.number(),
					hex::encode(&delivered[0]),
				);
				return Ok(());
			}
		}
		Err(anyhow!("receiver block subscription ended"))
	};
	tokio::time::timeout(Duration::from_secs(300), follow)
		.await
		.map_err(|_| anyhow!("XCM not executed within 5 minutes"))?
}
