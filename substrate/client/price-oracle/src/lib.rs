// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! # sc-price-oracle
//!
//! Node side of the price oracle. Runs inside a block producing node, fetches market data from
//! exchanges, prices it through the runtime, signs the result, sends it to the nodes authoring
//! next, and hands the collected reports to the block author as inherent data.
//! `pallet-price-oracle` documents the model and the vocabulary; these docs cover what the node
//! does with it.
//!
//! The crate is chain agnostic. It knows the runtime only through `PriceOracleApi` of
//! `sp-price-oracle` and the signer key only as a type parameter. A node without a signer key in
//! its keystore reports nothing, but still receives the reports of others and includes them in the
//! blocks it authors.
//!
//! ## Position in the stack
//!
//! ```text
//! exchanges ──HTTPS──▶ fetcher
//!                         │ bodies
//!                         ▼
//!               runtime `parse` ──outputs──▶ runtime `aggregate`
//!                                                   │ quotes
//!                                                   ▼
//!                               keystore ──sign──▶ SignedPriceReport
//!                                                   │
//!                   ┌──── send ◀────────────────────┤
//!                   ▼                               ▼
//!            next authors                      ReportPool
//!                                                   │ select
//!                                                   ▼
//!              block author ──▶ InherentDataProvider ──▶ runtime
//! ```
//!
//! The host node makes three calls: `peers_set_config` to register the protocol while building
//! the network, `run` to spawn the service, and `PriceOracleInherentDataProvider::create` inside
//! its inherent data providers for every block it authors. The service and the provider share a
//! `ReportPool`. The host also tells the service where to send reports, through an implementation
//! of `ReportRecipients`: the peer addresses of the nodes expected to author soon.
//!
//! ## One tick
//!
//! The tick loop runs on its own timer, independent of block import. Runtime API calls read state
//! at the best block, the freshest state the node knows. During a chain stall the loop keeps
//! ticking against the last known state, reports accumulate in the pool, and the first block after
//! the stall carries them.
//!
//! The tick interval comes from the runtime, re-read every tick so a governance change takes
//! effect without restart, with a floor of 500 ms.
//!
//! 1. **Read** the signers, how old and how far ahead a report may be, the tick interval and the
//!    active markets at the best block.
//! 2. **Fetch** all queries of all markets concurrently, under one tick deadline of the tick
//!    interval minus 200 ms. Each request has its own timeout and response size cap. A market
//!    whose queries did not all succeed by the deadline is dropped for this tick. A market that
//!    failed with a client error (`4xx`) is not queried for the next 60 s. Every further client
//!    error doubles that pause, up to one hour, until the market is successfully fetched again.
//! 3. **Parse**: as soon as all responses of one market are in, call `parse` for it.
//! 4. **Aggregate**: at the deadline, one call to `aggregate` with the market outputs and the state
//!    the runtime returned last tick. It returns every registered pair with its inputs, quorum,
//!    price if it has one, a note, and the state for the next tick. The node keeps the state in
//!    memory for the next tick only, without reading it.
//! 5. **Sign** a `PriceReport` with the local key, with the node's clock at signing as its anchor.
//! 6. **Publish**: insert into the pool and send to the recipients.
//!
//! A tick is skipped while the node is major syncing, while the previous tick is still running,
//! and while the runtime does not implement the API. A skipped tick stops only the node's own
//! report. Reports from peers are still received under the rules of the last tick, except while
//! the node is syncing.
//!
//! ## Fetcher
//!
//! `hyper` with `hyper-rustls` and `hyper-util`'s legacy client. One client for the whole service,
//! so connections stay pooled across ticks; HTTP/2 where the venue supports it, HTTP/1.1 keep alive
//! otherwise.
//!
//! Server certificates are verified against the operating system's root store, which the node
//! therefore requires. `SSL_CERT_FILE` and `SSL_CERT_DIR` override its location. Without a root
//! store the service logs an error and does not run; the node is unaffected.
//!
//! The URL is `https://{host}{path}?{name}={value}&...` with names and values URL encoded; the
//! scheme is not configurable. A request with `skip_cache` set as `true` gets one more parameter,
//! `_`, with the time in nanoseconds. Redirects are not followed and a non 2xx status is a failure.
//! A response larger than the request's `max_response_bytes` is aborted while streaming. Caps that
//! governance cannot exceed protect the process: host and path 2 KB, response 1 MB, timeout 12 s.
//!
//! ## Delivery
//!
//! Protocol `/{genesis_hash}[/{fork_id}]/price-oracle/1`. A message is a SCALE encoded
//! `SignedPriceReport`. There is no gossip: a report goes straight from its signer to the nodes
//! that author next, and nothing is forwarded.
//!
//! Every tick, the service asks its `ReportRecipients` for the addresses of the coming authors and
//! reserves them on the protocol, so the network keeps a substream open to each. The signed report
//! is sent to every recipient whose substream is open at that moment. While the node is itself a
//! recipient, the last few peers that stopped being recipients stay reserved: a substream is shared
//! by both sides, and a node that drops a peer from its reservation closes the substream it opened,
//! while the peer is still sending its reports over it. An author therefore receives the reports of
//! all signers directly, and a signer talks to a handful of peers. The protocol dials only the
//! reserved peers, and accepts an inbound substream only from a peer the `ReportRecipients` knows
//! as an authority, so that other peers cannot take the inbound slots.
//!
//! `polkadot-omni-node` sends to the authors of the Aura slot of the best block and the next
//! three, with the authorities from the best block, and keeps the last four past ones reserved
//! while it is one of the four itself. The authors are found through the parachain's authority
//! discovery, so the runtime must return its authority discovery keys in authoring order, as
//! `cumulus-client-collator-discovery` requires.
//!
//! Every incoming message is validated. A message is rejected, and the sending peer's reputation
//! lowered, if it does not decode, is too old or signed too far ahead, comes from a signer outside
//! the accepted set, is not newer than the report the pool holds of that signer, or carries an
//! invalid signature, in that order, so the signature is checked last and a replayed report never
//! reaches it. Anything else is pooled and rewarded.
//!
//! A report is within the window if its anchor is at most `max_report_age_ms` behind the node's
//! clock and at most `future_tolerance_ms` ahead of it. Both values come from `settings`. The
//! node's clock is used rather than the chain's time, which may lags behind; the runtime applies
//! the same two bounds against the chain's time when a block includes the report. The signer set
//! and the two bounds form a snapshot the tick loop replaces once per tick, so validation never
//! calls the runtime on the network path.
//!
//! ## Pool
//!
//! `ReportPool` holds one report per signer, shared by the tick loop and the inherent data
//! provider. A report replaces the signer's previous one if its anchor is later or equal: at equal
//! anchors the last received wins. The tick loop prunes reports that fell out of the window.
//! Reading for a block removes nothing, so a report not included in one block stays available for
//! the next.
//!
//! ## Inherent data
//!
//! To build a block on `parent`, the provider reads `settings` and `latest_anchors` at `parent`.
//! It takes every pooled report whose anchor is within the window around the node's clock, and
//! skips a report that is older than the signer's vote already on chain.
//!
//! The runtime checks the same window against the chain's time, not the node's clock, so the two
//! checks can disagree.
//!
//! If the API is unavailable, the block is authored without oracle data.
//!
//! ## Signing
//!
//! The local key is the first accepted signer whose private key the keystore holds, looked up every
//! tick so key rotation and set changes need no restart.

#![warn(missing_docs)]

pub mod delivery;
pub mod fetcher;
pub mod inherent;
mod metrics;
pub mod pool;
pub mod signer;
pub mod tick;

pub use delivery::{peers_set_config, ReportRecipients};
pub use inherent::PriceOracleInherentDataProvider;
pub use metrics::Metrics;
pub use pool::ReportPool;

use codec::{Decode, Encode};
use delivery::Targets;
use fetcher::Fetcher;
use futures::{future::FusedFuture, FutureExt};
use sc_network::{
	service::traits::{NetworkService, NotificationEvent, NotificationService, ValidationResult},
	ProtocolName,
};
use sp_api::ProvideRuntimeApi;
use sp_application_crypto::AppCrypto;
use sp_blockchain::HeaderBackend;
use sp_consensus::SyncOracle;
use sp_keystore::KeystorePtr;
use sp_price_oracle::runtime_api::{PriceOracleApi, PricingState};
use sp_runtime::{traits::Block as BlockT, RuntimeAppPublic};
use std::{sync::Arc, time::Duration};
use tick::{benefit::GOOD_REPORT, run_tick, LogState, TickOutcome, TickSetup, MIN_TICK_INTERVAL};
use tokio::time::MissedTickBehavior;

pub(crate) const LOG_TARGET: &str = "price-oracle";

/// How long sending a report waits for a peer to have room for it.
///
/// A send waits only when the peer's outbound queue is full, which takes the peer accepting
/// nothing for many ticks. A peer that keeps up frees a slot in milliseconds, so this is a bound
/// on the stall, not a time the sends normally take. The reports to all peers are sent at once,
/// so this is also the most a tick's sending can take in total.
const SEND_TIMEOUT: Duration = Duration::from_millis(200);

/// Parameters of [`run`].
pub struct Params<Client, SyncService, Recipients, Id, Signature> {
	/// Client providing the chain head and the runtime APIs.
	pub client: Arc<Client>,
	/// Network service the protocol runs on. The recipients are reserved and peer reputation
	/// changes are reported through it.
	pub network: Arc<dyn NetworkService>,
	/// Tells whether the node is major syncing.
	pub sync: SyncService,
	/// Notification service of the protocol, as returned by [`peers_set_config`].
	pub notification_service: Box<dyn NotificationService>,
	/// Name of the protocol, as returned by [`peers_set_config`].
	pub protocol_name: ProtocolName,
	/// Where the reports are sent.
	pub recipients: Recipients,
	/// How many of the peers that stopped being recipients stay reserved while this node is a
	/// recipient, the most recent ones.
	///
	/// While this node is a recipient, a peer that is no longer one is still sending its reports
	/// to this node. For example, when the recipients are the authors of the next 4 slots, the
	/// authors of the last 4 slots may be, so `keep` should be 4.
	pub keep: usize,
	/// Keystore to look the signer key up in and to sign reports with.
	pub keystore: KeystorePtr,
	/// Pool the service inserts reports into. The same pool is given to the inherent data
	/// provider.
	pub pool: ReportPool<Id, Signature>,
	/// Metrics of the service. The same handle is given to the inherent data provider.
	pub metrics: Metrics,
}

/// The price oracle service.
///
/// Runs until the network shuts down. On every tick, the service reads the accepted signers,
/// the bounds on a report's anchor, the tick interval and the active markets from the runtime
/// at the best block, fetches and prices the markets, aggregates the prices into pair prices,
/// signs them as a report and sends the report to the recipients of the tick. Reports received
/// from peers are validated and inserted into the pool.
///
/// A tick is skipped while the node is major syncing, while the previous tick has not finished,
/// and while the runtime does not implement the price oracle APIs.
pub async fn run<Block, Client, SyncService, Recipients, Id, Signature>(
	params: Params<Client, SyncService, Recipients, Id, Signature>,
) where
	Block: BlockT,
	Client: ProvideRuntimeApi<Block> + HeaderBackend<Block> + Send + Sync + 'static,
	Client::Api: PriceOracleApi<Block, Id>,
	SyncService: SyncOracle + Send + 'static,
	Recipients: ReportRecipients<Block> + 'static,
	Id: RuntimeAppPublic<Signature = Signature>
		+ AppCrypto
		+ Ord
		+ Clone
		+ Encode
		+ Decode
		+ Send
		+ Sync
		+ 'static,
	Signature: Clone + PartialEq + Encode + Decode + Send + Sync + 'static,
{
	let Params {
		client,
		network,
		sync,
		mut notification_service,
		protocol_name,
		recipients,
		keep,
		keystore,
		pool,
		metrics,
	} = params;

	let fetcher = match Fetcher::new(metrics.clone()) {
		Ok(fetcher) => fetcher,
		Err(e) => {
			log::error!(
				target: LOG_TARGET,
				"Cannot create the HTTPS client, price oracle disabled: {e}",
			);
			return;
		},
	};
	// The setup of the last tick, whose rules incoming reports are checked against. `None`
	// before the first tick and while the node is syncing: reports are then dropped without
	// judging the sender.
	let mut tick_setup: Option<TickSetup<Block::Hash, Id>> = None;
	let mut targets = Targets::new(network.clone(), protocol_name.clone(), keep);

	let mut ticker = tokio::time::interval(MIN_TICK_INTERVAL);
	ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
	let mut tick = futures::future::Fuse::terminated();
	// What the last tick left for the next one: the pricing state, which a tick that does not
	// report drops, and what the markets and the pairs were last logged as. Both go with the
	// tick and come back with its result.
	let mut pricing_state = PricingState::default();
	let mut log_state = LogState::default();
	let mut api_missing_logged = false;
	let mut no_signer_logged = false;

	log::info!(target: LOG_TARGET, "Price oracle service started on {protocol_name}");
	loop {
		tokio::select! {
			// The interval elapsed: start a tick, unless the previous one is still running or
			// the node is syncing.
			ticked_at = ticker.tick() => {
				if !tick.is_terminated() {
					log::warn!(target: LOG_TARGET, "Previous tick still running, skipping a tick");
					metrics.on_tick(TickOutcome::Overrun);
					continue;
				}
				if sync.is_major_syncing() {
					log::debug!(target: LOG_TARGET, "Major syncing, skipping a tick");
					metrics.on_tick(TickOutcome::Syncing);
					// The rules of the last tick are far behind; do not judge peers by them.
					tick_setup = None;
					continue;
				}
				// Read the settings and the markets from the runtime at the best block. Without
				// them the node reports nothing this tick, but keeps receiving reports under
				// the rules of the last tick it read.
				let Some(setup) = TickSetup::read(&*client, &keystore, &mut api_missing_logged)
				else {
					metrics.on_tick(TickOutcome::ApiUnavailable);
					continue;
				};
				// Warn only once until a signer key is found.
				if setup.has_signer() {
					no_signer_logged = false;
				} else if !no_signer_logged {
					log::warn!(
						target: LOG_TARGET,
						"No accepted signer key in the keystore, not reporting",
					);
					no_signer_logged = true;
				}
				// Drop pooled reports that fell out of the report window.
				pool.prune(&setup.window(tick::now_ms()));
				metrics.on_pool_reports(pool.len());
				// Keep a substream open to the recipients of this tick.
				targets.reserve(recipients.recipients(setup.best_hash).await);
				// Follow a changed tick interval from the next tick on.
				if setup.interval() != ticker.period() {
					let period = setup.interval();
					log::info!(target: LOG_TARGET, "Tick interval is now {period:?}");
					ticker = tokio::time::interval_at(ticked_at + period, period);
					ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
				}
				// Fetch, price, sign and pool in the background; the result arrives in the arm below.
				tick = run_tick(
					client.clone(),
					fetcher.clone(),
					keystore.clone(),
					pool.clone(),
					metrics.clone(),
					setup.clone(),
					// Moved, not cloned: the tick owns the states until it returns them below.
					std::mem::take(&mut pricing_state),
					std::mem::take(&mut log_state),
				)
				.boxed()
				.fuse();
				// Check incoming reports against the rules of this tick.
				tick_setup = Some(setup);
			},
			// The tick finished: send its report, if it produced one.
			(result, pricing, log) = &mut tick, if !tick.is_terminated() => {
				// Take the states back for the next tick.
				pricing_state = pricing;
				log_state = log;
				// A tick that produced no report is done.
				let encoded = match result {
					Ok(encoded) => encoded,
					Err(outcome) => {
						metrics.on_tick(outcome);
						continue;
					},
				};
				// Send the report to every recipient reachable now, all at once, so that a peer
				// whose queue is full delays this step by `SEND_TIMEOUT` at most.
				let sends = targets.reachable().map(|peer| {
					let sink = notification_service.message_sink(peer);
					let encoded = encoded.clone();
					let metrics = &metrics;
					async move {
						let Some(sink) = sink else {
							log::debug!(target: LOG_TARGET, "Cannot send the report to {peer}: no substream");
							metrics.on_sent_report("no_substream");
							return false;
						};
						match tokio::time::timeout(SEND_TIMEOUT, sink.send_async_notification(encoded)).await {
							Ok(Ok(())) => {
								metrics.on_sent_report("sent");
								true
							},
							Ok(Err(e)) => {
								log::debug!(target: LOG_TARGET, "Cannot send the report to {peer}: {e}");
								metrics.on_sent_report("error");
								false
							},
							Err(_) => {
								log::warn!(target: LOG_TARGET, "Sending the report to {peer} timed out");
								metrics.on_sent_report("timed_out");
								false
							},
						}
					}
				});
				let sent = futures::future::join_all(sends).await.into_iter().filter(|sent| *sent).count();
				if sent < targets.len() {
					log::debug!(target: LOG_TARGET, "Sent the report to {sent} of {} peers", targets.len());
				} else {
					log::trace!(target: LOG_TARGET, "Sent the report to all {sent} peers");
				}
				metrics.on_tick(if sent > 0 { TickOutcome::Reported } else { TickOutcome::NotSent });
			},
			// The network delivered a report from a peer, or a substream opened or closed.
			event = notification_service.next_event() => {
				use NotificationEvent::*;
				match event {
					Some(NotificationReceived { peer, notification }) => {
						let Some(setup) = &tick_setup else {
							log::trace!(target: LOG_TARGET, "No tick setup yet, dropping a report from {peer}");
							metrics.on_received_report("no_tick_setup");
							continue;
						};
						match setup.check(&peer, &notification, tick::now_ms(), &pool) {
							Ok(report) =>
								if pool.insert(report) {
									network.report_peer(peer, GOOD_REPORT);
									metrics.on_received_report("accepted");
								} else {
									log::trace!(target: LOG_TARGET, "Superseded report from {peer}");
									metrics.on_received_report("superseded");
								},
							Err((cost, reason)) => {
								network.report_peer(peer, cost);
								metrics.on_received_report(reason);
							},
						}
					},
					Some(NotificationStreamOpened { peer, direction, .. }) => {
						log::debug!(target: LOG_TARGET, "Substream with {peer} opened, {direction:?}");
						targets.opened(peer);
					},
					Some(NotificationStreamClosed { peer }) => {
						log::debug!(target: LOG_TARGET, "Substream with {peer} closed");
						targets.closed(&peer);
					},
					Some(ValidateInboundSubstream { peer, result_tx, .. }) => {
						// Only authorities get a substream, so that other peers cannot take the
						// inbound slots the signers need. An authority this node has not
						// discovered yet is refused, and accepted when it tries again.
						let result = if recipients.is_authority(peer).await {
							ValidationResult::Accept
						} else {
							log::debug!(target: LOG_TARGET, "Refused a substream from {peer}: not an authority");
							ValidationResult::Reject
						};
						let _ = result_tx.send(result);
					},
					None => {
						// The network dropped the protocol, which it does only when it shuts down.
						// A protocol cannot be registered again, so there is nothing to recover.
						log::error!(
							target: LOG_TARGET,
							"Terminating the price oracle: the network's notification service has terminated",
						);
						return;
					},
				}
			},
		}
	}
}
