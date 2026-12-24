// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

//! The two-chain driver every `SPEC_MSG_STEPS` step runs on: spawn a network or attach to a standby
//! one, open the channel, run the steps.
//!
//! On `spec_msg_delivers_xcm_without_hrmp`, `SPEC_MSG_STEPS` lists the steps to run, comma
//! separated: `deliver`, `batch`, `limits`, `outage`, `backpressure` and `handover`.
//! `SPEC_MSG_STANDBY=1` boots the network and waits for Ctrl-C. `SPEC_MSG_ATTACH=1`, run in a
//! second terminal, runs the steps on that network instead of spawning one.

use super::{
	delivery::{largest_and_follow, send_batch_and_follow},
	lifecycle::handover_and_follow,
	recovery::{backpressure_and_follow, outage_and_follow, send_large_batch},
	*,
};

pub(super) async fn run_delivery_steps(steps: &str) -> Result<(), anyhow::Error> {
	let step = |name: &str| steps.split(',').any(|s| s.trim() == name);
	init_logger();

	let (network, relay, sender, receiver) = if flag("SPEC_MSG_ATTACH") {
		log::info!("Attaching to standby network on ports {RELAY_RPC_PORT}..={RECEIVER_RPC_PORT}");
		let connect =
			|port| OnlineClient::<PolkadotConfig>::from_url(format!("ws://127.0.0.1:{port}"));
		(
			None,
			connect(RELAY_RPC_PORT).await?,
			connect(SENDER_RPC_PORT).await?,
			connect(RECEIVER_RPC_PORT).await?,
		)
	} else {
		let network = spawn_network(NetworkMode::Ordinary).await?;
		let (relay, sender, receiver) = clients(&network).await?;

		if flag("SPEC_MSG_STANDBY") {
			let start = (finalized_number(&sender).await?, finalized_number(&receiver).await?);
			wait_for("both chains to finalize a block", || {
				advanced(&sender, &receiver, (start.0 + 1, start.1 + 1))
			})
			.await?;
			log::info!(
				"Standby ready: {SENDER} and {RECEIVER} are producing blocks. \
				 Run with SPEC_MSG_ATTACH=1 in another terminal (Ctrl-C to stop)."
			);
			tokio::signal::ctrl_c().await?;
			network.destroy().await?;
			return Ok(());
		}
		(Some(network), relay, sender, receiver)
	};

	if hrmp_channel_open(&relay, SENDER, RECEIVER).await? {
		return Err(anyhow!("an HRMP channel {SENDER} -> {RECEIVER} exists"));
	}
	log::info!("No HRMP channel {SENDER} -> {RECEIVER} on the relay chain");

	let start_paused = steps.trim() == "backpressure" && network.is_some();
	let opening = open_spec_msg_channel(&sender, &receiver, SENDER, RECEIVER, 0);
	if start_paused {
		tokio::try_join!(opening, sudo(&receiver, queue_call("pause_inbound_channel")))?;
	} else {
		opening.await?;
	}

	if step("deliver") {
		let mut from = finalized_number(&relay).await?;
		send_and_follow(&relay, &sender, &receiver).await?;
		let offset =
			call_at(&receiver, None, "RelayParentOffsetApi_relay_parent_offset", &[]).await?;
		let mut receipts = ReceiverReceipts::default();
		check_fork_requires(&relay, &mut from, offset, &mut receipts).await?;
		receipts.check_included(receiver_version(&receiver).await?)?;
	}
	if step("batch") {
		send_batch_and_follow(&sender, &receiver).await?;
	}
	if step("limits") {
		largest_and_follow(&sender, &receiver).await?;
	}
	if step("outage") {
		match &network {
			Some(network) => outage_and_follow(network, &sender, &receiver).await?,
			None => log::info!("Attached: no network handle to pause a collator, skipping it"),
		}
	}
	if step("backpressure") {
		if !start_paused {
			sudo(&receiver, queue_call("pause_inbound_channel")).await?;
		}
		send_large_batch(&sender).await?;
		backpressure_and_follow(&sender, &receiver).await?;
	}

	if step("handover") {
		tokio::time::timeout(Duration::from_secs(300), handover_and_follow(&sender, &receiver))
			.await
			.map_err(|_| anyhow!("lane handover exceeded five minutes"))??;
	}

	let now = (finalized_number(&sender).await?, finalized_number(&receiver).await?);
	wait_for("both chains to finalize one more block with messaging live", || {
		advanced(&sender, &receiver, (now.0 + 1, now.1 + 1))
	})
	.await?;

	Ok(())
}
