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

//! Time until a newly attached filter finishes replaying (`ReplayDone`), against filters of
//! growing selectivity on the same store.
//!
//! The replay walks the admission log from the start, so its cost follows the size of the store,
//! not the number of statements that match. This records the baseline for that: the narrower the
//! filter, the larger the share of the walk that is wasted. Filters, on the fixture of
//! `benches/full_store/common.rs`:
//! - the 8 statements of one diverse topic.
//! - the 100 statements that carry both bounded topics.
//! - the ~10% of the store that carries both scaled topics.
//! - `Any`, the whole store.
//!
//! The fixture size follows `STMT_FIXTURE_N` (default ~4M). Reuses the fixture at
//! `$STMT_FIXTURE_DIR/db`.

#[allow(dead_code, unused_imports)]
#[path = "full_store/common.rs"]
mod common;

use common::*;
use futures::{executor::block_on, StreamExt};
use sc_statement_store::{MultiFilterSubscriptionApi, MultiFilterSubscriptionEvent};
use sp_statement_store::OptimizedTopicFilter;
use std::{
	sync::Arc,
	time::{Duration, Instant},
};

const REPEATS: usize = 5;

/// Attaches `filter` to a fresh subscription and returns how long it took until its replay was
/// done, and how many statements the replay delivered.
fn replay(store: &Arc<sc_statement_store::Store>, filter: &OptimizedTopicFilter) -> (f64, usize) {
	let (handle, mut stream) = store.create_subscription();
	let started = Instant::now();
	let filter_id = handle.add_filter(filter.clone()).expect("filter attaches");
	block_on(async {
		let mut delivered = 0;
		loop {
			match stream.next().await.expect("the subscription stays open") {
				MultiFilterSubscriptionEvent::ReplayStatements { statements, .. } => {
					delivered += statements.len()
				},
				MultiFilterSubscriptionEvent::ReplayDone { filter_id: done }
					if done == filter_id =>
				{
					break (started.elapsed().as_secs_f64(), delivered)
				},
				MultiFilterSubscriptionEvent::Stop => panic!("the replay was stopped"),
				_ => {},
			}
		}
	})
}

fn main() {
	let dir = std::path::PathBuf::from(
		std::env::var("STMT_FIXTURE_DIR")
			.expect("STMT_FIXTURE_DIR must point at the fixture directory"),
	);
	let (store, built) = open_or_build_fixture(&dir);
	if let Some(secs) = built {
		println!("REPLAY_META build_secs={:.1}", secs);
	}
	store.take_recent_statements().expect("take_recent_statements works");
	let store = Arc::new(store);
	println!("REPLAY_META store_statements={}", n_statements());

	let filters = [
		("diverse_8", match_all(&[diverse_topic()])),
		("bounded_100", match_all(&t01())),
		("scaled_10pct", match_all(&t23())),
		("any", OptimizedTopicFilter::Any),
	];
	for (name, filter) in filters {
		let mut samples = Vec::with_capacity(REPEATS);
		let mut delivered = 0;
		for _ in 0..REPEATS {
			let (secs, count) = replay(&store, &filter);
			samples.push(secs);
			delivered = count;
			// Let the matcher drop the previous subscription before the next one.
			std::thread::sleep(Duration::from_millis(200));
		}
		samples.sort_by(f64::total_cmp);
		println!(
			"REPLAY_META {} delivered={} median_ms={:.1} min_ms={:.1} max_ms={:.1}",
			name,
			delivered,
			samples[samples.len() / 2] * 1e3,
			samples[0] * 1e3,
			samples[samples.len() - 1] * 1e3,
		);
	}

	drop(store);
}
