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

//! Substrate statement store API.

use codec::Decode;
use futures::channel::oneshot;
use jsonrpsee::{
	core::{async_trait, RpcResult, SubscriptionResult},
	Extensions, PendingSubscriptionSink,
};
/// Re-export the API for backward compatibility.
pub use sc_rpc_api::statement::{error::Error, StatementApiServer};
use sc_statement_store::SnapshotCursor;
use sp_core::Bytes;
use sp_statement_store::{
	OptimizedTopicFilter, StatementEvent, StatementSource, SubmitResult, TopicFilter,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
const LOG_TARGET: &str = "statement-store-rpc";
/// How long a client may leave initial-set messages unread before its subscription ends. Long
/// enough to receive one ~4 MiB message over a slow mobile link.
const QUEUE_STALL_TIMEOUT: Duration = Duration::from_secs(120);

use crate::{
	utils::{spawn_subscription_task, BoundedVecDeque, Subscription},
	SubscriptionTaskExecutor,
};

#[cfg(test)]
mod tests;

/// Why sending a subscription's initial set stopped early.
#[derive(Debug)]
enum InitialSetError {
	Disconnected,
	Stalled,
	Read(String),
}

/// The statements stored before a subscription started, read from the store only as fast as the
/// client takes them.
struct InitialSet {
	store: Arc<dyn StatementStoreApi>,
	/// `None` once every batch has been read.
	cursor: Option<SnapshotCursor>,
	read_permits: Arc<Semaphore>,
}

impl InitialSet {
	/// Each batch is sent once the next one is read, so that `remaining` can count it; the last
	/// message carries `remaining: Some(0)`, and is the only one that may be empty.
	async fn send(
		mut self,
		subscription: &Subscription,
		queue_stall_timeout: Duration,
	) -> Result<(), InitialSetError> {
		let mut current = self.next_batch(subscription).await?.unwrap_or_default();
		loop {
			let next = self.next_batch(subscription).await?;
			let remaining = next.as_ref().map_or(0, Vec::len) as u32;
			let message =
				StatementEvent::NewStatements { statements: current, remaining: Some(remaining) };
			let queued = async {
				subscription.queued_at_most(1).await;
				subscription.send(&message).await
			};
			tokio::time::timeout(queue_stall_timeout, queued)
				.await
				.map_err(|_| InitialSetError::Stalled)?
				.map_err(|_| InitialSetError::Disconnected)?;
			match next {
				Some(next) => current = next,
				None => return Ok(()),
			}
		}
	}

	/// The next non-empty batch, or `None` when there is none.
	async fn next_batch(
		&mut self,
		subscription: &Subscription,
	) -> Result<Option<Vec<Bytes>>, InitialSetError> {
		while let Some(mut cursor) = self.cursor.take() {
			if subscription.is_closed() {
				return Err(InitialSetError::Disconnected);
			}
			let permit = Arc::clone(&self.read_permits)
				.acquire_owned()
				.await
				.map_err(|error| InitialSetError::Read(error.to_string()))?;
			let store = Arc::clone(&self.store);
			let (cursor, batch) = tokio::task::spawn_blocking(move || {
				let _permit = permit;
				let batch = store.next_snapshot_batch(&mut cursor);
				(cursor, batch)
			})
			.await
			.map_err(|error| InitialSetError::Read(error.to_string()))?;
			let batch = batch.map_err(|error| InitialSetError::Read(error.to_string()))?;
			if !batch.done {
				self.cursor = Some(cursor);
			}
			if !batch.statements.is_empty() {
				return Ok(Some(batch.statements.into_iter().map(Bytes::from).collect()));
			}
		}
		Ok(None)
	}
}

/// Trait alias for statement store API required by the RPC.
pub trait StatementStoreApi:
	sp_statement_store::StatementStore + sc_statement_store::StatementStoreSubscriptionApi
{
}
impl<T> StatementStoreApi for T where
	T: sp_statement_store::StatementStore + sc_statement_store::StatementStoreSubscriptionApi
{
}
/// Statement store API
pub struct StatementStore {
	store: Arc<dyn StatementStoreApi>,
	executor: SubscriptionTaskExecutor,
	/// Caps the blocking threads reading initial sets, across all subscriptions.
	read_permits: Arc<Semaphore>,
	queue_stall_timeout: Duration,
}

impl StatementStore {
	/// Create new instance of Offchain API.
	pub fn new(store: Arc<dyn StatementStoreApi>, executor: SubscriptionTaskExecutor) -> Self {
		let parallelism = std::thread::available_parallelism().map_or(1, |threads| threads.get());
		StatementStore {
			store,
			executor,
			read_permits: Arc::new(Semaphore::new(parallelism)),
			queue_stall_timeout: QUEUE_STALL_TIMEOUT,
		}
	}
}

#[async_trait]
impl StatementApiServer for StatementStore {
	fn submit(&self, encoded: Bytes) -> RpcResult<SubmitResult> {
		let statement = Decode::decode(&mut &*encoded)
			.map_err(|e| Error::StatementStore(format!("Error decoding statement: {:?}", e)))?;
		match self.store.submit(statement, StatementSource::Local) {
			SubmitResult::InternalError(e) => Err(Error::StatementStore(e.to_string()).into()),
			// We return the result as is but `KnownExpired` should not happen. Expired statements
			// submitted with `StatementSource::Rpc` should be renewed.
			result => Ok(result),
		}
	}

	async fn subscribe_statement(
		&self,
		pending: PendingSubscriptionSink,
		_ext: &Extensions,
		topic_filter: TopicFilter,
	) -> SubscriptionResult {
		let optimized_topic_filter: OptimizedTopicFilter = topic_filter.into();

		let (cursor, subscription_stream) =
			match self.store.subscribe_statement(optimized_topic_filter) {
				Ok(res) => res,
				Err(err) => {
					pending
						.reject(Error::StatementStore(format!(
							"Error subscribing to statements: {:?}",
							err
						)))
						.await;
					return Ok(());
				},
			};

		let initial_set = InitialSet {
			store: Arc::clone(&self.store),
			cursor: Some(cursor),
			read_permits: Arc::clone(&self.read_permits),
		};
		let queue_stall_timeout = self.queue_stall_timeout;
		let (outcome_sender, outcome) = oneshot::channel();
		spawn_subscription_task(&self.executor, async move {
			let Ok(sink) = pending.accept().await else { return };
			let subscription = Subscription::from(sink);
			let result = match initial_set.send(&subscription, queue_stall_timeout).await {
				Ok(()) => {
					subscription
						.pipe_from_stream(subscription_stream, BoundedVecDeque::new(128))
						.await;
					Ok(())
				},
				Err(InitialSetError::Disconnected) => Ok(()),
				Err(InitialSetError::Read(error)) => {
					log::warn!(
						target: LOG_TARGET,
						"Failed to read existing statements for a subscription: {error}"
					);
					Err(format!("Failed to read existing statements: {error}"))
				},
				Err(InitialSetError::Stalled) => {
					Err(format!("Existing statements were left unread for {queue_stall_timeout:?}"))
				},
			};
			let _ = outcome_sender.send(result);
		});
		outcome.await.unwrap_or(Ok(())).map_err(Into::into)
	}
}
