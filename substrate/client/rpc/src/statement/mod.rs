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
use futures::{
	channel::oneshot,
	future::{self, Either},
	StreamExt,
};
use jsonrpsee::{
	core::{async_trait, RpcResult, SubscriptionResult},
	Extensions, PendingSubscriptionSink,
};
/// Re-export the API for backward compatibility.
pub use sc_rpc_api::statement::{error::Error, StatementApiServer};
use sp_core::Bytes;
use sp_statement_store::{
	OptimizedTopicFilter, StatementEvent, StatementSource, SubmitResult, TopicFilter,
};
use std::sync::Arc;
/// Error sent to the client when the subscription ends because it fell behind.
const SUBSCRIPTION_LAGGED: &str =
	"Subscription stopped: too many new statements queued while the client was reading";
// The maximum size of a chunk of statements to send in a single JSON response. This is needed to
// avoid hitting the maximum JSON size limit in the RPC response. Each statement is SCALE-encoded
// and then hex-encoded in the JSON response, so the size of the JSON response is approximately 2x.
// This value is chosen to be large enough to send a reasonable number of statements in a single
// chunk, but small enough to avoid hitting the JSON size limit.
const MAX_CHUNK_BYTES_LIMIT: usize = 4 * 1024 * 1024;

use crate::{
	utils::{spawn_subscription_task, Subscription},
	SubscriptionTaskExecutor,
};

#[cfg(test)]
mod tests;

/// Split existing statements into chunks for the subscription.
///
/// Each chunk fits within [`MAX_CHUNK_BYTES_LIMIT`] to avoid exceeding the RPC max response size
/// and becomes one [`StatementEvent::NewStatements`]. An empty batch is returned when there is
/// nothing to send.
fn split_in_chunks(existing_statements: Vec<Vec<u8>>) -> Vec<StatementEvent> {
	let mut events = Vec::new();
	let mut iter = existing_statements.into_iter().peekable();
	loop {
		let mut chunk = Vec::<Bytes>::new();
		let mut chunk_json_size = 0usize;
		while let Some(statement) = iter.peek() {
			// Each SCALE-encoded byte becomes 2 hex chars in the JSON response
			let json_size_estimate = statement.len() * 2;
			// If a single statement exceeds the max chunk size, skip it but continue sending the
			// rest of the statements. This would never happen in practice because the statement
			// store should reject statements that are too large, but we add this check to be safe.
			if json_size_estimate > MAX_CHUNK_BYTES_LIMIT {
				iter.next();
				continue;
			}
			if chunk_json_size + json_size_estimate > MAX_CHUNK_BYTES_LIMIT {
				break;
			}
			let Some(statement) = iter.next() else { break };
			chunk_json_size += json_size_estimate;
			chunk.push(statement.into());
		}
		if chunk.is_empty() {
			break;
		}
		let remaining = iter.len();
		events.push(StatementEvent::NewStatements {
			statements: chunk,
			remaining: Some(remaining as u32),
		});
	}
	if events.is_empty() {
		events.push(StatementEvent::NewStatements { statements: vec![], remaining: Some(0) });
	}
	events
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
}

impl StatementStore {
	/// Create new instance of Offchain API.
	pub fn new(store: Arc<dyn StatementStoreApi>, executor: SubscriptionTaskExecutor) -> Self {
		StatementStore { store, executor }
	}
}

/// Send the existing statements and then the new ones until the client leaves or falls behind.
async fn run_subscription(
	store: Arc<dyn StatementStoreApi>,
	pending: PendingSubscriptionSink,
	topic_filter: OptimizedTopicFilter,
) -> SubscriptionResult {
	let (existing_statements, mut live_statements) = match store.subscribe_statement(topic_filter) {
		Ok(res) => res,
		Err(err) => {
			pending
				.reject(Error::StatementStore(format!(
					"Error collecting existing statements: {:?}",
					err
				)))
				.await;
			return Ok(());
		},
	};

	let Ok(sink) = pending.accept().await else { return Ok(()) };
	let sink = Subscription::from(sink);

	for event in split_in_chunks(existing_statements) {
		if sink.send(&event).await.is_err() {
			return Ok(());
		}
	}

	loop {
		let closed = sink.closed();
		futures::pin_mut!(closed);
		match future::select(closed, live_statements.next()).await {
			Either::Left(_) => return Ok(()),
			Either::Right((Some(event), _)) => {
				if sink.send(&event).await.is_err() {
					return Ok(());
				}
			},
			// The store ends the stream when the new statements overflow its buffer.
			Either::Right((None, _)) => return Err(SUBSCRIPTION_LAGGED.into()),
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
		let (result_tx, result_rx) = oneshot::channel();
		let subscription = run_subscription(self.store.clone(), pending, topic_filter.into());
		spawn_subscription_task(&self.executor, async move {
			let _ = result_tx.send(subscription.await);
		});
		result_rx.await.unwrap_or(Ok(()))
	}
}
