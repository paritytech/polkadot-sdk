// This file is part of Cumulus.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// 	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use alloc::vec::Vec;
use core::hash::{BuildHasher, Hash};
use hashbrown::HashTable;

const SHARDS: usize = 16;

/// An insert-only hash map that keeps every table allocation bounded.
///
/// Entries are spread over [`SHARDS`] shards by their hash. Each shard is a list of tables. When
/// the last table of a shard is full and growing it would allocate more than
/// `max_table_allocation` bytes, new entries go into a fresh table instead.
pub struct ShardedHashMap<K, V, S> {
	hash_builder: S,
	max_table_allocation: usize,
	shards: [Vec<HashTable<(K, V)>>; SHARDS],
}

impl<K, V, S: Default> Default for ShardedHashMap<K, V, S> {
	fn default() -> Self {
		Self::with_max_table_allocation(sp_core::MAX_POSSIBLE_ALLOCATION as usize / 2)
	}
}

impl<K, V, S: Default> ShardedHashMap<K, V, S> {
	/// Creates an empty map whose tables never allocate more than `max_table_allocation` bytes.
	pub fn with_max_table_allocation(max_table_allocation: usize) -> Self {
		Self { hash_builder: S::default(), max_table_allocation, shards: Default::default() }
	}
}

impl<K: Eq + Hash, V, S: BuildHasher> ShardedHashMap<K, V, S> {
	/// Returns the value stored for `key`.
	pub fn get(&self, key: &K) -> Option<&V> {
		let hash = self.hash_builder.hash_one(key);
		self.shards[shard_index(hash)]
			.iter()
			.find_map(|table| table.find(hash, |(stored_key, _)| stored_key == key))
			.map(|(_, value)| value)
	}

	/// Returns the value stored for `key`, or stores and returns the value from `fetch`.
	///
	/// Nothing is stored if `fetch` fails.
	pub fn get_or_insert_with<E>(
		&mut self,
		key: K,
		fetch: impl FnOnce() -> Result<V, E>,
	) -> Result<&V, E> {
		let hash = self.hash_builder.hash_one(&key);
		let is_key = |(stored_key, _): &(K, V)| *stored_key == key;
		let tables = &mut self.shards[shard_index(hash)];

		let found = tables.iter().enumerate().find_map(|(table_index, table)| {
			table
				.find_bucket_index(hash, is_key)
				.map(|bucket_index| (table_index, bucket_index))
		});
		if let Some((table_index, bucket_index)) = found {
			return Ok(&tables[table_index].get_bucket(bucket_index).expect("Found above; qed").1);
		}

		let value = fetch()?;
		if !tables.last().is_some_and(|table| can_insert(table, self.max_table_allocation)) {
			tables.push(HashTable::new());
		}
		let table = tables.last_mut().expect("A table was pushed above if there was none; qed");
		let hash_builder = &self.hash_builder;
		let entry = table.insert_unique(hash, (key, value), |(key, _)| hash_builder.hash_one(key));
		Ok(&entry.into_mut().1)
	}
}

/// Hashbrown takes the bucket index and the control tag from the low 32 bits of the hash on
/// 32-bit targets, so the shard is taken from bits above them to keep entries spread out within
/// each shard.
fn shard_index(hash: u64) -> usize {
	(hash >> 32) as usize % SHARDS
}

fn can_insert<T>(table: &HashTable<T>, max_table_allocation: usize) -> bool {
	table.len() < table.capacity() || allocation_size_after_growth(table) <= max_table_allocation
}

/// A full table doubles its number of buckets when it grows.
fn allocation_size_after_growth<T>(table: &HashTable<T>) -> usize {
	2 * table.allocation_size()
}

#[cfg(test)]
mod tests {
	use super::*;
	use rand::Rng;
	use std::collections::hash_map::RandomState;

	type TestMap = ShardedHashMap<u64, u64, RandomState>;

	fn tables(map: &TestMap) -> impl Iterator<Item = &HashTable<(u64, u64)>> {
		map.shards.iter().flatten()
	}

	#[test]
	fn stored_value_is_returned_without_fetching_again() {
		// The trie cache relies on this to decode every trie node only once.
		let mut map = TestMap::default();
		assert_eq!(map.get_or_insert_with(1, || Ok::<_, ()>(10)), Ok(&10));

		assert_eq!(
			map.get_or_insert_with(1, || -> Result<u64, ()> { panic!("fetched again") }),
			Ok(&10)
		);
		assert_eq!(map.get(&1), Some(&10));
		assert_eq!(map.get(&2), None);
	}

	#[test]
	fn failed_fetch_stores_nothing() {
		// A node that could not be fetched must not be served from the cache later.
		let mut map = TestMap::default();
		assert_eq!(map.get_or_insert_with(1, || Err("missing")), Err("missing"));

		assert_eq!(map.get(&1), None);
		assert_eq!(map.get_or_insert_with(1, || Ok::<_, ()>(10)), Ok(&10));
	}

	#[test]
	fn full_tables_are_followed_by_new_tables_within_the_size_limit() {
		let max_table_allocation = 16 * 1024;
		let mut map = TestMap::with_max_table_allocation(max_table_allocation);
		let keys = 0..20_000;
		for key in keys.clone() {
			map.get_or_insert_with(key, || Ok::<_, ()>(key * 2)).unwrap();
		}

		assert!(map.shards.iter().all(|shard| shard.len() > 1), "Every shard overflows");
		assert!(tables(&map).all(|table| table.allocation_size() <= max_table_allocation));
		for key in keys {
			assert_eq!(map.get(&key), Some(&(key * 2)));
			assert_eq!(
				map.get_or_insert_with(key, || -> Result<u64, ()> { panic!("fetched again") }),
				Ok(&(key * 2))
			);
		}
		assert_eq!(tables(&map).map(HashTable::len).sum::<usize>(), 20_000);
	}

	fn assert_growth_estimate_holds<Payload: Default>() {
		let mut table = HashTable::new();
		let insert_next = |table: &mut HashTable<(u64, Payload)>| {
			let hash = table.len() as u64;
			table.insert_unique(hash, (hash, Payload::default()), |(hash, _)| *hash);
		};
		insert_next(&mut table);
		while table.allocation_size() < 4 * 1024 * 1024 {
			while table.len() < table.capacity() {
				insert_next(&mut table);
			}
			let estimate = allocation_size_after_growth(&table);
			insert_next(&mut table);
			assert!(
				table.allocation_size() <= estimate,
				"Grew to {} bytes, estimated {estimate}",
				table.allocation_size()
			);
		}
	}

	#[test]
	fn growth_estimate_is_never_below_the_real_allocation() {
		// The size limit is enforced before hashbrown allocates, as a refused allocation in
		// `validate_block` cannot be recovered from. This pins the estimate to hashbrown's real
		// growth behaviour.
		assert_growth_estimate_holds::<()>();
		assert_growth_estimate_holds::<[u64; 16]>();
	}

	#[test]
	fn random_keys_are_spread_evenly_over_shards() {
		// `validate_block` uses foldhash; an uneven spread would make some tables much bigger.
		let mut map = ShardedHashMap::<[u8; 32], (), foldhash::quality::RandomState>::default();
		let mut rng = rand::thread_rng();
		let key_count = 200_000;
		for _ in 0..key_count {
			map.get_or_insert_with(rng.gen(), || Ok::<_, ()>(())).unwrap();
		}

		let largest_shard = map
			.shards
			.iter()
			.map(|shard| shard.iter().map(HashTable::len).sum::<usize>())
			.max()
			.unwrap();
		assert!(largest_shard < 2 * key_count / SHARDS, "Largest shard has {largest_shard} keys");
	}
}
