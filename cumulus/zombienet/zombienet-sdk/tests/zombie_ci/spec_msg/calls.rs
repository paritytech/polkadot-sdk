// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Calls the tests dispatch: sudo, batches and XCM sends.

use super::*;

pub(super) const MAX_PER_ITEM: u64 = 8;

pub(super) fn batch_all(calls: Vec<Value>) -> Value {
	tx("Utility", "batch_all", vec![Value::unnamed_composite(calls)]).into_value()
}

/// Dispatch `calls` as root in one `Utility::force_batch`, in a best block; the ids of the XCMs
/// it sent.
pub(super) async fn force_batch(
	sender: &OnlineClient<PolkadotConfig>,
	calls: Vec<Value>,
) -> Result<Vec<Vec<u8>>, anyhow::Error> {
	let batch = Value::unnamed_variant(
		"Utility",
		[Value::named_variant("force_batch", [("calls", Value::unnamed_composite(calls))])],
	);
	sudo_sent(sender, batch).await
}

/// `PolkadotXcm::send` to `para` of a `Transact` of a `System::remark` of `len` bytes, which the
/// receiver weighs and then refuses at its barrier.
pub(super) fn send_large_xcm_to(para: u32, tag: u8, len: usize) -> Value {
	// `System` is pallet 0 and `remark` its call 0 on penpal.
	let call = [vec![0u8, 0u8], vec![tag; len].encode()].concat();
	let transact = Value::named_variant(
		"Transact",
		[
			("origin_kind", Value::unnamed_variant("SovereignAccount", [])),
			("fallback_max_weight", Value::unnamed_variant("None", [])),
			("call", Value::named_composite([("encoded", Value::from_bytes(call))])),
		],
	);
	let message = Value::unnamed_variant("V5", [Value::unnamed_composite([transact])]);
	Value::unnamed_variant(
		"PolkadotXcm",
		[Value::named_variant("send", [("dest", sibling(para)), ("message", message)])],
	)
}

/// The `VersionedLocation` of sibling `para`.
pub(super) fn sibling(para: u32) -> Value {
	Value::unnamed_variant(
		"V5",
		[Value::named_composite([
			("parents", Value::u128(1)),
			(
				"interior",
				Value::unnamed_variant(
					"X1",
					[Value::unnamed_composite([Value::unnamed_variant(
						"Parachain",
						[Value::u128(para.into())],
					)])],
				),
			),
		])],
	)
}

/// `PolkadotXcm::send` of `[UnsubscribeVersion]` to sibling `para`. Penpal's barrier admits it
/// from any origin, and it executes without paying or sending anything back.
pub(super) fn send_xcm_to(para: u32) -> Value {
	let dest = sibling(para);
	let message = Value::unnamed_variant(
		"V5",
		[Value::unnamed_composite([Value::unnamed_composite([Value::unnamed_variant(
			"UnsubscribeVersion",
			[],
		)])])],
	);
	Value::unnamed_variant(
		"PolkadotXcm",
		[Value::named_variant("send", [("dest", dest), ("message", message)])],
	)
}

/// Dispatch `call` as root with `Sudo::sudo`, signed by Alice, and check the inner result. Returns
/// the finalized block that holds it.
pub(super) async fn sudo(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
) -> Result<H256, anyhow::Error> {
	Ok(submit_sudo(client, call, true).await?.0)
}

/// Dispatch `call` as root like [`sudo`], but return once the call is in a best block.
pub(super) async fn sudo_in_block(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
) -> Result<H256, anyhow::Error> {
	Ok(submit_sudo(client, call, false).await?.0)
}

/// Dispatch `call` as root like [`sudo_in_block`]; the ids of the XCMs it sent. Only the call's
/// own events count: its block may hold an earlier call too.
pub(super) async fn sudo_sent(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
) -> Result<Vec<Vec<u8>>, anyhow::Error> {
	Ok(submit_sudo(client, call, false).await?.1)
}

/// The block that holds the call, and the ids of the XCMs the call sent.
pub(super) async fn submit_sudo(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
	finalized: bool,
) -> Result<(H256, Vec<Vec<u8>>), anyhow::Error> {
	let (block, sent, _) = submit_sudo_tracked(client, call, finalized).await?;
	Ok((block, sent))
}

/// [`submit_sudo`], also returning the signed extrinsic's hash: its identity on every fork.
pub(super) async fn submit_sudo_tracked(
	client: &OnlineClient<PolkadotConfig>,
	call: Value,
	finalized: bool,
) -> Result<(H256, Vec<Vec<u8>>, H256), anyhow::Error> {
	let alice = dev::alice();
	// The nonce is read at the best block. subxt reads it at the finalized block, which an earlier
	// call that is only in a best block has not reached: the next call would reuse its nonce. The
	// best block can lag too, after a reorg, so it is at least one past the last one used here.
	static USED: std::sync::Mutex<BTreeMap<H256, u32>> = std::sync::Mutex::new(BTreeMap::new());
	let at_best: u32 = call_at(
		client,
		Some(best_hash(client).await?),
		"AccountNonceApi_account_nonce",
		&alice.public_key().0.encode(),
	)
	.await?;
	let nonce = {
		let mut used = USED.lock().expect("not poisoned; qed");
		let last = used.get(&client.genesis_hash());
		let nonce = last.map_or(at_best, |last| at_best.max(last + 1));
		used.insert(client.genesis_hash(), nonce);
		nonce
	};
	let params = PolkadotExtrinsicParamsBuilder::new().immortal().nonce(nonce.into()).build();
	let tx = subxt::dynamic::tx("Sudo", "sudo", vec![call]);
	let mut progress =
		client.tx().create_signed(&tx, &alice, params).await?.submit_and_watch().await?;
	let extrinsic = progress.extrinsic_hash();
	while let Some(status) = progress.next().await {
		let in_block = match status? {
			TxStatus::InBestBlock(in_block) if !finalized => in_block,
			TxStatus::InFinalizedBlock(in_block) => in_block,
			TxStatus::Error { message } |
			TxStatus::Invalid { message } |
			TxStatus::Dropped { message } => return Err(anyhow!("sudo tx failed: {message}")),
			_ => continue,
		};
		let mut sent = Vec::new();
		for event in in_block.wait_for_success().await?.iter() {
			let event = event?;
			if event.pallet_name() == "PolkadotXcm" && event.variant_name() == "Sent" {
				sent.extend(event.field_values()?.at("message_id").map(flatten));
			}
			if event.pallet_name() == "Sudo" && event.variant_name() == "Sudid" {
				let fields = format!("{:?}", event.field_values()?);
				if fields.contains("Err") {
					return Err(anyhow!("sudo dispatch failed: {fields}"));
				}
				return Ok((in_block.block_hash(), sent, extrinsic));
			}
		}
		return Err(anyhow!("no `Sudo::Sudid` in block {:?}", in_block.block_hash()));
	}
	Err(anyhow!("sudo tx status stream ended"))
}
