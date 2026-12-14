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

/// Builds the statement RPC over a store that lets the test account keep 1000 statements.
fn test_rpc() -> (RpcModule<StatementStore>, tempfile::TempDir) {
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

	let api = super::StatementStore::new(Arc::clone(&store) as Arc<_>, executor);
	(api.into_rpc(), temp_dir)
}

async fn submit(api_rpc: &RpcModule<StatementStore>, statement: &Statement) {
	let encoded: Bytes = statement.encode().into();
	let result: SubmitResult = api_rpc
		.call("statement_submit", (encoded,))
		.await
		.expect("Failed to submit statement");
	assert_eq!(result, SubmitResult::New);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 10)]
async fn empty_match_all_receives_new_statements() {
	let (api_rpc, _temp_dir) = test_rpc();
	let mut subscription = api_rpc
		.subscribe_unbounded(
			"statement_subscribeStatement",
			(TopicFilter::MatchAll(Default::default()),),
		)
		.await
		.expect("Failed to subscribe");

	let StatementEvent::NewStatements { statements: batch, .. } =
		subscription.next::<StatementEvent>().await.expect("Bytes").expect("Success").0;
	assert!(batch.is_empty(), "The store is empty at subscribe time");

	let submitted = generate_statements();
	for statement in &submitted {
		submit(&api_rpc, statement).await;
	}
	check_submitted(submitted, None, subscription).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 10)]
async fn subscription_ends_with_an_error_when_the_client_falls_behind() {
	const SUBMITTED: u32 = 300;

	let (api_rpc, _temp_dir) = test_rpc();
	// A buffer of one message stands for a client that reads nothing.
	let request =
		r#"{"jsonrpc":"2.0","method":"statement_subscribeStatement","params":["any"],"id":1}"#;
	let (response, mut notifications) =
		api_rpc.raw_json_request(request, 1).await.expect("Failed to subscribe");
	assert!(response.get().contains("\"result\""), "Failed to subscribe: {response}");

	let mut statement = generate_statements().remove(0);
	for sequence in 0..SUBMITTED {
		statement.set_expiry_from_parts(u32::MAX, sequence);
		submit(&api_rpc, &statement).await;
	}
	// Let the store match every statement before the client starts to read.
	tokio::time::sleep(std::time::Duration::from_secs(1)).await;

	let mut received = 0;
	let error = loop {
		let notification =
			notifications.recv().await.expect("An error notification ends the subscription");
		if notification.get().contains("\"error\"") {
			break notification;
		}
		received += 1;
	};
	assert!(error.get().contains(SUBSCRIPTION_LAGGED), "Unexpected error: {error}");
	assert!(received < SUBMITTED, "The buffer should have overflowed");
}

#[test]
fn split_in_chunks_empty_input() {
	let events = split_in_chunks(vec![]);
	assert_eq!(
		events,
		vec![StatementEvent::NewStatements { statements: vec![], remaining: Some(0) }],
		"An empty batch should be sent for empty input"
	);
}

#[test]
fn split_in_chunks_single_small_statement() {
	let statement = vec![1u8, 2, 3];
	let mut events = split_in_chunks(vec![statement.clone()]).into_iter();

	let StatementEvent::NewStatements { statements: bytes, .. } =
		events.next().expect("Should receive one chunk");
	assert_eq!(bytes.len(), 1);
	assert_eq!(bytes[0].0, statement);
	assert!(events.next().is_none(), "No more messages expected");
}

#[test]
fn split_in_chunks_multiple_small_statements_fit_in_one_chunk() {
	let statements: Vec<Vec<u8>> = (0..10).map(|i| vec![i; 100]).collect();
	let mut events = split_in_chunks(statements.clone()).into_iter();

	let StatementEvent::NewStatements { statements: bytes, .. } =
		events.next().expect("Should receive one chunk");
	assert_eq!(bytes.len(), 10);
	for (i, b) in bytes.iter().enumerate() {
		assert_eq!(b.0, statements[i]);
	}
	assert!(events.next().is_none(), "No more messages expected");
}

#[test]
fn split_in_chunks_splits_large_statements() {
	// Each statement is 1 MB of SCALE bytes → 2 MB estimated JSON size.
	// MAX_CHUNK_BYTES_LIMIT is 4 MB, so at most 2 statements per chunk.
	let statement_size = 1024 * 1024;
	let statements: Vec<Vec<u8>> = (0u8..5).map(|i| vec![i; statement_size]).collect();

	let mut all_received = Vec::new();
	for StatementEvent::NewStatements { statements: bytes, .. } in
		split_in_chunks(statements.clone())
	{
		// Each chunk's total JSON estimate must not exceed MAX_CHUNK_BYTES_LIMIT
		let json_size: usize = bytes.iter().map(|b| b.0.len() * 2).sum();
		assert!(
			json_size <= MAX_CHUNK_BYTES_LIMIT,
			"Chunk JSON size {} exceeds limit {}",
			json_size,
			MAX_CHUNK_BYTES_LIMIT
		);
		all_received.extend(bytes);
	}
	assert_eq!(all_received.len(), 5);
	for (i, b) in all_received.iter().enumerate() {
		assert_eq!(b.0, statements[i]);
	}
}

#[test]
fn split_in_chunks_oversized_statement_is_skipped() {
	// A single statement whose JSON estimate exceeds MAX_CHUNK_BYTES_LIMIT.
	// The function skips it because the chunk is empty and the statement alone exceeds the limit.
	let oversized = vec![0u8; MAX_CHUNK_BYTES_LIMIT];
	let events = split_in_chunks(vec![oversized]);

	assert_eq!(
		events,
		vec![StatementEvent::NewStatements { statements: vec![], remaining: Some(0) }],
		"Oversized statement should be silently dropped"
	);
}

#[test]
fn split_in_chunks_oversized_statement_between_normal_ones() {
	let small1 = vec![1u8; 100];
	// JSON estimate = MAX_CHUNK_BYTES_LIMIT * 2, exceeds limit
	let oversized = vec![0u8; MAX_CHUNK_BYTES_LIMIT];
	let small2 = vec![2u8; 100];
	let mut events = split_in_chunks(vec![small1.clone(), oversized, small2.clone()]).into_iter();

	// The oversized statement is skipped; small1 and small2 are sent together in one chunk.
	let StatementEvent::NewStatements { statements: bytes, .. } =
		events.next().expect("Should receive chunk with both small statements");
	assert_eq!(bytes.len(), 2);
	assert_eq!(bytes[0].0, small1);
	assert_eq!(bytes[1].0, small2);
	assert!(events.next().is_none(), "No more messages expected");
}

#[test]
fn split_in_chunks_boundary_exact_fit() {
	// Create statements that exactly fill the limit: each is MAX_CHUNK_BYTES_LIMIT / 2 SCALE
	// bytes → MAX_CHUNK_BYTES_LIMIT JSON bytes estimate per statement.
	let half_limit = MAX_CHUNK_BYTES_LIMIT / 2;
	let s1 = vec![1u8; half_limit];
	let s2 = vec![2u8; half_limit];
	let s3 = vec![3u8; half_limit];

	let chunks: Vec<_> = split_in_chunks(vec![s1.clone(), s2.clone(), s3.clone()])
		.into_iter()
		.map(|StatementEvent::NewStatements { statements, .. }| statements)
		.collect();

	assert_eq!(chunks.len(), 3, "Each statement should be its own chunk");
	assert_eq!(chunks[0].len(), 1);
	assert_eq!(chunks[0][0].0, s1);
	assert_eq!(chunks[1][0].0, s2);
	assert_eq!(chunks[2][0].0, s3);
}
