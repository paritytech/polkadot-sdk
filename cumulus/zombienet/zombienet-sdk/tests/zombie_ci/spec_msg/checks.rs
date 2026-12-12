// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Following deliveries and checking what the chains finalize.

use super::*;

/// Send an XCM `SENDER -> RECEIVER` over the open channel and follow it to execution, logging
/// checkpoints 2 to 6.
pub(super) async fn send_and_follow(
	relay: &OnlineClient<PolkadotConfig>,
	sender: &OnlineClient<PolkadotConfig>,
	receiver: &OnlineClient<PolkadotConfig>,
) -> Result<(), anyhow::Error> {
	log::info!("Sending an XCM {SENDER} -> {RECEIVER}");
	// Subscribe before sending and skip earlier blocks that may still be awaiting finality.
	let before_send = receiver.blocks().at(best_hash(receiver).await?).await?.number();
	let receiver_blocks = receiver.blocks().subscribe_finalized().await?;
	let sent = sender.blocks().at(sudo(sender, send_xcm_to(RECEIVER)).await?).await?;
	let root = committed_root(&sent)
		.ok_or_else(|| anyhow!("send block #{} commits no `StreamsRoot`", sent.number()))?;
	let id = event_field(&sent, "PolkadotXcm", "Sent", "message_id")
		.await?
		.map(|id| flatten(&id))
		.filter(|id| id.len() == 32)
		.map(|id| H256::from_slice(&id))
		.ok_or_else(|| anyhow!("no `PolkadotXcm::Sent` message id in the send block"))?;
	log::info!(
		"Checkpoint 2/6, send: {SENDER} block #{} holds `PolkadotXcm::Sent` with message id \
		 {id:?} and commits `StreamsRoot` {root:?} in its SPMS digest, its `Provides`",
		sent.number(),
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

	follow_delivery(receiver, receiver_blocks, before_send, id, root, &committed).await?;
	Ok(())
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

#[derive(Default)]
pub(super) struct V3Receipts {
	verified: BTreeSet<CandidateHash>,
	included: BTreeSet<CandidateHash>,
}

impl V3Receipts {
	pub(super) fn check_included(&self) -> anyhow::Result<()> {
		let count = self.verified.intersection(&self.included).count();
		anyhow::ensure!(
			count > 0,
			"no finalized inclusion of a V3 receiver candidate with verified Requires"
		);
		log::info!("Verified Requires for {count} included V3 receiver candidates");
		Ok(())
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
			if candidate.descriptor.version() == polkadot_primitives::CandidateDescriptorVersion::V3
			{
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
	v3: &mut V3Receipts,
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
				if receipt.descriptor.para_id() == RECEIVER.into() &&
					receipt.descriptor.version() == CandidateDescriptorVersion::V3
				{
					v3.included.insert(receipt.hash());
				}
			}
		}
		for read in backed_reads(relay, &block, relay_parent_offset).await? {
			if read.newest == Some(read.required) {
				newest_count += 1;
			} else {
				older_count += 1;
			}
			if read.receipt.descriptor.version() == CandidateDescriptorVersion::V3 {
				v3.verified.insert(read.receipt.hash());
			}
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

/// Follow the receiver's finalized blocks after `before_send` until the XCM executes, logging the
/// block that consumed the sender's stream and the one that executed the XCM. The consumption must
/// reach the stream entry that `root`, the send block's `StreamsRoot`, commits (`committed`), and
/// the executed XCM must carry the sent message `id`.
pub(super) async fn follow_delivery(
	receiver: &OnlineClient<PolkadotConfig>,
	mut blocks: StreamOfResults<Block<PolkadotConfig, OnlineClient<PolkadotConfig>>>,
	before_send: u32,
	id: H256,
	root: H256,
	committed: &BTreeMap<StreamId, MmrFrontier>,
) -> Result<(), anyhow::Error> {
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
				if let Some(streams) = record.entries.get(&ParaId::from(SENDER)) {
					for (stream, interval) in streams {
						// The sender may send again before the receiver consumes: the block then
						// reaches past the sent leaf, under a newer root.
						let reaches = committed.get(stream).is_some_and(|sent| {
							interval.end.leaf_count() > sent.leaf_count() ||
								interval.end.root() == sent.root()
						});
						if !reaches {
							return Err(anyhow!(
								"{RECEIVER} block #{} consumed {stream:?} up to leaf {}, short of \
								 the entry {root:?} commits",
								block.number(),
								interval.end.leaf_count(),
							));
						}
						log::info!(
							"Checkpoint 4/6, consume: {RECEIVER} block #{} consumed {stream:?} up \
							 to leaf {}, fetched from {SENDER}'s collator. It reaches the stream \
							 root `StreamsRoot` {root:?} commits; its consumption record becomes \
							 the candidate's `Requires`",
							block.number(),
							interval.end.leaf_count(),
						);
					}
					log::info!(
						"Checkpoint 5/6: {RECEIVER} block #{} consumed from {SENDER} \
						 in checkpoint 4, so its candidate carried `Requires`. \
						 The block finalized, so the relay matched that root \
						 against the sender's provides window",
						block.number(),
					);
					consumed = true;
				}
			}
			for event in block.events().await?.iter() {
				let event = event?;
				if event.pallet_name() != "MessageQueue" || event.variant_name() != "Processed" {
					continue;
				}
				let values = event.field_values()?;
				if values.at("id").map(flatten) != Some(id.0.to_vec()) {
					continue;
				}
				let fields = format!("{values:?}");
				if !fields.contains("SpecMsg") || !fields.contains("Bool(true)") {
					return Err(anyhow!("XCM {id:?} not executed over spec-msg: {fields}"));
				}
				if !consumed {
					return Err(anyhow!("XCM executed before any block consumed it"));
				}
				let field = |name| values.at(name).map(ToString::to_string).unwrap_or_default();
				log::info!(
					"Checkpoint 6/6, execute: {RECEIVER} block #{} `MessageQueue::Processed`: id \
					 {id:?}, the sent message id; origin {}, success {}",
					block.number(),
					field("origin"),
					field("success"),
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
