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

use super::*;
use crate::testing::test_executor;
use codec::Encode;
use futures::FutureExt;
use jsonrpsee::{RpcModule, Subscription};
use sc_statement_store::Store;
use sp_core::traits::SpawnNamed;
use sp_statement_store::{statement_allowance_key, Statement, StatementAllowance, Topic};
use std::sync::Arc;
use substrate_test_runtime_client::{TestClientBuilder, TestClientBuilderExt};

async fn subscribe_to_topics(
	api_rpc: &RpcModule<StatementStore>,
	topic_filters: Vec<TopicFilter>,
) -> Vec<Subscription> {
	let mut subscriptions = Vec::with_capacity(topic_filters.len());
	for filter in topic_filters {
		let subscription = api_rpc
			.subscribe_unbounded("statement_subscribeStatement", (filter,))
			.await
			.expect("Failed to subscribe");
		subscriptions.push(subscription);
	}
	subscriptions
}

fn generate_statements() -> Vec<Statement> {
	let topic: Topic = [0u8; 32].into();
	let topic1: Topic = [1u8; 32].into();
	let topic2: Topic = [2u8; 32].into();

	let mut statements = Vec::new();
	let mut statement = sp_statement_store::Statement::new();
	statement.set_topic(0, topic);
	statement.set_topic(1, topic2);

	statement
		.set_proof(sp_statement_store::Proof::Ed25519 { signature: [0u8; 64], signer: [0u8; 32] });
	statement.set_expiry_from_parts(u32::MAX, 1);

	statements.push(statement.clone());

	let mut statement = sp_statement_store::Statement::new();
	statement.set_topic(0, topic);
	statement.set_topic(1, topic1);
	statement
		.set_proof(sp_statement_store::Proof::Ed25519 { signature: [0u8; 64], signer: [0u8; 32] });
	statement.set_expiry_from_parts(u32::MAX, 1);

	statements.push(statement.clone());
	statements
}

#[tokio::test(flavor = "multi_thread", worker_threads = 10)]
async fn subscribe_works() {
	let executor = test_executor();
	let client = Arc::new(
		TestClientBuilder::with_default_backend()
			.add_extra_storage(
				statement_allowance_key([0; 32]),
				StatementAllowance { max_count: 1000, max_size: 10_000_000 }.encode(),
			)
			.build(),
	);
	let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
	let store = Store::new_shared(
		temp_dir.path(),
		Default::default(),
		Arc::clone(&client) as Arc<_>,
		Arc::new(sc_keystore::LocalKeystore::in_memory()),
		None,
		Box::new(executor.as_ref().clone()),
	)
	.expect("Failed to create statement store");

	let api = super::StatementStore::new(Arc::clone(&store) as Arc<_>, executor.clone());
	let api_rpc = api.into_rpc();
	let api_rpc_clone = api_rpc.clone();
	let submitted = generate_statements();
	let first_topic = submitted[0].topic(0).expect("Should have topic");

	let match_all_filter =
		TopicFilter::MatchAll(vec![first_topic].try_into().expect("Single topic"));
	let submitted_clone = submitted.clone();
	let match_any_filter = TopicFilter::MatchAny(
		vec![
			submitted[0].topic(1).expect("Should have topic"),
			submitted[1].topic(1).expect("Should have topic"),
		]
		.try_into()
		.expect("Two topics"),
	);

	let subscriptions = subscribe_to_topics(
		&api_rpc,
		vec![match_all_filter.clone(), TopicFilter::Any, match_any_filter.clone()],
	)
	.await;

	executor.spawn(
		"test",
		None,
		async move {
			for statement in submitted_clone {
				let encoded_statement: Bytes = statement.encode().into();
				let result: SubmitResult = api_rpc_clone
					.call("statement_submit", (encoded_statement,))
					.await
					.expect("Failed to submit statement");
				assert_eq!(result, SubmitResult::New);
			}
		}
		.boxed(),
	);

	for subscription in subscriptions.into_iter() {
		check_submitted(submitted.clone(), None, subscription).await;
	}

	// Check subscribing after initial statements gets all statements through as well.
	let subscriptions =
		subscribe_to_topics(&api_rpc, vec![match_all_filter, TopicFilter::Any, match_any_filter])
			.await;

	for subscription in subscriptions.into_iter() {
		check_submitted(submitted.clone(), Some(submitted.len() as u32), subscription).await;
	}

	let mut match_any_with_random = api_rpc
		.subscribe_unbounded(
			"statement_subscribeStatement",
			(TopicFilter::MatchAny(vec![Topic::from([7u8; 32])].try_into().expect("Single topic")),),
		)
		.await
		.expect("Failed to subscribe");

	// An empty NewStatements is sent when no existing statements match the filter.
	let result = match_any_with_random.next::<StatementEvent>().await;
	let StatementEvent::NewStatements { statements: batch, .. } =
		result.expect("Bytes").expect("Success").0;
	assert!(batch.is_empty(), "Expected empty batch for random topic, got: {:?}", batch);

	let res = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		match_any_with_random.next::<StatementEvent>(),
	)
	.await;
	assert!(res.is_err(), "expected no more messages for random topic");

	let match_all_with_random = TopicFilter::MatchAll(
		vec![first_topic, Topic::from([7u8; 32])].try_into().expect("Two topics"),
	);
	let mut match_all_with_random = api_rpc
		.subscribe("statement_subscribeStatement", (match_all_with_random,), 100000)
		.await
		.expect("Failed to subscribe");

	// An empty NewStatements is sent when no existing statements match the filter.
	let result = match_all_with_random.next::<StatementEvent>().await;
	let StatementEvent::NewStatements { statements: batch, .. } =
		result.expect("Bytes").expect("Success").0;
	assert!(batch.is_empty(), "Expected empty batch for random topic, got: {:?}", batch);

	let res = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		match_all_with_random.next::<StatementEvent>(),
	)
	.await;
	assert!(res.is_err(), "expected no more messages for random topic");
}

async fn check_submitted(
	mut expected: Vec<sp_statement_store::Statement>,
	_num_existing: Option<u32>,
	mut subscription: Subscription,
) {
	while !expected.is_empty() {
		let StatementEvent::NewStatements { statements: result, .. } =
			subscription.next::<StatementEvent>().await.expect("Bytes").expect("Success").0;
		if let Some(num_existing) = _num_existing {
			assert_eq!(
				result.len() as u32,
				num_existing,
				"Expected NumMatchingStatements with count of existing statements"
			);
		}
		for result in result {
			let new_statement = sp_statement_store::Statement::decode(&mut &result.0[..])
				.expect("Decode statement");
			let position = expected
				.iter()
				.position(|x| x == &new_statement)
				.expect("Statement should exist");
			expected.remove(position);
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 10)]
async fn subscribe_works_with_raw_json() {
	let executor = test_executor();
	let client = Arc::new(substrate_test_runtime_client::new());
	let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
	let store = Store::new_shared(
		temp_dir.path(),
		Default::default(),
		Arc::clone(&client) as Arc<_>,
		Arc::new(sc_keystore::LocalKeystore::in_memory()),
		None,
		Box::new(executor.as_ref().clone()),
	)
	.expect("Failed to create statement store");

	let api = super::StatementStore::new(Arc::clone(&store) as Arc<_>, executor.clone());
	let api_rpc = api.into_rpc();

	// Test subscription with raw JSON using "matchAll" filter with 4 topics
	let request = r#"{"jsonrpc":"2.0","method":"statement_subscribeStatement","params":[{"matchAll":["0xdededededededededededededededededededededededededededededededede","0xadadadadadadadadadadadadadadadadadadadadadadadadadadadadadadadad","0xbebebebebebebebebebebebebebebebebebebebebebebebebebebebebebebebe","0xcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcf"]}],"id":2}"#;
	let (response, _) = api_rpc
		.raw_json_request(request, 1)
		.await
		.expect("Raw JSON request should succeed");
	println!("response: {}", response);
	assert!(
		response.get().contains("\"result\""),
		"Expected successful subscription response, got: {}",
		response
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 10)]
async fn subscribe_rejects_more_than_4_topics_in_match_all() {
	let executor = test_executor();
	let client = Arc::new(substrate_test_runtime_client::new());
	let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
	let store = Store::new_shared(
		temp_dir.path(),
		Default::default(),
		Arc::clone(&client) as Arc<_>,
		Arc::new(sc_keystore::LocalKeystore::in_memory()),
		None,
		Box::new(executor.as_ref().clone()),
	)
	.expect("Failed to create statement store");

	let api = super::StatementStore::new(Arc::clone(&store) as Arc<_>, executor.clone());
	let api_rpc = api.into_rpc();

	// Test subscription with raw JSON using "matchAll" filter with 5 topics (should be rejected)
	let request = r#"{"jsonrpc":"2.0","method":"statement_subscribeStatement","params":[{"matchAll":["0xdededededededededededededededededededededededededededededededede","0xadadadadadadadadadadadadadadadadadadadadadadadadadadadadadadadad","0xbebebebebebebebebebebebebebebebebebebebebebebebebebebebebebebebe","0xcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfcf","0x1111111111111111111111111111111111111111111111111111111111111111"]}],"id":2}"#;
	let (response, _) = api_rpc
		.raw_json_request(request, 1)
		.await
		.expect("Raw JSON request should succeed");
	println!("response: {}", response);
	assert!(
		response.get().contains("\"error\""),
		"Expected error response for more than 4 topics, got: {}",
		response
	);
}

/// Large enough that a few statements fill an initial-set notification.
const LARGE_DATA_LEN: usize = 600_000;
/// Five notifications' worth of statements.
const LARGE_STATEMENTS: u8 = 15;
/// Raw statement bytes per initial-set notification, keeping its hex-encoded JSON within ~4 MiB.
const MAX_NOTIFICATION_RAW_BYTES: usize = 2 * 1024 * 1024;

type Message = (Vec<Statement>, Option<u32>);

fn signer() -> sp_core::ed25519::Pair {
	use sp_core::Pair;
	sp_core::ed25519::Pair::from_string("//Alice", None).expect("Valid seed")
}

fn shared_topic() -> Topic {
	[5u8; 32].into()
}

fn signed_statement(index: u8, data_len: usize) -> Statement {
	let mut statement = Statement::new();
	statement.set_topic(0, shared_topic());
	statement.set_plain_data(vec![index; data_len]);
	statement.set_expiry_from_parts(u32::MAX, index.into());
	statement.sign_ed25519_private(&signer());
	statement
}

fn shared_topic_filter() -> TopicFilter {
	TopicFilter::MatchAll(vec![shared_topic()].try_into().expect("Single topic"))
}

/// A real store whose `signer()` account may hold all test statements, and its RPC.
fn setup() -> (Arc<Store>, StatementStore, tempfile::TempDir) {
	use sp_core::Pair;
	let executor = test_executor();
	let client = Arc::new(
		TestClientBuilder::with_default_backend()
			.add_extra_storage(
				statement_allowance_key(signer().public()),
				StatementAllowance { max_count: 1000, max_size: 100_000_000 }.encode(),
			)
			.build(),
	);
	let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
	let store = Store::new_shared(
		temp_dir.path(),
		Default::default(),
		client as Arc<_>,
		Arc::new(sc_keystore::LocalKeystore::in_memory()),
		None,
		Box::new(executor.as_ref().clone()),
	)
	.expect("Failed to create statement store");
	let api = StatementStore::new(Arc::clone(&store) as Arc<_>, executor);
	(store, api, temp_dir)
}

fn submit(store: &Store, statement: &Statement) {
	assert_eq!(
		sp_statement_store::StatementStore::submit(
			store,
			statement.clone(),
			StatementSource::Local
		),
		SubmitResult::New
	);
}

fn submit_large_statements(store: &Store) -> Vec<Statement> {
	let statements: Vec<_> = (0..LARGE_STATEMENTS)
		.map(|index| signed_statement(index, LARGE_DATA_LEN))
		.collect();
	statements.iter().for_each(|statement| submit(store, statement));
	statements
}

/// `None` when the subscription ended.
async fn next_message(subscription: &mut Subscription) -> Option<Message> {
	let item = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		subscription.next::<StatementEvent>(),
	)
	.await
	.expect("No message within the timeout")?;
	let StatementEvent::NewStatements { statements, remaining } =
		item.expect("Valid notification").0;
	let statements = statements
		.iter()
		.map(|bytes| Statement::decode(&mut &bytes[..]).expect("Valid statement"))
		.collect();
	Some((statements, remaining))
}

/// Reads up to and including the message with `remaining: Some(0)`.
async fn read_initial_set(subscription: &mut Subscription) -> Vec<Message> {
	let mut messages = Vec::new();
	loop {
		let message =
			next_message(subscription).await.expect("Subscription ended in the initial set");
		let is_last = message.1 == Some(0);
		messages.push(message);
		if is_last {
			return messages;
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn initial_set_messages_count_down_to_zero() {
	// Clients such as the Polkadot Android app keep reading while `remaining > 0` and stop at 0,
	// so `remaining` must never overstate what follows, must reach exactly 0, and no message
	// before the last may be empty.
	let (store, api, _temp_dir) = setup();
	let submitted = submit_large_statements(&store);
	let mut subscription = api
		.into_rpc()
		.subscribe_unbounded("statement_subscribeStatement", (shared_topic_filter(),))
		.await
		.expect("Failed to subscribe");

	let messages = read_initial_set(&mut subscription).await;

	assert!(messages.len() > 1, "the test needs several messages, got {}", messages.len());
	for (index, (statements, remaining)) in messages.iter().enumerate() {
		assert!(!statements.is_empty(), "message {index} is empty");
		let raw_bytes: usize = statements.iter().map(|statement| statement.encoded_size()).sum();
		assert!(
			raw_bytes <= MAX_NOTIFICATION_RAW_BYTES,
			"message {index} carries {raw_bytes} bytes"
		);
		let statements_after: usize =
			messages[index + 1..].iter().map(|(statements, _)| statements.len()).sum();
		let remaining = remaining.expect("Initial-set messages carry `remaining`") as usize;
		assert!(remaining <= statements_after, "message {index} overstates `remaining`");
		assert_eq!(remaining == 0, index == messages.len() - 1, "message {index}");
	}
	let mut delivered: Vec<_> =
		messages.into_iter().flat_map(|(statements, _)| statements).collect();
	delivered.sort_by_key(|statement| statement.hash());
	let mut expected = submitted;
	expected.sort_by_key(|statement| statement.hash());
	assert_eq!(delivered, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_initial_set_is_one_empty_message() {
	let (_store, api, _temp_dir) = setup();
	let mut subscription = api
		.into_rpc()
		.subscribe_unbounded("statement_subscribeStatement", (shared_topic_filter(),))
		.await
		.expect("Failed to subscribe");

	assert_eq!(next_message(&mut subscription).await, Some((vec![], Some(0))));
	assert!(
		tokio::time::timeout(
			std::time::Duration::from_secs(1),
			subscription.next::<StatementEvent>()
		)
		.await
		.is_err(),
		"no further messages expected"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_statement_follows_the_initial_set() {
	// A client that stops reading at `remaining: Some(0)` must not have missed a live statement
	// sent before it.
	let (store, api, _temp_dir) = setup();
	submit_large_statements(&store);
	let mut subscription = api
		.into_rpc()
		.subscribe_unbounded("statement_subscribeStatement", (shared_topic_filter(),))
		.await
		.expect("Failed to subscribe");
	let live = signed_statement(LARGE_STATEMENTS, 10);
	submit(&store, &live);

	let initial_set = read_initial_set(&mut subscription).await;

	assert!(initial_set.iter().all(|(statements, _)| !statements.contains(&live)));
	assert_eq!(next_message(&mut subscription).await, Some((vec![live], None)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn initial_set_is_read_as_the_client_reads() {
	// A client that does not read must not make the node hold the whole initial set in memory:
	// statements are read from the store only shortly before they can be sent.
	let (store, api, _temp_dir) = setup();
	let submitted = submit_large_statements(&store);
	let mut subscription = api
		.into_rpc()
		.subscribe("statement_subscribeStatement", (shared_topic_filter(),), 1)
		.await
		.expect("Failed to subscribe");

	tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	for statement in &submitted {
		sp_statement_store::StatementStore::remove(&*store, &statement.hash())
			.expect("Removes the statement");
	}

	let delivered: usize = read_initial_set(&mut subscription)
		.await
		.iter()
		.map(|(statements, _)| statements.len())
		.sum();
	// Read before the removal: one message queued for the client, one waiting to be queued and
	// one read ahead, three statements each.
	assert!(delivered <= 9, "{delivered} statements were read before the client asked for them");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_subscription_ends_after_timeout() {
	// A client that keeps the connection open without reading must not keep initial-set
	// messages piling up in the connection's queue.
	let (store, api, _temp_dir) = setup();
	submit_large_statements(&store);
	let api = StatementStore { queue_stall_timeout: std::time::Duration::from_millis(300), ..api };
	let mut subscription = api
		.into_rpc()
		.subscribe("statement_subscribeStatement", (shared_topic_filter(),), 16)
		.await
		.expect("Failed to subscribe");

	tokio::time::sleep(std::time::Duration::from_secs(2)).await;

	let mut received = Vec::new();
	while let Some(message) = next_message(&mut subscription).await {
		received.push(message);
	}
	assert!(received.len() <= 2, "{} messages were queued", received.len());
	assert!(received.iter().all(|(_, remaining)| *remaining != Some(0)));
}

fn subscribe_request() -> String {
	serde_json::json!({
		"jsonrpc": "2.0",
		"id": 1,
		"method": "statement_subscribeStatement",
		"params": [shared_topic_filter()],
	})
	.to_string()
}

/// The notifications before the subscription's error notification, and that error.
async fn read_until_error(
	mut notifications: tokio::sync::mpsc::Receiver<Box<serde_json::value::RawValue>>,
) -> (Vec<serde_json::Value>, serde_json::Value) {
	let mut before_error = Vec::new();
	loop {
		let raw = tokio::time::timeout(std::time::Duration::from_secs(10), notifications.recv())
			.await
			.expect("No notification within the timeout")
			.expect("Subscription ended without an error notification");
		let mut notification: serde_json::Value =
			serde_json::from_str(raw.get()).expect("Valid JSON");
		match notification["params"].get_mut("error") {
			Some(error) => return (before_error, error.take()),
			None => before_error.push(notification),
		}
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_read_ends_the_subscription_with_an_error() {
	// A client waits for `remaining: Some(0)`, so a subscription that cannot read the store must
	// tell it so instead of going quiet.
	let (store, api, _temp_dir) = setup();
	submit_large_statements(&store);
	api.read_permits.close();
	let (_response, notifications) = api
		.into_rpc()
		.raw_json_request(&subscribe_request(), 16)
		.await
		.expect("Valid request");

	let (before_error, error) = read_until_error(notifications).await;

	assert!(before_error.is_empty(), "nothing could be read, got {before_error:?}");
	assert!(error.as_str().is_some_and(|error| !error.is_empty()), "got {error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_subscription_ends_with_an_error() {
	// A client that waits for `remaining: Some(0)` must learn that the node gave up on it.
	let (store, api, _temp_dir) = setup();
	submit_large_statements(&store);
	let api = StatementStore { queue_stall_timeout: std::time::Duration::from_millis(300), ..api };
	let (_response, notifications) = api
		.into_rpc()
		.raw_json_request(&subscribe_request(), 16)
		.await
		.expect("Valid request");

	tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	let (before_error, error) = read_until_error(notifications).await;

	assert!(
		before_error
			.iter()
			.all(|notification| notification["params"]["result"]["data"]["remaining"] != 0),
		"the initial set must not look complete: {before_error:?}"
	);
	assert!(error.as_str().is_some_and(|error| !error.is_empty()), "got {error}");
}
