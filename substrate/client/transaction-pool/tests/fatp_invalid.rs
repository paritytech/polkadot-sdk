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

//! Tests of invalid transactions handling for fork-aware transaction pool.

pub mod fatp_common;

use fatp_common::{
	finalized_block_event, invalid_hash, new_best_block_event, pool, TestPoolBuilder, LOG_TARGET,
	SOURCE,
};
use futures::{executor::block_on, FutureExt, StreamExt};
use sc_transaction_pool::ChainApi;
use sc_transaction_pool_api::{
	error::{Error as TxPoolError, IntoPoolError},
	MaintainedTransactionPool, TransactionPool, TransactionStatus,
};
use sp_runtime::transaction_validity::{InvalidTransaction, TransactionValidityError};
use std::pin::Pin;
use substrate_test_runtime_client::{
	runtime::{Block, Hash, Header},
	Sr25519Keyring::*,
};
use substrate_test_runtime_transaction_pool::{uxt, TestApi};
use tracing::debug;

#[test]
fn fatp_invalid_three_views_stale_gets_rejected() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt0 = uxt(Alice, 200);
	let xt1 = uxt(Alice, 200);

	let header02a = api.push_block_with_parent(header01.hash(), vec![], true);
	let header02b = api.push_block_with_parent(header01.hash(), vec![], true);
	let header02c = api.push_block_with_parent(header01.hash(), vec![], true);
	api.set_nonce(header02a.hash(), Alice.into(), 201);
	api.set_nonce(header02b.hash(), Alice.into(), 201);
	api.set_nonce(header02c.hash(), Alice.into(), 201);

	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02a.hash())));
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02a.hash()), header02b.hash())));
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02b.hash()), header02c.hash())));

	let result0 = block_on(pool.submit_one(invalid_hash(), SOURCE, xt0.clone()));
	let result1 = block_on(pool.submit_one(invalid_hash(), SOURCE, xt1.clone()));

	assert!(matches!(
		result0.as_ref().unwrap_err().0,
		TxPoolError::InvalidTransaction(InvalidTransaction::Stale)
	));
	assert!(matches!(
		result1.as_ref().unwrap_err().0,
		TxPoolError::InvalidTransaction(InvalidTransaction::Stale)
	));
}

#[test]
fn fatp_invalid_three_views_invalid_gets_rejected() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt0 = uxt(Alice, 200);
	let xt1 = uxt(Alice, 200);
	let header02a = api.push_block_with_parent(header01.hash(), vec![], true);
	let header02b = api.push_block_with_parent(header01.hash(), vec![], true);
	let header02c = api.push_block_with_parent(header01.hash(), vec![], true);

	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02a.hash())));
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02a.hash()), header02b.hash())));
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02b.hash()), header02c.hash())));

	api.add_invalid(&xt0);
	api.add_invalid(&xt1);

	let result0 = block_on(pool.submit_one(invalid_hash(), SOURCE, xt0.clone()));
	let result1 = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt1.clone())).map(|_| ());

	assert!(matches!(
		result0.as_ref().unwrap_err().0,
		TxPoolError::InvalidTransaction(InvalidTransaction::Custom(_))
	));
	assert!(matches!(
		result1.as_ref().unwrap_err().0,
		TxPoolError::InvalidTransaction(InvalidTransaction::Custom(_))
	));
}

#[test]
fn fatp_transactions_purging_invalid_on_finalization_works() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let xt1 = uxt(Alice, 200);
	let xt2 = uxt(Alice, 201);
	let xt3 = uxt(Alice, 202);

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let watcher1 = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt1.clone())).unwrap();
	let watcher2 = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt2.clone())).unwrap();
	let watcher3 = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt3.clone())).unwrap();

	assert_eq!(api.validation_requests().len(), 3);
	assert_eq!(pool.status_all()[&header01.hash()].ready, 3);
	assert_eq!(block_on(pool.mempool_len()), (0, 3));

	let header02 = api.push_block(2, vec![], true);
	api.add_invalid(&xt1);
	api.add_invalid(&xt2);
	api.add_invalid(&xt3);
	block_on(pool.maintain(finalized_block_event(&pool, header01.hash(), header02.hash())));

	// wait 10 blocks for revalidation
	let mut prev_header = header02.clone();
	for n in 3..=11 {
		let header = api.push_block(n, vec![], true);
		let event = finalized_block_event(&pool, prev_header.hash(), header.hash());
		block_on(pool.maintain(event));
		prev_header = header;
	}

	assert_eq!(block_on(pool.mempool_len()), (0, 0));

	assert_watcher_stream!(watcher1, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_watcher_stream!(watcher2, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_watcher_stream!(watcher3, [TransactionStatus::Ready, TransactionStatus::Invalid]);
}

#[test]
fn fatp_transactions_purging_invalid_on_finalization_works2() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();
	let xt1 = uxt(Alice, 200);
	let xt2 = uxt(Alice, 201);

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));
	block_on(pool.submit_one(invalid_hash(), SOURCE, xt1.clone())).unwrap();

	let watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt2.clone())).unwrap();
	assert_eq!(pool.status_all()[&header01.hash()].ready, 2);
	assert_eq!(api.validation_requests().len(), 2);

	let header02 = api.push_block(2, vec![xt1.clone()], true);
	api.add_invalid(&xt2);
	block_on(pool.maintain(finalized_block_event(&pool, api.genesis_hash(), header02.hash())));

	assert_eq!(pool.status_all()[&header02.hash()].ready, 1);

	// wait 10 blocks for revalidation
	let mut prev_header = header02.clone();
	for _ in 3..=11 {
		let header = api.push_block_with_parent(prev_header.hash(), vec![], true);
		let event = finalized_block_event(&pool, prev_header.hash(), header.hash());
		block_on(pool.maintain(event));
		prev_header = header;
	}

	assert_watcher_stream!(watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_eq!(pool.status_all()[&prev_header.hash()].ready, 0);
}

#[test]
fn should_not_retain_invalid_hashes_from_retracted() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();
	let xt = uxt(Alice, 200);

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));
	let watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt.clone())).unwrap();

	let header02a = api.push_block_with_parent(header01.hash(), vec![xt.clone()], true);

	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02a.hash())));
	assert_eq!(pool.status_all()[&header02a.hash()].ready, 0);

	api.add_invalid(&xt);
	let header02b = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(finalized_block_event(&pool, api.genesis_hash(), header02b.hash())));

	// wait 10 blocks for revalidation
	let mut prev_header = header02b.clone();
	for _ in 3..=11 {
		let header = api.push_block_with_parent(prev_header.hash(), vec![], true);
		let event = finalized_block_event(&pool, prev_header.hash(), header.hash());
		block_on(pool.maintain(event));
		prev_header = header;
	}

	assert_watcher_stream!(
		watcher,
		[
			TransactionStatus::Ready,
			TransactionStatus::InBlock((header02a.hash(), 0)),
			TransactionStatus::Invalid
		]
	);

	// todo: shall revalidation check finalized (fork's tip) view?
	assert_eq!(pool.status_all()[&prev_header.hash()].ready, 0);
}

#[test]
fn fatp_watcher_invalid_many_revalidation() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt0 = uxt(Alice, 200);
	let xt1 = uxt(Alice, 201);
	let xt2 = uxt(Alice, 202);
	let xt3 = uxt(Alice, 203);
	let xt4 = uxt(Alice, 204);

	let submissions = vec![
		pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone()),
		pool.submit_and_watch(invalid_hash(), SOURCE, xt1.clone()),
		pool.submit_and_watch(invalid_hash(), SOURCE, xt2.clone()),
		pool.submit_and_watch(invalid_hash(), SOURCE, xt3.clone()),
		pool.submit_and_watch(invalid_hash(), SOURCE, xt4.clone()),
	];

	let submissions = block_on(futures::future::join_all(submissions));
	assert_eq!(pool.status_all()[&header01.hash()].ready, 5);

	let mut watchers = submissions.into_iter().map(Result::unwrap).collect::<Vec<_>>();
	let xt4_watcher = watchers.remove(4);
	let xt3_watcher = watchers.remove(3);
	let xt2_watcher = watchers.remove(2);
	let xt1_watcher = watchers.remove(1);
	let xt0_watcher = watchers.remove(0);

	api.add_invalid(&xt3);
	api.add_invalid(&xt4);

	let header02 = api.push_block(2, vec![], true);
	block_on(pool.maintain(finalized_block_event(&pool, header01.hash(), header02.hash())));

	// todo: shall revalidation check finalized (fork's tip) view?
	assert_eq!(pool.status_all()[&header02.hash()].ready, 5);

	let header03 = api.push_block(3, vec![xt0.clone(), xt1.clone(), xt2.clone()], true);
	block_on(pool.maintain(finalized_block_event(&pool, header02.hash(), header03.hash())));

	// wait 10 blocks for revalidation
	let mut prev_header = header03.clone();
	for n in 4..=11 {
		let header = api.push_block(n, vec![], true);
		let event = finalized_block_event(&pool, prev_header.hash(), header.hash());
		block_on(pool.maintain(event));
		prev_header = header;
	}

	assert_watcher_stream!(
		xt0_watcher,
		[
			TransactionStatus::Ready,
			TransactionStatus::InBlock((header03.hash(), 0)),
			TransactionStatus::Finalized((header03.hash(), 0))
		]
	);
	assert_watcher_stream!(
		xt1_watcher,
		[
			TransactionStatus::Ready,
			TransactionStatus::InBlock((header03.hash(), 1)),
			TransactionStatus::Finalized((header03.hash(), 1))
		]
	);
	assert_watcher_stream!(
		xt2_watcher,
		[
			TransactionStatus::Ready,
			TransactionStatus::InBlock((header03.hash(), 2)),
			TransactionStatus::Finalized((header03.hash(), 2))
		]
	);
	assert_watcher_stream!(xt3_watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_watcher_stream!(xt4_watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
}

#[test]
fn fatp_watcher_invalid_fails_on_submission() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);

	let event = new_best_block_event(&pool, None, header01.hash());
	block_on(pool.maintain(event));

	let xt0 = uxt(Alice, 150);
	let xt0_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone()));
	let xt0_watcher = xt0_watcher.map(|_| ());

	assert_pool_status!(header01.hash(), &pool, 0, 0);
	// Alice's nonce in state is 200, tx is 150.
	assert!(matches!(
		xt0_watcher.unwrap_err().into_pool_error(),
		Ok(TxPoolError::InvalidTransaction(InvalidTransaction::Stale))
	));
}

#[test]
fn fatp_watcher_invalid_single_revalidation() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);
	let event = new_best_block_event(&pool, Some(api.genesis_hash()), header01.hash());
	block_on(pool.maintain(event));

	let xt0 = uxt(Alice, 200);
	let xt0_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone())).unwrap();

	api.add_invalid(&xt0);

	let header02 = api.push_block_with_parent(header01.hash(), vec![], true);
	let event = finalized_block_event(&pool, header01.hash(), header02.hash());
	block_on(pool.maintain(event));

	// wait 10 blocks for revalidation
	let mut prev_header = header02;
	for n in 3..=11 {
		let header = api.push_block(n, vec![], true);
		let event = finalized_block_event(&pool, prev_header.hash(), header.hash());
		block_on(pool.maintain(event));
		prev_header = header;
	}

	let xt0_events = futures::executor::block_on_stream(xt0_watcher).collect::<Vec<_>>();
	debug!(target: LOG_TARGET, ?xt0_events, "xt0_events");
	assert_eq!(xt0_events, vec![TransactionStatus::Ready, TransactionStatus::Invalid]);
}

#[test]
fn fatp_watcher_invalid_single_revalidation2() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let xt0 = uxt(Alice, 200);
	let xt0_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone())).unwrap();
	assert_eq!(block_on(pool.mempool_len()), (0, 1));

	let header01 = api.push_block(1, vec![], true);
	let event = finalized_block_event(&pool, api.genesis_hash(), header01.hash());
	block_on(pool.maintain(event));
	api.add_invalid(&xt0);

	// note: the tx will be revalidated in view::revalidation, not in mempool revalidation (which
	// would require waiting 10 blocks).
	// waiting 10 blocks is excessive, but we may want to keep it.
	let mut prev_header = header01;
	for n in 2..=11 {
		let header = api.push_block(n, vec![], true);
		let event = finalized_block_event(&pool, prev_header.hash(), header.hash());
		block_on(pool.maintain(event));
		prev_header = header;
	}

	let xt0_events = futures::executor::block_on_stream(xt0_watcher).collect::<Vec<_>>();
	debug!(target: LOG_TARGET, ?xt0_events, "xt0_events");
	assert_eq!(xt0_events, vec![TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_eq!(block_on(pool.mempool_len()), (0, 0));
}

#[test]
fn fatp_invalid_report_stale_or_future_works_as_expected() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = TestPoolBuilder::new().build();
	api.set_nonce(api.genesis_hash(), Bob.into(), 300);
	api.set_nonce(api.genesis_hash(), Charlie.into(), 400);
	api.set_nonce(api.genesis_hash(), Dave.into(), 500);

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt0 = uxt(Alice, 200);
	let xt1 = uxt(Bob, 300);
	let xt2 = uxt(Charlie, 400);
	let xt3 = uxt(Dave, 500);

	let xt0_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone())).unwrap();
	let xt1_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt1.clone())).unwrap();
	let xt2_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt2.clone())).unwrap();
	let xt3_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt3.clone())).unwrap();

	assert_pool_status!(header01.hash(), &pool, 4, 0);
	assert_ready_iterator!(header01.hash(), pool, [xt0, xt1, xt2, xt3]);

	// future/stale are ignored when at is None
	let xt0_report = (
		pool.api().hash_and_length(&xt0).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::Future)),
	);
	let invalid_txs = [xt0_report].into();
	let result = block_on(pool.report_invalid(None, invalid_txs));
	assert!(result.is_empty());
	assert_ready_iterator!(header01.hash(), pool, [xt0, xt1, xt2, xt3]);

	// future/stale are applied when at is provided
	let xt0_report = (
		pool.api().hash_and_length(&xt0).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::Future)),
	);
	let xt1_report = (
		pool.api().hash_and_length(&xt1).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::Stale)),
	);
	let invalid_txs = [xt0_report, xt1_report].into();
	let result = block_on(pool.report_invalid(Some(header01.hash()), invalid_txs));
	// stale/future does not cause tx to be removed from the pool
	assert!(result.is_empty());
	// assert_eq!(result[0].hash, pool.api().hash_and_length(&xt0).0);
	assert_ready_iterator!(header01.hash(), pool, [xt2, xt3]);

	// None error means force removal
	// todo

	assert_watcher_stream!(xt0_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt1_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt2_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt3_watcher, [TransactionStatus::Ready]);
}

#[test]
fn fatp_invalid_report_future_dont_remove_from_pool() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = TestPoolBuilder::new().build();
	api.set_nonce(api.genesis_hash(), Bob.into(), 300);
	api.set_nonce(api.genesis_hash(), Charlie.into(), 400);
	api.set_nonce(api.genesis_hash(), Dave.into(), 500);
	api.set_nonce(api.genesis_hash(), Eve.into(), 600);

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt0 = uxt(Alice, 200);
	let xt1 = uxt(Bob, 300);
	let xt2 = uxt(Charlie, 400);
	let xt3 = uxt(Dave, 500);
	let xt4 = uxt(Eve, 600);

	let xt0_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone())).unwrap();
	let xt1_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt1.clone())).unwrap();
	let xt2_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt2.clone())).unwrap();
	let xt3_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt3.clone())).unwrap();
	let xt4_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt4.clone())).unwrap();

	assert_pool_status!(header01.hash(), &pool, 5, 0);
	assert_ready_iterator!(header01.hash(), pool, [xt0, xt1, xt2, xt3, xt4]);

	let header02 = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02.hash())));

	assert_pool_status!(header02.hash(), &pool, 5, 0);
	assert_ready_iterator!(header02.hash(), pool, [xt0, xt1, xt2, xt3, xt4]);

	let xt0_report = (
		pool.api().hash_and_length(&xt0).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::Stale)),
	);
	let xt1_report = (
		pool.api().hash_and_length(&xt1).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::Future)),
	);
	let xt4_report = (
		pool.api().hash_and_length(&xt4).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::BadProof)),
	);
	let invalid_txs = [xt0_report, xt1_report, xt4_report].into();
	let result = block_on(pool.report_invalid(Some(header01.hash()), invalid_txs));

	assert_watcher_stream!(xt4_watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);

	// future does not cause tx to be removed from the pool
	assert!(result.len() == 1);
	assert!(result[0] == pool.api().hash_and_length(&xt4).0);
	assert_ready_iterator!(header01.hash(), pool, [xt2, xt3]);

	assert_pool_status!(header02.hash(), &pool, 4, 0);
	assert_ready_iterator!(header02.hash(), pool, [xt0, xt1, xt2, xt3]);

	assert_watcher_stream!(xt0_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt1_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt2_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt3_watcher, [TransactionStatus::Ready]);
}

#[test]
fn fatp_invalid_tx_is_removed_from_the_pool() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = TestPoolBuilder::new().build();
	api.set_nonce(api.genesis_hash(), Bob.into(), 300);
	api.set_nonce(api.genesis_hash(), Charlie.into(), 400);
	api.set_nonce(api.genesis_hash(), Dave.into(), 500);

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt0 = uxt(Alice, 200);
	let xt1 = uxt(Bob, 300);
	let xt2 = uxt(Charlie, 400);
	let xt3 = uxt(Dave, 500);

	let xt0_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone())).unwrap();
	let xt1_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt1.clone())).unwrap();
	let xt2_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt2.clone())).unwrap();
	let xt3_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt3.clone())).unwrap();

	assert_pool_status!(header01.hash(), &pool, 4, 0);
	assert_ready_iterator!(header01.hash(), pool, [xt0, xt1, xt2, xt3]);

	let xt0_report = (
		pool.api().hash_and_length(&xt0).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::BadProof)),
	);
	let xt1_report = (pool.api().hash_and_length(&xt1).0, None);
	let invalid_txs = [xt0_report, xt1_report].into();
	let result = block_on(pool.report_invalid(Some(header01.hash()), invalid_txs));
	assert!(result.contains(&pool.api().hash_and_length(&xt0).0));
	assert_pool_status!(header01.hash(), &pool, 2, 0);
	assert_ready_iterator!(header01.hash(), pool, [xt2, xt3]);

	let header02 = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02.hash())));
	assert_pool_status!(header02.hash(), &pool, 2, 0);
	assert_ready_iterator!(header02.hash(), pool, [xt2, xt3]);

	assert_watcher_stream!(xt0_watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_watcher_stream!(xt1_watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_watcher_stream!(xt2_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt3_watcher, [TransactionStatus::Ready]);
}

#[test]
fn fatp_invalid_tx_is_removed_from_the_pool_future_subtree_stays() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = TestPoolBuilder::new().build();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt0 = uxt(Alice, 200);
	let xt1 = uxt(Alice, 201);
	let xt2 = uxt(Alice, 202);
	let xt3 = uxt(Alice, 203);

	let xt0_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone())).unwrap();
	let xt1_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt1.clone())).unwrap();
	let xt2_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt2.clone())).unwrap();
	let xt3_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt3.clone())).unwrap();

	assert_pool_status!(header01.hash(), &pool, 4, 0);
	assert_ready_iterator!(header01.hash(), pool, [xt0, xt1, xt2, xt3]);

	let xt0_report = (
		pool.api().hash_and_length(&xt0).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::BadProof)),
	);
	let invalid_txs = [xt0_report].into();
	let result = block_on(pool.report_invalid(Some(header01.hash()), invalid_txs));
	assert_eq!(result[0], pool.api().hash_and_length(&xt0).0);
	assert_pool_status!(header01.hash(), &pool, 0, 0);
	assert_ready_iterator!(header01.hash(), pool, []);

	let header02 = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02.hash())));
	assert_pool_status!(header02.hash(), &pool, 0, 3);
	assert_future_iterator!(header02.hash(), pool, [xt1, xt2, xt3]);

	assert_watcher_stream!(xt0_watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_watcher_stream!(xt1_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt2_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt3_watcher, [TransactionStatus::Ready]);
}

#[test]
fn fatp_invalid_tx_is_removed_from_the_pool2() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = TestPoolBuilder::new().build();
	api.set_nonce(api.genesis_hash(), Bob.into(), 300);
	api.set_nonce(api.genesis_hash(), Charlie.into(), 400);
	api.set_nonce(api.genesis_hash(), Dave.into(), 500);

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt0 = uxt(Alice, 200);
	let xt1 = uxt(Bob, 300);
	let xt2 = uxt(Charlie, 400);
	let xt3 = uxt(Dave, 500);

	let xt0_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt0.clone())).unwrap();
	let xt1_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt1.clone())).unwrap();
	let xt2_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt2.clone())).unwrap();
	let xt3_watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt3.clone())).unwrap();

	assert_pool_status!(header01.hash(), &pool, 4, 0);
	assert_ready_iterator!(header01.hash(), pool, [xt0, xt1, xt2, xt3]);

	let header02a = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02a.hash())));
	assert_pool_status!(header02a.hash(), &pool, 4, 0);
	assert_ready_iterator!(header02a.hash(), pool, [xt0, xt1, xt2, xt3]);

	let header02b = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02a.hash()), header02b.hash())));

	assert_pool_status!(header02b.hash(), &pool, 4, 0);
	assert_ready_iterator!(header02b.hash(), pool, [xt0, xt1, xt2, xt3]);

	let xt0_report = (
		pool.api().hash_and_length(&xt0).0,
		Some(TransactionValidityError::Invalid(InvalidTransaction::BadProof)),
	);
	let xt1_report = (pool.api().hash_and_length(&xt1).0, None);
	let invalid_txs = [xt0_report, xt1_report].into();
	let result = block_on(pool.report_invalid(Some(header01.hash()), invalid_txs));
	assert!(result.contains(&pool.api().hash_and_length(&xt0).0));
	assert_ready_iterator!(header01.hash(), pool, [xt2, xt3]);
	assert_pool_status!(header02a.hash(), &pool, 2, 0);
	assert_ready_iterator!(header02a.hash(), pool, [xt2, xt3]);
	assert_pool_status!(header02b.hash(), &pool, 2, 0);
	assert_ready_iterator!(header02b.hash(), pool, [xt2, xt3]);

	let header03 = api.push_block_with_parent(header02b.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02b.hash()), header03.hash())));
	assert_pool_status!(header03.hash(), &pool, 2, 0);
	assert_ready_iterator!(header03.hash(), pool, [xt2, xt3]);

	assert_watcher_stream!(xt0_watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_watcher_stream!(xt1_watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
	assert_watcher_stream!(xt2_watcher, [TransactionStatus::Ready]);
	assert_watcher_stream!(xt3_watcher, [TransactionStatus::Ready]);
}

/// Helper: creates a scenario where a tx is banned and becomes viewless (zero ready views).
///
/// Pattern:
/// 1. Create view at block 1. Submit tx — Ready.
/// 2. Fork: create views at block 2a and 2b (from block 1). Tx is Ready in both.
/// 3. Mark tx invalid (`add_invalid`).
/// 4. Create block 3 (child of 2a) → view cloned from 2a, view revalidation finds tx invalid →
///    banned in the rotator.
/// 5. Finalize block 3 → views at 2a and 2b (number < 3) are dropped → ready_transaction_views
///    becomes empty → Viewless event → needs_unban is set.
///
/// Returns (pool, api, last_finalized_hash, xt, watcher, executor) with the tx in mempool,
/// banned, and viewless.
fn setup_viewless_banned_tx() -> (
	sc_transaction_pool::ForkAwareTxPool<TestApi, Block>,
	std::sync::Arc<TestApi>,
	Hash,
	substrate_test_runtime_client::runtime::Extrinsic,
	Pin<Box<dyn futures::Stream<Item = TransactionStatus<Hash, Hash>> + Send>>,
	futures::executor::ThreadPool,
) {
	let (pool, api, executor) = pool();

	// Block 1: create view, submit tx — it's ready.
	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt = uxt(Alice, 200);
	let watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt.clone())).unwrap();
	assert_pool_status!(header01.hash(), &pool, 1, 0);

	// Fork: block 2a and 2b from block 1. Tx is Ready in both views.
	let header02a = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02a.hash())));
	assert_pool_status!(header02a.hash(), &pool, 1, 0);

	let header02b = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02a.hash()), header02b.hash())));
	assert_pool_status!(header02b.hash(), &pool, 1, 0);

	// Mark tx invalid — view revalidation on new views will ban it.
	api.add_invalid(&xt);

	// Block 3: child of 2a. View cloned from 2a (tx in pool). View revalidation finds tx
	// invalid → removed from view + banned in the rotator.
	let header03 = api.push_block_with_parent(header02a.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02b.hash()), header03.hash())));

	// Make tx valid again before finalization. The ban is already in the rotator from
	// view revalidation above. We need the tx to be valid at the finalized block so
	// mempool revalidation doesn't remove it.
	api.remove_invalid(&xt);

	// Finalize block 3. Views at 2a (number=2) and 2b (number=2) have number < 3 → dropped.
	// RemoveView for both → ready_transaction_views goes empty → Viewless event fires →
	// dropped_monitor_task sets needs_unban.
	block_on(pool.maintain(finalized_block_event(&pool, header01.hash(), header03.hash())));

	// Only one active view remains (block 3), no inactive views, and the tx is not in it
	// (banned).
	assert_eq!(pool.active_views_count(), 1);
	assert_eq!(pool.inactive_views_count(), 0);
	assert_pool_status!(header03.hash(), &pool, 0, 0);

	// Give the async dropped_monitor_task time to process the Viewless event.
	std::thread::sleep(std::time::Duration::from_millis(50));

	// Tx should still be in mempool — banned but not removed.
	assert_eq!(block_on(pool.mempool_len()), (0, 1));

	(pool, api, header03.hash(), xt, watcher, executor)
}

/// Transaction is banned and viewless. Make it valid again, then mempool revalidation at the
/// finalized block confirms it's valid → unban → tx re-enters new views as ready.
///
/// This reproduces the scenario observed in production logs where a tx gets
/// `Invalid(Payment)` on one fork but is valid on others.
#[test]
fn fatp_viewless_tx_unbanned_after_mempool_revalidation() {
	sp_tracing::try_init_simple();

	let (pool, api, last_finalized, xt, _watcher, _executor) = setup_viewless_banned_tx();

	// Tx is already valid (setup called remove_invalid after banning).
	// The ban is in the rotator but the tx is valid at finalized block.

	// Advance blocks with maintain events. Each new view will attempt to submit the tx
	// from mempool, but it will be rejected as TemporarilyBanned (visible in trace logs
	// as `check_is_known ... result=Err(Error(TemporarilyBanned))`).
	let mut prev = last_finalized;
	for n in 4..=14 {
		let header = api.push_block(n, vec![], true);
		block_on(pool.maintain(new_best_block_event(&pool, Some(prev), header.hash())));
		prev = header.hash();
	}

	// Finalize to trigger mempool revalidation.
	// needs_unban is set, tx is valid at finalized → revalidate_inner unbans it.
	// Note: unban happens in revalidate_inner which runs AFTER update_view_with_mempool,
	// so the tx won't enter the view created in this cycle.
	block_on(pool.maintain(finalized_block_event(&pool, last_finalized, prev)));

	// Tx should still be in mempool.
	assert_eq!(block_on(pool.mempool_len()), (0, 1));

	// One more block — now the ban is cleared and update_view_with_mempool picks it up.
	let header15 = api.push_block(15, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(prev), header15.hash())));

	// Verify the tx is on the ready iterator — it would be picked by the block author.
	assert_pool_status!(header15.hash(), &pool, 1, 0);
	assert_ready_iterator!(header15.hash(), pool, [xt]);
}

/// Transaction is banned and viewless. It stays invalid — mempool revalidation finds it
/// STILL invalid at the finalized block → removed from mempool. Second chance failed.
#[test]
fn fatp_viewless_tx_dropped_if_invalid_at_finalized() {
	sp_tracing::try_init_simple();

	let (pool, api, last_finalized, xt, watcher, _executor) = setup_viewless_banned_tx();

	// Mark tx invalid again — this time it's genuinely broken, not fork-specific.
	api.add_invalid(&xt);

	// Advance finalization to trigger mempool revalidation.
	// tx has needs_unban but is invalid at finalized → removed from mempool.
	let mut prev = last_finalized;
	for n in 4..=14 {
		let header = api.push_block(n, vec![], true);
		prev = header.hash();
	}
	block_on(pool.maintain(finalized_block_event(&pool, last_finalized, prev)));

	// Tx should be removed from mempool — genuinely invalid at finalized block.
	assert_eq!(block_on(pool.mempool_len()), (0, 0));

	// The user should have received the Invalid event.
	assert_watcher_stream!(watcher, [TransactionStatus::Ready, TransactionStatus::Invalid]);
}

/// An explicit removal (`author_removeExtrinsic`) must take the transaction out of the mempool
/// even when no view holds it, otherwise the removal request has no effect.
#[test]
fn fatp_explicit_removal_removes_viewless_tx_from_mempool() {
	sp_tracing::try_init_simple();

	let (pool, _api, _last_finalized, xt, _watcher, _executor) = setup_viewless_banned_tx();

	let explicit_removal = [(pool.api().hash_and_length(&xt).0, None)].into();
	block_on(pool.report_invalid(None, explicit_removal));

	assert_eq!(block_on(pool.mempool_len()), (0, 0));
}

/// The operator who requested an explicit removal must be told what was removed, also when the
/// transaction was only in the mempool.
#[test]
fn fatp_explicit_removal_reports_removed_viewless_tx() {
	sp_tracing::try_init_simple();

	let (pool, _api, _last_finalized, xt, _watcher, _executor) = setup_viewless_banned_tx();

	let xt_hash = pool.api().hash_and_length(&xt).0;
	let removed = block_on(pool.report_invalid(None, [(xt_hash, None)].into()));

	assert_eq!(removed, vec![xt_hash]);
}

/// An explicit removal of a transaction the pool never held removes nothing, so it must not be
/// reported as removed.
#[test]
fn fatp_explicit_removal_of_unknown_tx_reports_nothing() {
	sp_tracing::try_init_simple();

	let (pool, _api, _last_finalized, _xt, _watcher, _executor) = setup_viewless_banned_tx();

	let unknown_hash = pool.api().hash_and_length(&uxt(Bob, 0)).0;
	let removed = block_on(pool.report_invalid(None, [(unknown_hash, None)].into()));

	assert!(removed.is_empty());
	assert_eq!(block_on(pool.mempool_len()), (0, 1));
}

/// A transaction removed from both a view and the mempool is one removal, so it must be reported
/// once.
#[test]
fn fatp_explicit_removal_reports_tx_in_view_once() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt = uxt(Alice, 200);
	block_on(pool.submit_one(header01.hash(), SOURCE, xt.clone())).unwrap();
	assert_pool_status!(header01.hash(), &pool, 1, 0);

	let xt_hash = pool.api().hash_and_length(&xt).0;
	let removed = block_on(pool.report_invalid(None, [(xt_hash, None)].into()));

	assert_eq!(removed, vec![xt_hash]);
}

/// An explicitly removed viewless transaction must not come back once the mempool revalidation
/// finds it valid at the finalized block: a removal request is final, regardless of which fork
/// the transaction was valid on.
#[test]
fn fatp_explicit_removal_of_viewless_tx_survives_mempool_revalidation() {
	sp_tracing::try_init_simple();

	let (pool, api, last_finalized, xt, _watcher, _executor) = setup_viewless_banned_tx();

	let explicit_removal = [(pool.api().hash_and_length(&xt).0, None)].into();
	block_on(pool.report_invalid(None, explicit_removal));

	let mut prev = last_finalized;
	for n in 4..=14 {
		let header = api.push_block(n, vec![], true);
		block_on(pool.maintain(new_best_block_event(&pool, Some(prev), header.hash())));
		prev = header.hash();
	}
	block_on(pool.maintain(finalized_block_event(&pool, last_finalized, prev)));

	let header15 = api.push_block(15, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(prev), header15.hash())));

	assert_pool_status!(header15.hash(), &pool, 0, 0);
}

/// An explicit removal is an operator decision, not a verdict about one fork's state. A reorg
/// lifts the retracted fork's bans, but must not let the removed transaction back in.
#[test]
fn fatp_explicit_removal_ban_survives_resend_and_reorg() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt = uxt(Alice, 200);
	block_on(pool.submit_one(header01.hash(), SOURCE, xt.clone())).unwrap();

	let header02a = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02a.hash())));
	assert_pool_status!(header02a.hash(), &pool, 1, 0);

	let explicit_removal = [(pool.api().hash_and_length(&xt).0, None)].into();
	block_on(pool.report_invalid(None, explicit_removal));

	let resend = block_on(pool.submit_one(header02a.hash(), SOURCE, xt.clone()));
	assert!(matches!(resend.unwrap_err().0, TxPoolError::TemporarilyBanned));

	// Builds one more view on fork A, so the reorg below clones a view whose ban came from the
	// view itself rather than from the pending removal note.
	let header03a = api.push_block_with_parent(header02a.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02a.hash()), header03a.hash())));

	let header02b = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header03a.hash()), header02b.hash())));

	let resend = block_on(pool.submit_one(header02b.hash(), SOURCE, xt));
	assert!(matches!(resend.unwrap_err().0, TxPoolError::TemporarilyBanned));
	assert_pool_status!(header02b.hash(), &pool, 0, 0);
}

/// An explicit removal must hold even when another author includes the transaction in a block
/// that is later retracted, otherwise the reorg brings the removed transaction back.
#[test]
fn fatp_explicit_removal_ban_survives_resubmission_from_retracted_block() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt = uxt(Alice, 200);
	block_on(pool.submit_one(header01.hash(), SOURCE, xt.clone())).unwrap();

	let explicit_removal = [(pool.api().hash_and_length(&xt).0, None)].into();
	block_on(pool.report_invalid(None, explicit_removal));

	let header02a = api.push_block_with_parent(header01.hash(), vec![xt.clone()], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02a.hash())));

	let header03a = api.push_block_with_parent(header02a.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02a.hash()), header03a.hash())));

	let header02b = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header03a.hash()), header02b.hash())));

	assert_pool_status!(header02b.hash(), &pool, 0, 0);
	assert_eq!(block_on(pool.mempool_len()), (0, 0));
}

/// An explicit removal applies to the whole pool. A fork whose view never saw the transaction
/// must reject a resend too, otherwise the removed transaction comes back through that fork.
#[test]
fn fatp_explicit_removal_bans_tx_on_forks_that_never_saw_it() {
	sp_tracing::try_init_simple();

	let (pool, api, _) = pool();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let header02c = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02c.hash())));

	let xt = uxt(Alice, 200);
	let header02a = api.push_block_with_parent(header01.hash(), vec![xt.clone()], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02c.hash()), header02a.hash())));

	// Retracting 2a resubmits its transactions to the 2b view only.
	let header02b = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02a.hash()), header02b.hash())));
	assert_pool_status!(header02b.hash(), &pool, 1, 0);
	assert_pool_status!(header02c.hash(), &pool, 0, 0);

	let explicit_removal = [(pool.api().hash_and_length(&xt).0, None)].into();
	block_on(pool.report_invalid(None, explicit_removal));

	let resend = block_on(pool.submit_one(header02c.hash(), SOURCE, xt));
	assert!(matches!(resend.unwrap_err().0, TxPoolError::TemporarilyBanned));
	assert_pool_status!(header02c.hash(), &pool, 0, 0);
}

/// Helper: creates a scenario where a tx is banned on one fork only.
///
/// Pattern:
/// 1. Create view at block 1. Submit tx — Ready.
/// 2. Block 2a. Tx is Ready.
/// 3. Mark tx invalid (`add_invalid`).
/// 4. Blocks 3a and 4a. View revalidation finds tx invalid → removed from the view and banned in
///    the rotator, the 4a view is cloned with the ban.
///
/// Returns (pool, api, header01_hash, header04a, xt, watcher, executor) with the tx in mempool,
/// banned in the 4a view, still marked invalid and with only the `Ready` event emitted.
fn setup_tx_banned_on_fork_a() -> (
	sc_transaction_pool::ForkAwareTxPool<TestApi, Block>,
	std::sync::Arc<TestApi>,
	Hash,
	Header,
	substrate_test_runtime_client::runtime::Extrinsic,
	Pin<Box<dyn futures::Stream<Item = TransactionStatus<Hash, Hash>> + Send>>,
	futures::executor::ThreadPool,
) {
	let (pool, api, executor) = pool();

	let header01 = api.push_block(1, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, None, header01.hash())));

	let xt = uxt(Alice, 200);
	let mut watcher = block_on(pool.submit_and_watch(invalid_hash(), SOURCE, xt.clone())).unwrap();

	let header02a = api.push_block_with_parent(header01.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header01.hash()), header02a.hash())));
	assert_pool_status!(header02a.hash(), &pool, 1, 0);

	api.add_invalid(&xt);
	let header03a = api.push_block_with_parent(header02a.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header02a.hash()), header03a.hash())));
	let header04a = api.push_block_with_parent(header03a.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header03a.hash()), header04a.hash())));
	assert_pool_status!(header04a.hash(), &pool, 0, 0);
	assert_eq!(block_on(pool.mempool_len()), (0, 1));
	assert_eq!(block_on(watcher.next()), Some(TransactionStatus::Ready));

	(pool, api, header01.hash(), header04a, xt, watcher, executor)
}

/// A ban is a verdict about the state of one fork. After a reorg the new view is cloned from
/// the retracted fork's tip, so it must not keep that fork's bans: the transaction may be valid
/// on the new fork and should be included without waiting for the ban to expire.
#[test]
fn fatp_reorg_lifts_ban_set_on_retracted_fork() {
	sp_tracing::try_init_simple();

	let (pool, api, header01, header04a, xt, _watcher, _executor) = setup_tx_banned_on_fork_a();

	api.remove_invalid(&xt);
	let header02b = api.push_block_with_parent(header01, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header04a.hash()), header02b.hash())));

	assert_pool_status!(header02b.hash(), &pool, 1, 0);
	assert_ready_iterator!(header02b.hash(), pool, [xt]);
}

/// Lifting the retracted fork's bans only means the transaction gets checked against the new
/// fork. If it is invalid there too, it must be validated, kept out of the view and banned again,
/// but stay in the mempool without an `Invalid` event: other forks may still accept it.
#[test]
fn fatp_reorg_revalidates_tx_banned_on_retracted_fork() {
	sp_tracing::try_init_simple();

	let (pool, api, header01, header04a, _, mut watcher, _executor) = setup_tx_banned_on_fork_a();

	let validations_before_reorg = api.validation_requests().len();
	let header02b = api.push_block_with_parent(header01, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header04a.hash()), header02b.hash())));

	assert_eq!(api.validation_requests().len(), validations_before_reorg + 1);
	assert_pool_status!(header02b.hash(), &pool, 0, 0);
	assert_eq!(block_on(pool.mempool_len()), (0, 1));

	// Watcher events are delivered by a background task.
	std::thread::sleep(std::time::Duration::from_millis(50));
	assert!(watcher.next().now_or_never().is_none());
}

/// When the best block bounces back to a fork (4a -> 4b -> 5a), the 5a view is cloned from its
/// own parent 4a, even though the tree route retracts 4b. The bans of 4a were computed on the
/// same fork and must be kept, otherwise every fork switch would re-validate all banned
/// transactions.
#[test]
fn fatp_reorg_keeps_ban_set_on_ancestor_fork() {
	sp_tracing::try_init_simple();

	let (pool, api, _, header04a, _, _watcher, _executor) = setup_tx_banned_on_fork_a();

	let header04b = api.push_block_with_parent(header04a.parent_hash, vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header04a.hash()), header04b.hash())));
	assert_pool_status!(header04b.hash(), &pool, 0, 0);

	let validations_before_reorg = api.validation_requests().len();
	let header05a = api.push_block_with_parent(header04a.hash(), vec![], true);
	block_on(pool.maintain(new_best_block_event(&pool, Some(header04b.hash()), header05a.hash())));

	assert_eq!(api.validation_requests().len(), validations_before_reorg);
	assert_pool_status!(header05a.hash(), &pool, 0, 0);
	assert_eq!(block_on(pool.mempool_len()), (0, 1));
}
