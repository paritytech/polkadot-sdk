// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Edge cases on the relay chain: a withheld sender candidate, resubmission under an older root,
//! and relay forks.

use super::*;

/// Sender candidates that are backed but never included. The validators run Malus
/// `withhold-availability`: while the gate file holds the sender's included root, they withhold the
/// chunks of every sender candidate that provides another root. The receiver reads only included
/// roots, so it consumes nothing from the sender until the gate is removed, and then executes the
/// XCM once.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the malus binary"]
async fn spec_msg_waits_for_a_withheld_sender_candidate() -> Result<(), anyhow::Error> {
	init_logger();
	let control = tempfile::tempdir()?;
	let gate = control.path().join("withhold");
	let network = spawn_network(NetworkMode::Withhold { para: SENDER, gate: gate.clone() }).await?;
	let (relay, sender, receiver) = clients(&network).await?;
	let newest = |relay: OnlineClient<PolkadotConfig>, at: Option<H256>| async move {
		call_at::<Option<H256>>(
			&relay,
			at,
			"ParachainHost_newest_included_provides",
			&ParaId::from(SENDER).encode(),
		)
		.await?
		.ok_or_else(|| anyhow!("{SENDER} has no included root"))
	};
	let test = async {
		open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;
		// The gate needs an included sender root before withholding the next send.
		send_and_follow(&relay, &sender, &receiver).await?;
		let baseline = newest(relay.clone(), None).await?;
		std::fs::write(&gate, baseline.0)?;
		anyhow::ensure!(
			newest(relay.clone(), None).await? == baseline,
			"sender root moved at the gate"
		);
		log::info!("Gate armed at {SENDER}'s included root {baseline:?}");

		let mut relay_blocks = relay.blocks().subscribe_finalized().await?;
		let mut receiver_blocks = receiver.blocks().subscribe_finalized().await?;
		let mut sender_blocks = sender.blocks().subscribe_finalized().await?;
		let before = inbound_count(&receiver).await?;
		// Finalized, so every fork that later carries the send descends from it.
		let floor = finalized_number(&sender).await?;
		let (sent, ids, extrinsic) =
			submit_sudo_tracked(&sender, send_xcm_to(RECEIVER), false).await?;
		let [id] = ids.as_slice() else { return Err(anyhow!("expected one send")) };
		// The send's id on every fork it was seen on; each fork's block entropy can change it.
		let mut fork_ids = BTreeSet::from([id.clone()]);
		let sent_at = sender.blocks().at(sent).await?.number();
		log::info!("Sent {id:?} at {SENDER} block #{sent_at} {sent:?} while withheld");

		// Hold the gate until a sender candidate that carries the send was backed at relay
		// block B and left unincluded at D, and a receiver candidate included in (B, D] with its
		// relay parent in [B, D) had not consumed the sent leaf. A candidate leaves by timing out
		// or, without an event, when a session change drains every candidate pending
		// availability: on short sessions the timeout never fires. Finalized relay blocks form one
		// branch, so every block below lies on it.
		let mut branch = BTreeMap::new();
		let mut backed = BTreeMap::new();
		let mut windows = Vec::new();
		let mut included = Vec::new();
		let withheld = async {
			loop {
				tokio::select! {
					block = relay_blocks.next() => {
						let block = block.ok_or_else(|| anyhow!("relay finality ended"))??;
						let number = block.number();
						branch.insert(block.hash(), number);
						for event in block.events().await?.iter() {
							let event = event?;
							if (event.pallet_name(), event.variant_name()) == ("Session", "NewSession") {
								windows.extend(std::mem::take(&mut backed).into_values().map(|b| (b, number)));
								continue;
							}
							if event.pallet_name() != "ParaInclusion" {
								continue;
							}
							let fields = event.field_values()?;
							let descriptor = fields.at(0).and_then(|r| r.at("descriptor"));
							let para = descriptor.and_then(|d| {
								d.at("para_id")
									.and_then(|id| id.at(0).or(Some(id)))
									.and_then(|v| v.as_u128())
							});
							let parent = descriptor
								.and_then(|d| d.at("relay_parent"))
								.map(|p| H256::from_slice(&flatten(p)));
							let head = fields.at(1).map(flatten).unwrap_or_default();
							let hash = H256::from(sp_crypto_hashing::blake2_256(&head));
							match (para.map(|p| p as u32), event.variant_name()) {
								(Some(SENDER), "CandidateBacked") => {
									if let Some((_, ids)) =
										fork_send(&sender, hash, floor, extrinsic).await?
									{
										let [fork_id] = ids.as_slice() else {
											return Err(anyhow!("expected one send"));
										};
										log::info!(
											"Relay #{number}: backed {SENDER} {hash:?} with the send as {:?}",
											H256::from_slice(fork_id),
										);
										fork_ids.insert(fork_id.clone());
										backed.insert(hash, number);
									}
								},
								(Some(SENDER), "CandidateTimedOut") => {
									if let Some(b) = backed.remove(&hash) {
										windows.push((b, number));
									}
								},
								(Some(SENDER), "CandidateIncluded") => {
									anyhow::ensure!(
										!backed.contains_key(&hash),
										"withheld {SENDER} candidate {hash:?} included at relay #{number}",
									);
									let root = newest(relay.clone(), Some(block.hash())).await?;
									anyhow::ensure!(
										root == baseline,
										"withheld root {root:?} was included at relay #{number}",
									);
								},
								(Some(RECEIVER), "CandidateIncluded") => {
									let parent = parent.ok_or_else(|| anyhow!("receipt without relay parent"))?;
									included.push((number, parent, hash));
								},
								_ => {},
							}
						}
						for &(b, d) in &windows {
							for &(r, parent, head) in &included {
								let Some(&p) = branch.get(&parent) else { continue };
								if !(b < r && r <= d && b <= p && p < d) {
									continue;
								}
								let states =
									channel_map_at::<InChannelId, InChannelState>(&receiver, "InChannels", head)
										.await?;
								let at = states.get(&in_channel()).map(|s| s.frontier.leaf_count());
								anyhow::ensure!(
									at == Some(before),
									"{RECEIVER} head {head:?} included at relay #{r} consumed up to {at:?}",
								);
								return Ok::<_, anyhow::Error>((b, d, r, p, head));
							}
						}
					},
					block = receiver_blocks.next() => {
						let block = block.ok_or_else(|| anyhow!("receiver finality ended"))??;
						let record: ConsumptionRecord = call_at(
							&receiver,
							Some(block.hash()),
							"SpecMsgApi_consumption_record",
							&[],
						)
						.await?;
						// Earlier finalized blocks may still show the baseline message consumed before the send.
						let past = record.entries.get(&ParaId::from(SENDER)).is_some_and(|streams| {
							streams.iter().any(|(_, i)| i.end.leaf_count() > before)
						});
						anyhow::ensure!(
							!past,
							"{RECEIVER} block #{} consumed {SENDER}'s withheld leaf",
							block.number(),
						);
					},
				}
			}
		};
		let (b, d, r, p, head) =
			tokio::time::timeout(Duration::from_secs(300), withheld).await.map_err(|_| {
				anyhow!(
					"no receiver inclusion inside a withheld window within 5 minutes: windows \
					 {windows:?}, {} still backed",
					backed.len(),
				)
			})??;
		log::info!(
			"Withheld: {SENDER}'s send backed at relay #{b}, dropped unincluded at #{d}; {RECEIVER} \
			 head {head:?} with relay parent #{p}, included at #{r}, had consumed {before} leaves"
		);
		// The relay drops a receiver candidate whose `Requires` it cannot match with a debug line.
		// Count it only where the target is shown to log.
		for validator in network.relaychain().nodes() {
			let name = validator.name();
			let logs = validator.logs().await?;
			anyhow::ensure!(
				logs.contains("runtime::inclusion-inherent") &&
					logs.contains("[process_inherent_data]"),
				"{name} does not log runtime::inclusion-inherent at debug"
			);
			let drops = logs
				.lines()
				.filter(|l| {
					l.contains("Dropping candidate") && l.contains(&format!("for para {RECEIVER}"))
				})
				.count();
			anyhow::ensure!(drops == 0, "{name} dropped {drops} {RECEIVER} candidates");
		}

		std::fs::remove_file(&gate)?;
		log::info!("Gate removed");
		// The send's block was abandoned with its candidates, and the pool re-includes the call.
		// The message id mixes in the block's intrablock entropy, so the canonical send can carry
		// another id.
		let canonical = async {
			while let Some(block) = sender_blocks.next().await {
				let block = block?;
				if let Some(ids) = sent_by(&block, extrinsic).await? {
					let [id] = ids.as_slice() else {
						return Err(anyhow!("expected one send"));
					};
					return Ok((block.number(), id.clone()));
				}
			}
			Err(anyhow!("sender finality ended"))
		};
		let (canonical_at, canonical) = tokio::time::timeout(Duration::from_secs(300), canonical)
			.await
			.map_err(|_| anyhow!("the send did not finalize within 5 minutes of release"))??;
		log::info!("Send finalized at {SENDER} block #{canonical_at} with id {canonical:?}");
		fork_ids.insert(canonical.clone());
		let watched: Vec<_> = fork_ids.iter().cloned().collect();
		let mut executed = Vec::new();
		let mut after = 0;
		let released = async {
			while let Some(block) = receiver_blocks.next().await {
				let block = block?;
				executed.extend(delivered_ids(&block, &watched).await?);
				anyhow::ensure!(executed.len() <= 1, "the send executed twice: {executed:?}");
				if !executed.is_empty() {
					after += 1;
					// A few more blocks would show a second execution.
					if after > 3 {
						return Ok(());
					}
				}
			}
			Err(anyhow!("receiver finality ended"))
		};
		tokio::time::timeout(Duration::from_secs(300), released)
			.await
			.map_err(|_| anyhow!("the send was not executed within 5 minutes of release"))??;
		anyhow::ensure!(
			executed == [canonical.clone()],
			"executed {executed:?} of the send's ids {watched:?}, not the canonical one"
		);
		anyhow::ensure!(
			newest(relay.clone(), None).await? != baseline,
			"sender root never included"
		);
		log::info!("Released: {canonical:?} executed once");
		Ok(())
	};
	let result = tokio::time::timeout(Duration::from_secs(900), test).await;
	network.destroy().await?;
	result.map_err(|_| anyhow!("withheld sender test exceeded 15 minutes"))?
}

/// The longest the fork test sends traffic while waiting for a sender block to be reorged away:
/// `SPEC_MSG_FORK_SECS`, 1200 by default.
fn fork_secs() -> u64 {
	std::env::var("SPEC_MSG_FORK_SECS")
		.ok()
		.and_then(|s| s.parse().ok())
		.unwrap_or(1200)
}

/// What the fork test saw on the relay chain.
#[derive(Default)]
struct ForkLog {
	/// Every relay block imported, with its number and the sender heads it included.
	imported: BTreeMap<H256, (u32, Vec<[u8; 32]>)>,
	finalized: std::collections::BTreeSet<H256>,
	finalized_number: u32,
	/// `newest_included_provides(SENDER)` at best blocks, each distinct root once, in order.
	roots: Vec<H256>,
	/// Best blocks whose newest root was one seen before the latest: the receiver's root went
	/// back.
	backs: u32,
}

/// Relay blocks below the finalized height a block counts as settled at. A fork often re-includes
/// an abandoned block's candidate a block or two later.
const SETTLED_DEPTH: u32 = 3;

impl ForkLog {
	/// Up to `SETTLED_DEPTH` below the last finalized block: the relay blocks seen, those
	/// abandoned, those of them that included a sender candidate, and the sender heads they
	/// included that the final chain never did, each a sender block its chain reorged away.
	fn counts(&self) -> (usize, usize, usize, usize) {
		let settled_at = self.finalized_number.saturating_sub(SETTLED_DEPTH);
		let settled: Vec<_> = self.imported.iter().filter(|(_, (n, _))| *n <= settled_at).collect();
		let (finalized, abandoned): (Vec<_>, Vec<_>) =
			settled.iter().partition(|(hash, _)| self.finalized.contains(hash));
		let canonical: std::collections::BTreeSet<_> =
			finalized.iter().flat_map(|(_, (_, heads))| heads.iter()).collect();
		let with_inclusion = abandoned.iter().filter(|(_, (_, heads))| !heads.is_empty()).count();
		let dropped: std::collections::BTreeSet<_> = abandoned
			.iter()
			.flat_map(|(_, (_, heads))| heads.iter())
			.filter(|head| !canonical.contains(head))
			.collect();
		(settled.len(), abandoned.len(), with_inclusion, dropped.len())
	}
}

/// Keep the receiver's original candidate unavailable, and every node of the sender offline, until
/// the relay includes the first send's consumption under an older, still eligible sender root.
/// Under V3 the retry is the same sealed head at another scheduling parent. Under V2 it is a
/// rebuilt block, since the relay parent is part of the block. Peers are discovered, so no single
/// peer can be cut off: the sender collator, the only node of the sender, is paused once the relay
/// backed its block with the second send, before the relay includes it. So no node can serve the
/// newer root the receiver then reads, and the retry needs no fetch.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the malus binary"]
async fn spec_msg_resubmits_a_sealed_head_under_an_older_root() -> anyhow::Result<()> {
	init_logger();
	let control = tempfile::tempdir()?;
	let gate = control.path().join("withhold");
	let network =
		spawn_network(NetworkMode::Withhold { para: RECEIVER, gate: gate.clone() }).await?;
	let test = async {
		let (relay, sender, receiver) = clients(&network).await?;
		let version = receiver_version(&receiver).await?;
		let consumes = |head| {
			let receiver = receiver.clone();
			async move {
				let lanes =
					channel_map_at::<InChannelId, InChannelState>(&receiver, "InChannels", head)
						.await?;
				anyhow::Ok(lanes.get(&in_channel()).map_or(0, |lane| lane.frontier.leaf_count()))
			}
		};
		open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;
		let offset =
			call_at(&receiver, None, "RelayParentOffsetApi_relay_parent_offset", &[]).await?;
		let mut blocks = relay.blocks().subscribe_finalized().await?;
		let delivered = receiver.blocks().subscribe_finalized().await?;
		// From here the validators withhold the receiver's candidates, so its first consuming
		// candidate stays unincluded.
		std::fs::write(&gate, [])?;
		let (sent, first_ids) = submit_sudo(&sender, send_xcm_to(RECEIVER), true).await?;
		let sent_end = sent_count_at(&sender, 0, sent).await?;
		anyhow::ensure!(sent_end > 0, "missing first send");
		// Version discovery can publish another root before the receiver reads the transfer.
		// Identify the sealed bundle by what it consumed, then take its root from the actual
		// receipt.
		let (first, first_root) = 'backed: loop {
			let block = blocks
				.next()
				.await
				.ok_or_else(|| anyhow!("relay finality ended before backing"))??;
			for read in backed_reads(&relay, &block, offset).await? {
				if read.receipt.descriptor.version() != version ||
					read.newest != Some(read.required)
				{
					continue;
				}
				if consumes(read.receipt.descriptor.para_head()).await? >= sent_end {
					break 'backed (read.receipt, read.required);
				}
			}
		};
		let head = first.descriptor.para_head();
		log::info!("Original receiver head {head:?} backed under {first_root:?}");
		// Backing needs the sender collator; inclusion and the receiver's read of the new root do
		// not. Pause it in between, so nothing can serve the root the receiver reads next.
		let collator = network.get_node(SENDER_COLLATOR)?;
		let mut best = relay.blocks().subscribe_best().await?;
		let (sent, second_ids) = submit_sudo(&sender, send_xcm_to(RECEIVER), false).await?;
		let sent_block = sender.blocks().at(sent).await?;
		let second_root =
			committed_root(&sent_block).ok_or_else(|| anyhow!("second send had no root"))?;
		anyhow::ensure!(first_root != second_root, "the sender root did not advance");
		let backed_at = tokio::time::timeout(Duration::from_secs(120), async {
			while let Some(block) = best.next().await {
				let block = block?;
				for event in block.events().await?.iter() {
					let event = event?;
					if event.pallet_name() != "ParaInclusion" ||
						event.variant_name() != "CandidateBacked"
					{
						continue;
					}
					let receipt = CandidateReceiptV2::<H256>::decode(&mut event.field_bytes())?;
					if receipt.descriptor.para_id() != SENDER.into() {
						continue;
					}
					// A bundle's head is its last block, which can come after the send.
					let mut head = sender.blocks().at(receipt.descriptor.para_head()).await?;
					while head.number() > sent_block.number() {
						head = sender.blocks().at(head.header().parent_hash).await?;
					}
					if head.hash() == sent {
						return Ok(block.number());
					}
				}
			}
			Err(anyhow!("relay best block subscription ended"))
		})
		.await
		.map_err(|_| anyhow!("the relay never backed {SENDER}'s block {sent:?}"))??;
		collator.pause().await?;
		log::info!(
			"Paused {SENDER_COLLATOR}, {SENDER}'s only node, once relay #{backed_at} backed the \
			 block publishing {second_root:?}"
		);

		let mut retries = BTreeSet::new();
		'included: loop {
			let block = blocks
				.next()
				.await
				.ok_or_else(|| anyhow!("relay finality ended before retry"))??;
			for read in backed_reads(&relay, &block, offset).await? {
				let descriptor = &read.receipt.descriptor;
				if descriptor.version() != version || read.newest != Some(second_root) {
					continue;
				}
				let retry = if version == CandidateDescriptorVersion::V3 {
					descriptor.para_head() == head &&
						descriptor.scheduling_parent() != first.descriptor.scheduling_parent()
				} else {
					descriptor.para_head() != head &&
						consumes(descriptor.para_head()).await? >= sent_end
				};
				if !retry {
					continue;
				}
				// Any cached root before the second send qualifies, not only the original's.
				anyhow::ensure!(read.required != second_root, "retry used the unservable root");
				if version == CandidateDescriptorVersion::V3 {
					anyhow::ensure!(
						descriptor.relay_parent() == first.descriptor.relay_parent(),
						"execution parent changed"
					);
				}
				if retries.is_empty() {
					std::fs::remove_file(&gate)?;
					log::info!(
						"{version:?} retry {:?} of {head:?} used cached {:?} with newest \
						 {second_root:?}",
						descriptor.para_head(),
						read.required
					);
				}
				retries.insert(read.receipt.hash());
			}
			for event in block.events().await?.iter() {
				let event = event?;
				if event.pallet_name() == "ParaInclusion" &&
					event.variant_name() == "CandidateIncluded"
				{
					let receipt = CandidateReceiptV2::<H256>::decode(&mut event.field_bytes())?;
					if receipt.descriptor.para_id() == RECEIVER.into() &&
						(receipt.descriptor.para_head() == head ||
							retries.contains(&receipt.hash()))
					{
						anyhow::ensure!(
							retries.contains(&receipt.hash()),
							"included head without a verified older-root retry"
						);
						log::info!(
							"Older-root retry included at finalized relay #{}",
							block.number()
						);
						break 'included;
					}
				}
			}
		}
		collator.resume().await?;
		let ([first_id], [second_id]) = (first_ids.as_slice(), second_ids.as_slice()) else {
			return Err(anyhow!("expected one XCM from each send"));
		};
		let routes = BTreeMap::from([
			(first_id.clone(), (SENDER, RECEIVER)),
			(second_id.clone(), (SENDER, RECEIVER)),
		]);
		anyhow::ensure!(routes.len() == 2, "duplicate send IDs");
		check_destination(delivered, RECEIVER, &routes).await
	};
	let result = tokio::time::timeout(Duration::from_secs(600), test).await;
	network.destroy().await?;
	result.map_err(|_| anyhow!("older-root resubmission exceeded ten minutes"))?
}

/// A restarted receiver holds no lift for a sealed block below its best block, so it must request
/// one to submit that block again. The validators withhold the receiver's candidates until at least
/// two sealed blocks consumed, the receiver restarts, and the relay must include an earlier one.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the malus binary and V3 scheduling on penpal"]
async fn spec_msg_restarted_receiver_fetches_lifts_of_a_sealed_block() -> anyhow::Result<()> {
	init_logger();
	let control = tempfile::tempdir()?;
	let gate = control.path().join("withhold");
	let network =
		spawn_network(NetworkMode::Withhold { para: RECEIVER, gate: gate.clone() }).await?;
	let test = async {
		let (relay, sender, receiver) = clients(&network).await?;
		anyhow::ensure!(
			receiver_version(&receiver).await? == CandidateDescriptorVersion::V3,
			"only V3 submits a sealed block again"
		);
		open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;
		let offset =
			call_at(&receiver, None, "RelayParentOffsetApi_relay_parent_offset", &[]).await?;

		// One send per sender block, so several receiver blocks consume.
		while inbound_count(&receiver).await? == 0 {
			submit_sudo(&sender, send_xcm_to(RECEIVER), false).await?;
		}
		std::fs::write(&gate, [])?;
		for _ in 0..3 {
			submit_sudo(&sender, send_xcm_to(RECEIVER), false).await?;
		}
		// The unfinalized blocks that consumed something, but less than the best block.
		let earlier = tokio::time::timeout(Duration::from_secs(180), async {
			loop {
				let finalized = receiver.blocks().at_latest().await?;
				let floor = inbound_count_at(&receiver, finalized.hash()).await?;
				let mut at = receiver.blocks().at(best_hash(&receiver).await?).await?;
				let best = inbound_count_at(&receiver, at.hash()).await?;
				let mut earlier = BTreeSet::new();
				while at.number() > finalized.number() {
					let count = inbound_count_at(&receiver, at.hash()).await?;
					if count > floor && count < best {
						earlier.insert(at.hash());
					}
					at = receiver.blocks().at(at.header().parent_hash).await?;
				}
				if !earlier.is_empty() {
					return anyhow::Ok(earlier);
				}
				tokio::time::sleep(Duration::from_secs(1)).await;
			}
		})
		.await
		.map_err(|_| anyhow!("fewer than two sealed blocks consumed"))??;

		let mut blocks = relay.blocks().subscribe_finalized().await?;
		let collator = network.get_node(RECEIVER_COLLATOR)?;
		collator.restart(None).await?;
		let receiver: OnlineClient<PolkadotConfig> = collator.wait_client().await?;
		let restarted = relay.blocks().at(best_hash(&relay).await?).await?.number();
		log::info!("Restarted {RECEIVER_COLLATOR} at relay #{restarted}, sealed {earlier:?}");

		let mut retry = None;
		'included: loop {
			let block = blocks
				.next()
				.await
				.ok_or_else(|| anyhow!("relay finality ended before the retry"))??;
			for read in backed_reads(&relay, &block, offset).await? {
				let descriptor = &read.receipt.descriptor;
				let scheduled = relay.blocks().at(descriptor.scheduling_parent()).await?.number();
				if retry.is_none() &&
					scheduled > restarted &&
					earlier.contains(&descriptor.para_head())
				{
					retry = Some(descriptor.para_head());
					std::fs::remove_file(&gate)?;
					log::info!("Sealed {retry:?} backed again, scheduled at relay #{scheduled}");
				}
			}
			for event in block.events().await?.iter() {
				let event = event?;
				if event.pallet_name() == "ParaInclusion" &&
					event.variant_name() == "CandidateIncluded"
				{
					let receipt = CandidateReceiptV2::<H256>::decode(&mut event.field_bytes())?;
					if retry == Some(receipt.descriptor.para_head()) {
						log::info!("Retry included at finalized relay #{}", block.number());
						break 'included;
					}
				}
			}
		}
		anyhow::ensure!(
			collator.logs().await?.contains("Fetching missing lifts"),
			"the retry needed no fetch"
		);
		wait_for("the receiver to finalize the whole stream", || async {
			let sent = sent_count_at(&sender, 0, sender.blocks().at_latest().await?.hash()).await?;
			let finalized = receiver.blocks().at_latest().await?.hash();
			Ok(inbound_count_at(&receiver, finalized).await? == sent)
		})
		.await
	};
	let result = tokio::time::timeout(Duration::from_secs(600), test).await;
	network.destroy().await?;
	result.map_err(|_| anyhow!("resubmission after a restart exceeded ten minutes"))?
}

/// Delivery through relay reorgs. The relay validators claim most slots as primary, so the relay
/// chain forks at most heights and reorgs revert sender inclusions. The sender sends XCMs until
/// the sender's chain reorged away a block a relay fork had included. Then the receiver
/// must consume and settle the whole stream: its frontier equals the sender's, so it consumed the
/// same leaves, in the same order.
#[tokio::test(flavor = "multi_thread")]
async fn spec_msg_survives_relay_forks() -> Result<(), anyhow::Error> {
	init_logger();
	let network = spawn_network(NetworkMode::RelayForks).await?;
	let (relay, sender, receiver) = clients(&network).await?;
	open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0).await?;

	let mut checked_through = finalized_number(&relay).await?;
	let (mut newest, mut older) = (0, 0);
	let mut receipts = ReceiverReceipts::default();
	let version = receiver_version(&receiver).await?;
	let offset = call_at(&receiver, None, "RelayParentOffsetApi_relay_parent_offset", &[]).await?;
	let log = std::sync::Arc::new(std::sync::Mutex::new(ForkLog::default()));
	let mut all = relay.blocks().subscribe_all().await?;
	let mut finalized = relay.blocks().subscribe_finalized().await?;
	let mut best = relay.blocks().subscribe_best().await?;
	let (l1, l2, l3, r3) = (log.clone(), log.clone(), log.clone(), relay.clone());
	tokio::spawn(async move {
		while let Some(Ok(block)) = all.next().await {
			let mut heads = Vec::new();
			if let Ok(events) = block.events().await {
				for event in events.iter().flatten() {
					if event.pallet_name() != "ParaInclusion" ||
						event.variant_name() != "CandidateIncluded"
					{
						continue;
					}
					let Ok(fields) = event.field_values() else { continue };
					let para = fields.at(0).and_then(|r| r.at("descriptor")).and_then(|d| {
						d.at("para_id")
							.and_then(|id| id.at(0).or(Some(id)))
							.and_then(|v| v.as_u128())
					});
					if para == Some(SENDER.into()) {
						if let Some(head) = fields.at(1) {
							heads.push(sp_crypto_hashing::blake2_256(&flatten(head)));
						}
					}
				}
			}
			l1.lock().unwrap().imported.insert(block.hash(), (block.number(), heads));
		}
	});
	tokio::spawn(async move {
		while let Some(Ok(block)) = finalized.next().await {
			let mut log = l2.lock().unwrap();
			log.finalized.insert(block.hash());
			log.finalized_number = log.finalized_number.max(block.number());
		}
	});
	tokio::spawn(async move {
		while let Some(Ok(block)) = best.next().await {
			let Ok(Some(root)) = call_at::<Option<H256>>(
				&r3,
				Some(block.hash()),
				"ParachainHost_newest_included_provides",
				&ParaId::from(SENDER).encode(),
			)
			.await
			else {
				continue;
			};
			let mut log = l3.lock().unwrap();
			if log.roots.last() == Some(&root) {
				continue;
			}
			if log.roots.contains(&root) {
				log.backs += 1;
				log::info!("Relay best #{}: the sender's newest root went back", block.number());
			} else {
				log.roots.push(root);
			}
		}
	});

	let report = |log: &ForkLog| {
		let (seen, abandoned, with_inclusion, dropped) = log.counts();
		format!(
			"{seen} relay blocks settled, {abandoned} abandoned, {with_inclusion} of those included \
			 a {SENDER} candidate, {dropped} {SENDER} heads reorged away; the newest root went back \
			 {} times",
			log.backs,
		)
	};
	let deadline = std::time::Instant::now() + Duration::from_secs(fork_secs());
	let mut batches = 0u32;
	loop {
		let (newest_in_batch, older_in_batch) =
			check_fork_requires(&relay, &mut checked_through, offset, &mut receipts).await?;
		newest += newest_in_batch;
		older += older_in_batch;
		if log.lock().unwrap().counts().3 == 0 {
			if std::time::Instant::now() >= deadline {
				return Err(anyhow!(
					"fork coverage incomplete after {} s ({newest} newest, {older} older Requires): {}",
					fork_secs(),
					report(&log.lock().unwrap()),
				));
			}
			// More than the receiver admits per item, so its runtime also cuts blocks.
			match force_batch(&sender, (0..12).map(|_| send_xcm_to(RECEIVER)).collect()).await {
				Ok(_) => batches += 1,
				Err(error) => log::warn!("A batch of sends failed: {error}"),
			}
			tokio::time::sleep(Duration::from_secs(6)).await;
			continue;
		}
		log::info!("After {batches} batches of 12 XCMs: {}", report(&log.lock().unwrap()));

		let stream = out_channel().data_stream();
		let mut delivered = None;
		for _ in 0..60 {
			let frontiers: Vec<(StreamId, MmrFrontier)> = call_at(
				&sender,
				Some(best_hash(&sender).await?),
				"SpecMsgApi_outbound_frontiers",
				&[],
			)
			.await?;
			let sent = frontiers.into_iter().find_map(|(s, f)| (s == stream).then_some(f));
			let consumed = channel_map::<InChannelId, InChannelState>(&receiver, "InChannels")
				.await?
				.remove(&in_channel())
				.map(|state| state.frontier);
			if sent.is_some() && sent == consumed && queued(&receiver).await? == 0 {
				delivered = sent;
				break;
			}
			tokio::time::sleep(Duration::from_secs(5)).await;
		}
		let Some(frontier) = delivered else {
			return Err(anyhow!("{RECEIVER} did not consume and settle {SENDER}'s stream"));
		};
		// A head counted as reorged away early may be included later: count again once every block
		// seen has settled.
		let last = log.lock().unwrap().imported.values().map(|(n, _)| *n).max().unwrap_or_default();
		wait_for("every relay block seen to settle", || async {
			Ok(finalized_number(&relay).await? >= last + SETTLED_DEPTH)
		})
		.await?;
		let (newest_in_batch, older_in_batch) =
			check_fork_requires(&relay, &mut checked_through, offset, &mut receipts).await?;
		newest += newest_in_batch;
		older += older_in_batch;
		anyhow::ensure!(newest + older > 0, "observed no receiver Requires during the relay forks");
		receipts.check_included(version)?;
		let log = log.lock().unwrap();
		if log.counts().3 == 0 {
			log::info!("The final chain included every sender head. Resuming traffic.");
			continue;
		}
		log::info!(
			"Settled with {newest} newest and {older} older verified receiver Requires: {}",
			report(&log)
		);
		log::info!(
			"{RECEIVER} consumed {SENDER}'s stream to leaf {}, the same frontier the sender holds, \
			 and settled every XCM",
			frontier.leaf_count(),
		);
		return Ok(());
	}
}
