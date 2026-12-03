// This file is part of Substrate.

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
use crate::{
	Address, BlockInfoProvider, BlockNumberOrTag, Bytes, ChainMetadata, ClientError, Filter,
	FilterBlockOption, FilterError, Log, ReceiptExtractor, ReceiptInfo, SubxtBlockInfoProvider,
	SyncLabel, SyncStateKey,
	block_sync::SyncCheckpoint,
	client::{SubstrateBlock, SubstrateBlockNumber},
};
use pallet_revive::evm::TransactionSigned;
use sp_core::{H256, U256};
use sqlx::{FromRow, QueryBuilder, Sqlite, SqlitePool, query, query_as, query_scalar};
use std::{
	collections::{BTreeMap, HashMap},
	sync::Arc,
};
use tokio::sync::Mutex;

const LOG_TARGET: &str = "eth-rpc::receipt_provider";
const MAX_LOG_RESULTS: usize = 10_000;

/// Format version of the rows this version of eth-rpc writes to the `receipts` table.
///
/// Recorded per block in `eth_to_substrate_blocks.receipts_version`. Receipts of a block with
/// another version are rebuilt from the node on request. Stored receipts keep what extraction
/// produced when the block was indexed: a later fix to receipt extraction reaches already indexed
/// blocks only if this constant is bumped with it. Bump it as well when the stored encoding
/// changes.
///
/// Rows of another version are not rewritten: indexing a block whose mapping exists is skipped.
/// After a bump, the receipts of every block indexed before it are rebuilt from the node on each
/// request, and their old rows stay on disk, until the block is removed by pruning or a fork.
/// Without pruning, that does not happen.
const RECEIPTS_VERSION: i64 = 1;

/// A row of the `logs` table, read by the checked queries with `query_as!` and by the built ones
/// through [`parse_log_row`].
#[derive(sqlx::FromRow)]
struct LogRow {
	block_hash: Vec<u8>,
	transaction_index: i64,
	log_index: i64,
	address: Vec<u8>,
	block_number: i64,
	transaction_hash: Vec<u8>,
	topic_0: Option<Vec<u8>>,
	topic_1: Option<Vec<u8>>,
	topic_2: Option<Vec<u8>>,
	topic_3: Option<Vec<u8>>,
	data: Option<Vec<u8>>,
}

impl From<LogRow> for Log {
	fn from(row: LogRow) -> Self {
		let topics = [row.topic_0, row.topic_1, row.topic_2, row.topic_3]
			.iter()
			.filter_map(|t| t.as_ref().map(|t| H256::from_slice(t)))
			.collect::<Vec<_>>();

		Log {
			address: Address::from_slice(&row.address),
			block_hash: H256::from_slice(&row.block_hash),
			block_number: U256::from(row.block_number as u64),
			data: Bytes::from(row.data.unwrap_or_default()),
			log_index: U256::from(row.log_index as u64),
			topics,
			transaction_hash: H256::from_slice(&row.transaction_hash),
			transaction_index: U256::from(row.transaction_index as u64),
			removed: false,
		}
	}
}

/// Parse a SQLite row from the `logs` table into a [`Log`].
fn parse_log_row(row: sqlx::sqlite::SqliteRow) -> Result<Log, sqlx::Error> {
	LogRow::from_row(&row).map(Log::from)
}

/// Encode a receipt for the `receipt` column of the `receipts` table.
///
/// The receipt is stored as its JSON serialization with an empty `logs` list: the logs are stored
/// in the `logs` table. Changing what this writes changes the stored format, which requires
/// bumping [`RECEIPTS_VERSION`].
fn encode_stored_receipt(receipt: &ReceiptInfo) -> Result<Vec<u8>, sqlx::Error> {
	// Every field is named, so adding one to `ReceiptInfo` fails to compile here.
	let ReceiptInfo {
		blob_gas_price,
		blob_gas_used,
		block_hash,
		block_number,
		contract_address,
		cumulative_gas_used,
		effective_gas_price,
		from,
		gas_used,
		logs: _,
		logs_bloom,
		root,
		status,
		to,
		transaction_hash,
		transaction_index,
		r#type,
	} = receipt;
	let receipt = ReceiptInfo {
		blob_gas_price: *blob_gas_price,
		blob_gas_used: *blob_gas_used,
		block_hash: *block_hash,
		block_number: *block_number,
		contract_address: *contract_address,
		cumulative_gas_used: *cumulative_gas_used,
		effective_gas_price: *effective_gas_price,
		from: *from,
		gas_used: *gas_used,
		logs: Vec::new(),
		logs_bloom: logs_bloom.clone(),
		root: *root,
		status: *status,
		to: *to,
		transaction_hash: *transaction_hash,
		transaction_index: *transaction_index,
		r#type: r#type.clone(),
	};
	serde_json::to_vec(&receipt).map_err(|err| sqlx::Error::Encode(err.into()))
}

/// Decode the `receipt` column of the `receipts` table.
///
/// The receipt comes back without logs; they are stored in the `logs` table.
fn decode_stored_receipt(receipt: &[u8]) -> Result<ReceiptInfo, sqlx::Error> {
	serde_json::from_slice(receipt).map_err(|err| sqlx::Error::Decode(err.into()))
}

/// Decode the `signed_tx` column of the `receipts` table.
fn decode_stored_signed_tx(signed_tx: &[u8]) -> Result<TransactionSigned, sqlx::Error> {
	TransactionSigned::decode(signed_tx).map_err(|err| sqlx::Error::Decode(err.into()))
}

/// What the database holds for one transaction of a block.
enum StoredTransaction {
	/// The block's receipts are not stored in [`RECEIPTS_VERSION`]: the block is unknown, or it
	/// was indexed before receipts were stored or in another format.
	NotStored,
	/// The block's receipts are stored and it has no transaction at the requested index.
	Missing,
	/// The stored signed transaction and its receipt.
	Found(TransactionSigned, ReceiptInfo),
}

/// SQLite connection pool with precomputed bulk-insert chunk sizes.
#[derive(Clone)]
pub struct DbContext {
	pool: SqlitePool,
	/// Max bound parameters per query.
	max_variable_number: usize,
	/// Chunk size for bulk INSERT into `transaction_hashes`.
	tx_insert_chunk_size: usize,
	/// Chunk size for bulk INSERT into `logs`.
	log_insert_chunk_size: usize,
	/// Chunk size for bulk INSERT into `receipts`.
	receipt_insert_chunk_size: usize,
}

impl DbContext {
	/// Conservative default for `SQLITE_LIMIT_VARIABLE_NUMBER`; SQLite >=3.32 uses 32766.
	pub const DEFAULT_MAX_VARIABLE_NUMBER: usize = 999;
	/// Columns in the `transaction_hashes` table.
	const TX_HASH_COLUMNS: usize = 3;
	/// Columns in the `logs` table.
	const LOG_COLUMNS: usize = 11;
	/// Columns in the `receipts` table.
	const RECEIPT_COLUMNS: usize = 4;

	pub fn new(pool: SqlitePool, max_variable_number: usize) -> Self {
		assert!(
			max_variable_number >= Self::LOG_COLUMNS,
			"SQLite max_variable_number ({max_variable_number}) must be >= {}",
			Self::LOG_COLUMNS
		);
		Self {
			pool,
			max_variable_number,
			tx_insert_chunk_size: max_variable_number / Self::TX_HASH_COLUMNS,
			log_insert_chunk_size: max_variable_number / Self::LOG_COLUMNS,
			receipt_insert_chunk_size: max_variable_number / Self::RECEIPT_COLUMNS,
		}
	}
}

/// ReceiptProvider stores transaction receipts and logs in a SQLite database.
#[derive(Clone)]
pub struct ReceiptProvider<B: BlockInfoProvider = SubxtBlockInfoProvider> {
	/// The database pool.
	db_ctx: DbContext,
	/// The block provider used to fetch blocks, and reconstruct receipts.
	block_provider: B,
	/// A means to extract receipts from extrinsics.
	receipt_extractor: ReceiptExtractor,
	/// When `Some`, old blocks will be pruned.
	keep_latest_n_blocks: Option<usize>,
	/// A Map of the latest block numbers to block hashes.
	block_number_to_hashes: Arc<Mutex<BTreeMap<SubstrateBlockNumber, BlockHashMap>>>,
}

/// Substrate block to Ethereum block mapping
#[derive(Clone, Debug, PartialEq, Eq)]
struct BlockHashMap {
	substrate_hash: H256,
	ethereum_hash: H256,
}

impl BlockHashMap {
	fn new(substrate_hash: H256, ethereum_hash: H256) -> Self {
		Self { substrate_hash, ethereum_hash }
	}
}

/// Provides information about a block,
/// This is an abstraction on top of [`SubstrateBlock`] that can't be mocked in tests.
/// Can be removed once <https://github.com/paritytech/subxt/issues/1883> is fixed.
pub trait BlockInfo {
	/// Returns the block hash.
	fn hash(&self) -> H256;
	/// Returns the block number.
	fn number(&self) -> SubstrateBlockNumber;
}

impl BlockInfo for SubstrateBlock {
	fn hash(&self) -> H256 {
		self.block_hash()
	}
	fn number(&self) -> SubstrateBlockNumber {
		self.block_number()
	}
}

/// Maximum number of entries kept in the block to hash map.
pub const MAX_CACHED_BLOCKS: usize = 256;

/// Upsert a sync label row, updating only when the existing `block_number`
/// compares with `$op` against the new value. `$op` must be `"<"` or `">"`.
macro_rules! upsert_sync_label {
	($pool:expr, $op:literal, $label:expr, $checkpoint:expr) => {{
		let label_str = $label.to_string();
		let block_number = $checkpoint.block_number as i64;
		let block_hash = $checkpoint.block_hash.map(|h| h.as_bytes().to_vec());
		query!(
			"INSERT INTO sync_state (label, block_number, block_hash)
			VALUES ($1, $2, $3)
			ON CONFLICT(label) DO UPDATE
				SET block_number = excluded.block_number, block_hash = excluded.block_hash
			WHERE sync_state.block_number " +
				$op + " excluded.block_number
			",
			label_str,
			block_number,
			block_hash
		)
		.execute($pool)
		.await?;
	}};
}

/// Insert the block mapping.
///
/// The row also marks the block's receipts as stored in [`RECEIPTS_VERSION`]: lookups in the block
/// are then answered from the `receipts` table alone, and a missing row there means the block has
/// no transaction at that index. Write the block's receipt rows, if any, in the same database
/// transaction before calling this.
async fn insert_block_mapping<'e, E: sqlx::Executor<'e, Database = Sqlite>>(
	executor: E,
	block_number: i64,
	block_map: &BlockHashMap,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
	let ethereum_hash_ref = block_map.ethereum_hash.as_ref();
	let substrate_hash_ref = block_map.substrate_hash.as_ref();
	query!(
		r#"
			INSERT OR REPLACE INTO eth_to_substrate_blocks
				(ethereum_block_hash, substrate_block_hash, receipts_version, block_number)
			VALUES ($1, $2, $3, $4)
			"#,
		ethereum_hash_ref,
		substrate_hash_ref,
		RECEIPTS_VERSION,
		block_number,
	)
	.execute(executor)
	.await
}

impl<B: BlockInfoProvider> ReceiptProvider<B> {
	/// Create a new `ReceiptProvider` with the given database URL and block provider.
	pub async fn new(
		db_ctx: DbContext,
		block_provider: B,
		receipt_extractor: ReceiptExtractor,
		keep_latest_n_blocks: Option<usize>,
	) -> Result<Self, ClientError> {
		sqlx::migrate!()
			.run(&db_ctx.pool)
			.await
			.map_err(|e| sqlx::Error::Migrate(e.into()))?;

		let provider = Self {
			db_ctx,
			block_provider,
			receipt_extractor,
			keep_latest_n_blocks,
			block_number_to_hashes: Default::default(),
		};
		provider.restore_first_evm_block().await?;

		Ok(provider)
	}

	/// Returns `true` if the block is before the auto-discovered `first_evm_block`.
	pub fn is_before_earliest_block(&self, at: &BlockNumberOrTag) -> bool {
		match at {
			BlockNumberOrTag::Number(block_number) => {
				self.receipt_extractor.is_before_first_evm_block(*block_number)
			},
			BlockNumberOrTag::Latest |
			BlockNumberOrTag::Finalized |
			BlockNumberOrTag::Safe |
			BlockNumberOrTag::Earliest |
			BlockNumberOrTag::Pending => false,
		}
	}

	/// The auto-discovered first EVM block, or `None` if not yet discovered.
	pub fn first_evm_block(&self) -> Option<SubstrateBlockNumber> {
		self.receipt_extractor.first_evm_block()
	}

	/// Set the auto-discovered first EVM block (in-memory + persisted to DB).
	pub async fn set_first_evm_block(
		&self,
		block_number: SubstrateBlockNumber,
	) -> Result<(), ClientError> {
		self.receipt_extractor.set_first_evm_block(block_number);
		self.set_sync_label(ChainMetadata::FirstEvmBlock, SyncCheckpoint::from_number(block_number))
			.await
	}

	/// Restore `first_evm_block` from DB, clearing it if the boundary has shifted.
	async fn restore_first_evm_block(&self) -> Result<(), ClientError> {
		let Some(evm_first) =
			self.get_sync_label(ChainMetadata::FirstEvmBlock).await?.map(|c| c.block_number)
		else {
			return Ok(());
		};

		let has_evm_hash = |block_number: SubstrateBlockNumber| async move {
			match self.block_provider.block_by_number(block_number).await.ok().flatten() {
				Some(block) => self
					.receipt_extractor
					.get_ethereum_block_hash(&block.hash(), block_number)
					.await
					.is_some(),
				None => false,
			}
		};

		// Stale if evm_first no longer has an EVM hash, or its predecessor now does.
		let current_has_evm = has_evm_hash(evm_first).await;
		let predecessor_has_evm =
			if evm_first > 0 { has_evm_hash(evm_first - 1).await } else { false };

		if !current_has_evm || predecessor_has_evm {
			log::warn!(target: LOG_TARGET,
				"🗄️ Stored first-evm-block=#{evm_first} is stale \
				 (has_evm={current_has_evm}, predecessor_has_evm={predecessor_has_evm}), \
				 clearing.");
			if let Err(e) = self.delete_sync_label(ChainMetadata::FirstEvmBlock).await {
				log::error!(target: LOG_TARGET,
					"🗄️ Failed to clear stale first-evm-block from DB: {e:?}");
			}
		} else {
			self.receipt_extractor.set_first_evm_block(evm_first);
		}
		Ok(())
	}

	// Get block hash and transaction index by transaction hash
	pub async fn find_transaction(&self, transaction_hash: &H256) -> Option<(H256, usize)> {
		let transaction_hash_bytes = transaction_hash.as_ref();
		let result = query!(
			r#"
			SELECT block_hash, transaction_index
			FROM transaction_hashes
			WHERE transaction_hash = $1
			"#,
			transaction_hash_bytes
		)
		.fetch_optional(&self.db_ctx.pool)
		.await
		.inspect_err(|err| {
			log::trace!(target: LOG_TARGET,
				"find_transaction: DB query failed for tx {transaction_hash:?}: {err:?}");
		})
		.ok()?
		.or_else(|| {
			log::trace!(target: LOG_TARGET,
				"find_transaction: tx {transaction_hash:?} not found in DB");
			None
		})?;

		let block_hash = H256::from_slice(&result.block_hash[..]);
		let transaction_index = result.transaction_index.try_into().ok()?;
		Some((block_hash, transaction_index))
	}

	/// Get the Substrate block hash for the given Ethereum block hash.
	pub async fn get_substrate_hash(&self, ethereum_block_hash: &H256) -> Option<H256> {
		let ethereum_hash = ethereum_block_hash.as_ref();
		let result = query!(
			r#"
			SELECT substrate_block_hash
			FROM eth_to_substrate_blocks
			WHERE ethereum_block_hash = $1
			"#,
			ethereum_hash
		)
		.fetch_optional(&self.db_ctx.pool)
		.await
		.inspect_err(|e| {
			log::error!(target: LOG_TARGET, "failed to get block mapping for ethereum block {ethereum_block_hash:?}, err: {e:?}");
		})
		.ok()?
		.or_else(||{
			log::trace!(target: LOG_TARGET, "No block mapping found for ethereum block: {ethereum_block_hash:?}");
			None
		})?;

		log::trace!(target: LOG_TARGET, "Get block mapping ethereum block: {:?} -> substrate block: {ethereum_block_hash:?}", H256::from_slice(&result.substrate_block_hash[..]));

		Some(H256::from_slice(&result.substrate_block_hash[..]))
	}

	/// Get the Ethereum block hash for the given Substrate block hash.
	pub async fn get_ethereum_hash(&self, substrate_block_hash: &H256) -> Option<H256> {
		let substrate_hash = substrate_block_hash.as_ref();
		let result = query!(
			r#"
			SELECT ethereum_block_hash
			FROM eth_to_substrate_blocks
			WHERE substrate_block_hash = $1
			"#,
			substrate_hash
		)
		.fetch_optional(&self.db_ctx.pool)
		.await
		.inspect_err(|e| {
			log::error!(target: LOG_TARGET, "failed to get block mapping for substrate block {substrate_block_hash:?}, err: {e:?}");
		})
		.ok()?
		.or_else(||{
			log::trace!(target: LOG_TARGET, "No block mapping found for substrate block: {substrate_block_hash:?}");
			None
		})?;

		log::trace!(target: LOG_TARGET, "Get block mapping substrate block: {substrate_block_hash:?} -> ethereum block: {:?}", H256::from_slice(&result.ethereum_block_hash[..]));

		Some(H256::from_slice(&result.ethereum_block_hash[..]))
	}

	/// Deletes older records from the database.
	async fn remove(&self, block_mappings: &[BlockHashMap]) -> Result<(), ClientError> {
		if block_mappings.is_empty() {
			return Ok(());
		}
		log::debug!(target: LOG_TARGET, "Removing block hashes: {block_mappings:?}");

		let mut db_tx = self.db_ctx.pool.begin().await?;

		for chunk in block_mappings.chunks(self.db_ctx.max_variable_number) {
			let placeholders = vec!["?"; chunk.len()].join(", ");
			let sql_tx =
				format!("DELETE FROM transaction_hashes WHERE block_hash in ({placeholders})");
			let sql_logs = format!("DELETE FROM logs WHERE block_hash in ({placeholders})");
			let sql_receipts = format!("DELETE FROM receipts WHERE block_hash in ({placeholders})");
			let sql_mappings = format!(
				"DELETE FROM eth_to_substrate_blocks WHERE substrate_block_hash in ({placeholders})"
			);

			let mut delete_tx_query = sqlx::query(&sql_tx);
			let mut delete_logs_query = sqlx::query(&sql_logs);
			let mut delete_receipts_query = sqlx::query(&sql_receipts);
			let mut delete_mappings_query = sqlx::query(&sql_mappings);

			for block_map in chunk {
				delete_tx_query = delete_tx_query.bind(block_map.substrate_hash.as_ref());
				delete_logs_query = delete_logs_query.bind(block_map.ethereum_hash.as_ref());
				delete_receipts_query =
					delete_receipts_query.bind(block_map.substrate_hash.as_ref());
				delete_mappings_query =
					delete_mappings_query.bind(block_map.substrate_hash.as_ref());
			}

			delete_tx_query.execute(&mut *db_tx).await?;
			delete_logs_query.execute(&mut *db_tx).await?;
			delete_receipts_query.execute(&mut *db_tx).await?;
			delete_mappings_query.execute(&mut *db_tx).await?;
		}

		db_tx.commit().await?;
		Ok(())
	}

	/// Delete the rows of every other block stored at the height of a finalized block.
	///
	/// A block at the height of a finalized block lost a fork to it. Call this for every finalized
	/// block, whether or not it is indexed: the finalized block's own rows are kept if it has any.
	/// Deleting siblings of a block that is not finalized could remove the canonical block instead,
	/// as a best block can be retracted. Blocks indexed before the `block_number` column existed
	/// have none and are kept.
	///
	/// Every statement writes, so the database transaction takes the write lock with its first
	/// statement and waits for a concurrent writer instead of failing on a stale read snapshot.
	pub async fn remove_forks_of_finalized(
		&self,
		block_number: SubstrateBlockNumber,
		block_hash: &H256,
	) -> Result<(), ClientError> {
		let number = block_number as i64;
		let hash = block_hash.as_ref();
		let mut db_tx = self.db_ctx.pool.begin().await?;
		query!(
			r#"
			DELETE FROM transaction_hashes WHERE block_hash IN (
				SELECT substrate_block_hash FROM eth_to_substrate_blocks
				WHERE block_number = $1 AND substrate_block_hash != $2
			)
			"#,
			number,
			hash,
		)
		.execute(&mut *db_tx)
		.await?;
		query!(
			r#"
			DELETE FROM logs WHERE block_hash IN (
				SELECT ethereum_block_hash FROM eth_to_substrate_blocks
				WHERE block_number = $1 AND substrate_block_hash != $2
			)
			"#,
			number,
			hash,
		)
		.execute(&mut *db_tx)
		.await?;
		query!(
			r#"
			DELETE FROM receipts WHERE block_hash IN (
				SELECT substrate_block_hash FROM eth_to_substrate_blocks
				WHERE block_number = $1 AND substrate_block_hash != $2
			)
			"#,
			number,
			hash,
		)
		.execute(&mut *db_tx)
		.await?;
		let removed = query!(
			r#"
			DELETE FROM eth_to_substrate_blocks
			WHERE block_number = $1 AND substrate_block_hash != $2
			"#,
			number,
			hash,
		)
		.execute(&mut *db_tx)
		.await?
		.rows_affected();
		db_tx.commit().await?;
		if removed > 0 {
			log::debug!(target: LOG_TARGET,
				"Removed {removed} blocks at the height of finalized block #{block_number} \
				 ({block_hash:?})");
		}
		Ok(())
	}

	/// Read a sync label entry.
	pub async fn get_sync_label(
		&self,
		label: impl SyncStateKey,
	) -> Result<Option<SyncCheckpoint>, ClientError> {
		let label_str = label.to_string();
		let row = query!(
			r#"
			SELECT block_number, block_hash
			FROM sync_state
			WHERE label = $1
			"#,
			label_str
		)
		.fetch_optional(&self.db_ctx.pool)
		.await?;

		match row {
			Some(row) => {
				let block_number: SubstrateBlockNumber =
					row.block_number.try_into().map_err(|_| {
						sqlx::Error::Decode(
							format!("block_number {} overflows u32", row.block_number).into(),
						)
					})?;
				Ok(Some(SyncCheckpoint {
					block_number,
					block_hash: row
						.block_hash
						.filter(|b| b.len() == 32)
						.map(|b| H256::from_slice(&b)),
				}))
			},
			None => Ok(None),
		}
	}

	/// Upsert a sync label entry.
	pub async fn set_sync_label(
		&self,
		label: impl SyncStateKey,
		checkpoint: SyncCheckpoint,
	) -> Result<(), ClientError> {
		let label_str = label.to_string();
		let block_number = checkpoint.block_number as i64;
		let block_hash = checkpoint.block_hash.map(|h| h.as_bytes().to_vec());
		query!(
			r#"
			INSERT OR REPLACE INTO sync_state (label, block_number, block_hash)
			VALUES ($1, $2, $3)
			"#,
			label_str,
			block_number,
			block_hash,
		)
		.execute(&self.db_ctx.pool)
		.await?;
		Ok(())
	}

	/// Delete a sync label entry.
	pub async fn delete_sync_label(&self, label: impl SyncStateKey) -> Result<(), ClientError> {
		let label_str = label.to_string();
		query!(
			r#"
			DELETE FROM sync_state WHERE label = $1
			"#,
			label_str,
		)
		.execute(&self.db_ctx.pool)
		.await?;
		Ok(())
	}

	/// Atomically update a sync label entry only if the new block number is strictly higher.
	///
	/// Inserts the row if it doesn't exist yet.
	pub async fn advance_sync_label(
		&self,
		label: SyncLabel,
		checkpoint: SyncCheckpoint,
	) -> Result<(), ClientError> {
		upsert_sync_label!(&self.db_ctx.pool, "<", label, checkpoint);
		Ok(())
	}

	/// Atomically update a sync label entry only if the new block number is lower.
	///
	/// Inserts the row if it doesn't exist yet.
	pub async fn recede_sync_label(
		&self,
		label: SyncLabel,
		checkpoint: SyncCheckpoint,
	) -> Result<(), ClientError> {
		upsert_sync_label!(&self.db_ctx.pool, ">", label, checkpoint);
		Ok(())
	}

	/// Look up the ethereum block hash for a previously processed block from the in-memory cache.
	pub async fn get_processed_eth_block_hash(
		&self,
		block_number: SubstrateBlockNumber,
		substrate_hash: H256,
	) -> Option<H256> {
		self.block_number_to_hashes
			.lock()
			.await
			.get(&block_number)
			.filter(|entry| entry.substrate_hash == substrate_hash)
			.map(|entry| entry.ethereum_hash)
	}

	/// Fetch receipts from the given block, using a pre-fetched ethereum block hash.
	pub async fn receipts_from_block(
		&self,
		block: &SubstrateBlock,
		ethereum_hash: H256,
	) -> Result<Vec<(TransactionSigned, ReceiptInfo)>, ClientError> {
		self.receipt_extractor
			.extract_from_block_with_eth_hash(block, ethereum_hash)
			.await
	}

	/// Fetch all receipts of the given block, in transaction order.
	///
	/// Served from the database when the block's receipts were stored at index time, rebuilt
	/// from the node otherwise.
	pub async fn block_receipts(
		&self,
		block: &SubstrateBlock,
	) -> Result<Vec<ReceiptInfo>, ClientError> {
		let block_hash = block.block_hash();
		match self.stored_block_receipts(&block_hash).await {
			Ok(Some(receipts)) => return Ok(receipts),
			Ok(None) => {},
			Err(err) => log::warn!(target: LOG_TARGET,
				"block_receipts: failed to read stored receipts of block {block_hash:?}, \
				 rebuilding them: {err:?}"),
		}
		let receipts = self.receipt_extractor.extract_from_block(block).await?;
		Ok(receipts.into_iter().map(|(_, receipt)| receipt).collect())
	}

	/// The receipts of the given Substrate block as stored at index time, in transaction order.
	///
	/// `None` if the block's receipts are not stored in [`RECEIPTS_VERSION`]: the block is
	/// unknown, or it was indexed before receipts were stored or in another format.
	///
	/// All reads run in one transaction, so a concurrent removal of the block is seen either
	/// completely or not at all.
	async fn stored_block_receipts(
		&self,
		substrate_hash: &H256,
	) -> Result<Option<Vec<ReceiptInfo>>, ClientError> {
		let substrate_hash = substrate_hash.as_ref();
		let mut db_tx = self.db_ctx.pool.begin().await?;

		let Some(ethereum_hash) = query_scalar!(
			r#"
			SELECT ethereum_block_hash
			FROM eth_to_substrate_blocks
			WHERE substrate_block_hash = $1 AND receipts_version = $2
			"#,
			substrate_hash,
			RECEIPTS_VERSION,
		)
		.fetch_optional(&mut *db_tx)
		.await?
		else {
			return Ok(None);
		};

		let stored_receipts = query_scalar!(
			r#"
			SELECT receipt
			FROM receipts
			WHERE block_hash = $1
			ORDER BY transaction_index
			"#,
			substrate_hash,
		)
		.fetch_all(&mut *db_tx)
		.await?;
		let mut logs = query_as!(
			LogRow,
			r#"
			SELECT block_hash, transaction_index, log_index, address, block_number,
				transaction_hash, topic_0, topic_1, topic_2, topic_3, data
			FROM logs
			WHERE block_hash = $1
			ORDER BY transaction_index, log_index
			"#,
			ethereum_hash,
		)
		.fetch_all(&mut *db_tx)
		.await?
		.into_iter()
		.map(Log::from)
		.peekable();
		db_tx.commit().await?;

		let receipts = stored_receipts
			.iter()
			.map(|receipt| {
				let mut receipt = decode_stored_receipt(receipt)?;
				while let Some(log) =
					logs.next_if(|log| log.transaction_index == receipt.transaction_index)
				{
					receipt.logs.push(log);
				}
				Ok(receipt)
			})
			.collect::<Result<Vec<_>, sqlx::Error>>()?;
		Ok(Some(receipts))
	}

	/// The signed transaction at `transaction_index` in the given block and its receipt, as
	/// stored at index time.
	///
	/// Both reads run in one transaction, so a concurrent removal of the block is seen either
	/// completely or not at all.
	async fn stored_transaction(
		&self,
		substrate_hash: &H256,
		transaction_index: usize,
	) -> Result<StoredTransaction, ClientError> {
		let substrate_hash = substrate_hash.as_ref();
		let transaction_index = transaction_index as i64;
		let mut db_tx = self.db_ctx.pool.begin().await?;

		let Some(row) = query!(
			r#"
			SELECT eth_to_substrate_blocks.ethereum_block_hash,
				receipts.receipt AS "receipt?",
				receipts.signed_tx AS "signed_tx?"
			FROM eth_to_substrate_blocks
			LEFT JOIN receipts
				ON receipts.block_hash = eth_to_substrate_blocks.substrate_block_hash
				AND receipts.transaction_index = $1
			WHERE eth_to_substrate_blocks.substrate_block_hash = $2
				AND eth_to_substrate_blocks.receipts_version = $3
			"#,
			transaction_index,
			substrate_hash,
			RECEIPTS_VERSION,
		)
		.fetch_optional(&mut *db_tx)
		.await?
		else {
			return Ok(StoredTransaction::NotStored);
		};
		let (Some(receipt), Some(signed_tx)) = (row.receipt, row.signed_tx) else {
			return Ok(StoredTransaction::Missing);
		};
		let mut receipt = decode_stored_receipt(&receipt)?;
		let signed_tx = decode_stored_signed_tx(&signed_tx)?;
		receipt.logs = query_as!(
			LogRow,
			r#"
			SELECT block_hash, transaction_index, log_index, address, block_number,
				transaction_hash, topic_0, topic_1, topic_2, topic_3, data
			FROM logs
			WHERE block_hash = $1 AND transaction_index = $2
			ORDER BY log_index
			"#,
			row.ethereum_block_hash,
			transaction_index,
		)
		.fetch_all(&mut *db_tx)
		.await?
		.into_iter()
		.map(Log::from)
		.collect();
		db_tx.commit().await?;
		Ok(StoredTransaction::Found(signed_tx, receipt))
	}

	/// Like [`Self::insert_block_receipts`] but writes only to the DB (no cache update).
	///
	/// Used for historic sync. The block must be finalized: the blocks stored at its height are
	/// removed, see [`Self::remove_forks_of_finalized`].
	pub async fn insert_block_receipts_past(
		&self,
		block: &SubstrateBlock,
		ethereum_hash: &H256,
	) -> Result<(), ClientError> {
		let receipts = self
			.receipt_extractor
			.extract_from_block_with_eth_hash(block, *ethereum_hash)
			.await?;
		self.insert_into_db(block, &receipts, ethereum_hash).await?;
		self.remove_forks_of_finalized(block.block_number(), &block.block_hash()).await
	}

	/// Insert pre-extracted receipts and update the block cache (with fork detection).
	///
	/// Fork detection only covers the blocks in the cache. For a finalized block, also call
	/// [`Self::remove_forks_of_finalized`].
	pub async fn insert_block_receipts(
		&self,
		block: &SubstrateBlock,
		receipts: &[(TransactionSigned, ReceiptInfo)],
		ethereum_hash: &H256,
	) -> Result<(), ClientError> {
		self.insert(block, receipts, ethereum_hash).await
	}

	/// Insert receipts into the provider, updating the in-memory block cache for fork detection.
	///
	/// Note: Can be merged into `insert_block_receipts` once <https://github.com/paritytech/subxt/issues/1883> is fixed and subxt let
	/// us create Mock `SubstrateBlock`
	async fn insert(
		&self,
		block: &impl BlockInfo,
		receipts: &[(TransactionSigned, ReceiptInfo)],
		ethereum_hash: &H256,
	) -> Result<(), ClientError> {
		let block_map = BlockHashMap::new(block.hash(), *ethereum_hash);
		self.prune_blocks(block.number(), &block_map).await?;
		self.insert_into_db(block, receipts, ethereum_hash).await?;
		Ok(())
	}

	/// Handle fork detection (always) and DB pruning (temporary mode only).
	async fn prune_blocks(
		&self,
		block_number: SubstrateBlockNumber,
		block_map: &BlockHashMap,
	) -> Result<(), ClientError> {
		let mut to_remove = Vec::new();
		let mut block_number_to_hash = self.block_number_to_hashes.lock().await;

		// Fork? - If inserting the same block number with a different hash, remove the old ones.
		match block_number_to_hash.insert(block_number, block_map.clone()) {
			Some(old_block_map) if &old_block_map != block_map => {
				to_remove.push(old_block_map);

				// Now loop through the blocks that were building on top of the old fork and remove
				// them.
				let mut next_block_number = block_number.saturating_add(1);
				while let Some(old_block_map) = block_number_to_hash.remove(&next_block_number) {
					to_remove.push(old_block_map);
					next_block_number = next_block_number.saturating_add(1);
				}
			},
			_ => {},
		}

		if let Some(keep_latest_n_blocks) = self.keep_latest_n_blocks {
			// If we have more blocks than we should keep, remove the oldest ones by count
			// (not by block number range, to handle gaps correctly)
			while block_number_to_hash.len() > keep_latest_n_blocks {
				// Remove the block with the smallest number (first in BTreeMap)
				if let Some((_, block_map)) = block_number_to_hash.pop_first() {
					to_remove.push(block_map);
				}
			}
		} else {
			// Evict oldest entries to prevent unbounded growth.
			// Forks deeper than MAX_CACHED_BLOCKS(256) are unlikely.
			while block_number_to_hash.len() > MAX_CACHED_BLOCKS {
				block_number_to_hash.pop_first();
			}
		}

		// Release the lock.
		drop(block_number_to_hash);

		if !to_remove.is_empty() {
			log::trace!(target: LOG_TARGET, "Pruning old blocks: {to_remove:?}");
			self.remove(&to_remove).await?;
		}

		Ok(())
	}

	/// Insert receipts into the database without updating the in-memory block cache.
	async fn insert_into_db(
		&self,
		block: &impl BlockInfo,
		receipts: &[(TransactionSigned, ReceiptInfo)],
		ethereum_hash: &H256,
	) -> Result<(), ClientError> {
		let block_number = block.number() as i64;
		let substrate_block_hash = block.hash();
		let substrate_hash_ref = substrate_block_hash.as_ref();
		let ethereum_hash_ref = ethereum_hash.as_ref();

		log::trace!(target: LOG_TARGET, "Inserting receipts for block #{block_number} ethereum: {ethereum_hash:?} substrate: {substrate_block_hash:?}");

		// Check if mapping already exists (eg. added when processing best block and we are now
		// processing finalized block)
		let result = sqlx::query!(
			r#"SELECT EXISTS(SELECT 1 FROM eth_to_substrate_blocks WHERE substrate_block_hash = $1) AS "exists!:bool""#, substrate_hash_ref
		)
		.fetch_one(&self.db_ctx.pool)
		.await?;

		// Assuming that if no mapping exists then no relevant entries in transaction_hashes, logs
		// and receipts exist. A block indexed before the `receipts` table existed is not
		// backfilled here; its receipts are rebuilt from the node on request.
		if result.exists {
			log::trace!(target: LOG_TARGET,
				"Skipping receipt insert for block #{block_number} ({substrate_block_hash:?}): \
				 mapping already exists. ETH hash: {ethereum_hash:?}, receipts count: {count}",
				count = receipts.len(),
			);
			return Ok(());
		}

		let mut db_tx = self.db_ctx.pool.begin().await?;

		for chunk in receipts.chunks(self.db_ctx.tx_insert_chunk_size) {
			let mut query_builder = QueryBuilder::<Sqlite>::new(
				"INSERT OR REPLACE INTO transaction_hashes (transaction_hash, block_hash, transaction_index) ",
			);
			query_builder.push_values(chunk, |mut row, (_, receipt)| {
				row.push_bind(receipt.transaction_hash.as_ref() as &[u8])
					.push_bind(substrate_hash_ref)
					.push_bind(receipt.transaction_index.as_u32() as i32);
			});
			query_builder.build().execute(&mut *db_tx).await?;
		}

		let all_logs: Vec<(i32, &[u8], &Log)> = receipts
			.iter()
			.flat_map(|(_, receipt)| {
				let tx_index = receipt.transaction_index.as_u32() as i32;
				let tx_hash: &[u8] = receipt.transaction_hash.as_ref();
				receipt.logs.iter().map(move |log| (tx_index, tx_hash, log))
			})
			.collect();

		for chunk in all_logs.chunks(self.db_ctx.log_insert_chunk_size) {
			let mut query_builder = QueryBuilder::<Sqlite>::new(
				"INSERT OR REPLACE INTO logs(block_hash, transaction_index, log_index, address, block_number, transaction_hash, topic_0, topic_1, topic_2, topic_3, data) ",
			);
			query_builder.push_values(chunk, |mut row, (tx_index, tx_hash, log)| {
				row.push_bind(ethereum_hash_ref)
					.push_bind(*tx_index)
					.push_bind(log.log_index.as_u32() as i32)
					.push_bind(log.address.as_ref() as &[u8])
					.push_bind(block_number)
					.push_bind(*tx_hash)
					.push_bind(log.topics.first().map(|v| &v[..]))
					.push_bind(log.topics.get(1).map(|v| &v[..]))
					.push_bind(log.topics.get(2).map(|v| &v[..]))
					.push_bind(log.topics.get(3).map(|v| &v[..]))
					.push_bind(&log.data.0[..]);
			});
			query_builder.build().execute(&mut *db_tx).await?;
		}

		// The logs are already in the `logs` table, so the stored receipts leave them out.
		let stored_receipts = receipts
			.iter()
			.map(|(signed_tx, receipt)| {
				let tx_index = receipt.transaction_index.as_u32() as i32;
				Ok((tx_index, encode_stored_receipt(receipt)?, signed_tx.signed_payload()))
			})
			.collect::<Result<Vec<_>, sqlx::Error>>()?;

		for chunk in stored_receipts.chunks(self.db_ctx.receipt_insert_chunk_size) {
			let mut query_builder = QueryBuilder::<Sqlite>::new(concat!(
				"INSERT OR REPLACE INTO receipts ",
				"(block_hash, transaction_index, receipt, signed_tx) ",
			));
			query_builder.push_values(chunk, |mut row, (tx_index, receipt, signed_tx)| {
				row.push_bind(substrate_hash_ref)
					.push_bind(*tx_index)
					.push_bind(&receipt[..])
					.push_bind(&signed_tx[..]);
			});
			query_builder.build().execute(&mut *db_tx).await?;
		}

		let block_map = BlockHashMap::new(substrate_block_hash, *ethereum_hash);
		insert_block_mapping(&mut *db_tx, block_number, &block_map).await?;

		db_tx.commit().await?;
		log::trace!(target: LOG_TARGET, "Inserted {} receipts for block #{block_number} ethereum: {ethereum_hash:?} substrate: {substrate_block_hash:?}", receipts.len());

		Ok(())
	}

	/// Get logs that match the given filter.
	///
	/// `resolve_block_number` converts a [`BlockNumberOrTag`] to a concrete block number.
	pub async fn logs<Fut>(
		&self,
		filter: Option<Filter>,
		resolve_block_number: impl Fn(BlockNumberOrTag) -> Fut,
	) -> anyhow::Result<Vec<Log>>
	where
		Fut: Future<Output = anyhow::Result<U256>>,
	{
		let mut qb = QueryBuilder::<Sqlite>::new("SELECT logs.* FROM logs WHERE 1=1");
		let filter = filter.unwrap_or_default();

		match filter.block_option {
			FilterBlockOption::AtBlock { block_hash } => {
				if self.get_substrate_hash(&block_hash).await.is_none() {
					anyhow::bail!(FilterError::UnknownBlock);
				}
				qb.push(" AND block_hash = ").push_bind(block_hash.as_bytes().to_vec());
			},
			FilterBlockOption::Range { from_block, to_block } => {
				if matches!(from_block, BlockNumberOrTag::Pending) ||
					matches!(to_block, BlockNumberOrTag::Pending)
				{
					anyhow::bail!(FilterError::PendingLogsUnsupported);
				}

				let from_block = resolve_block_number(from_block).await?;
				let to_block = resolve_block_number(to_block).await?;

				// Read the ceiling after resolving tags so advancing heads do not cause false
				// future-block errors.
				let latest_block = U256::from(self.block_provider.latest_block_number().await);

				if from_block > to_block {
					anyhow::bail!(FilterError::InvalidBlockRange);
				}
				if to_block > latest_block {
					anyhow::bail!(FilterError::BlockRangeFuture);
				}

				qb.push(" AND block_number BETWEEN ")
					.push_bind(from_block.as_u64() as i64)
					.push(" AND ")
					.push_bind(to_block.as_u64() as i64);
			},
		}

		if !filter.addresses.is_empty() {
			qb.push(" AND address IN (");
			let mut separated = qb.separated(", ");
			for address in filter.addresses {
				separated.push_bind(address.as_bytes().to_vec());
			}
			separated.push_unseparated(")");
		}

		for (i, topic) in filter.topics.into_iter().enumerate() {
			if topic.is_empty() {
				// Geth requires the log to have a topic at every filter position, even a
				// wildcard one.
				qb.push(format_args!(" AND topic_{i} IS NOT NULL"));
				continue;
			}

			qb.push(format_args!(" AND topic_{i} IN ("));
			let mut separated = qb.separated(", ");
			for hash in topic {
				separated.push_bind(hash.as_bytes().to_vec());
			}
			separated.push_unseparated(")");
		}

		qb.push(" ORDER BY block_number, log_index LIMIT ")
			.push_bind(MAX_LOG_RESULTS as i64);

		let logs = qb.build().try_map(parse_log_row).fetch_all(&self.db_ctx.pool).await?;

		if logs.len() == MAX_LOG_RESULTS {
			log::warn!(
				target: LOG_TARGET,
				"Log query hit limit of {MAX_LOG_RESULTS}; results may be truncated",
			);
		}

		Ok(logs)
	}

	/// Fetch all logs for a given block from the database.
	pub async fn logs_by_block_number(
		&self,
		block_number: SubstrateBlockNumber,
		ethereum_hash: H256,
	) -> Result<Vec<Log>, ClientError> {
		let mut query_builder =
			QueryBuilder::<Sqlite>::new("SELECT logs.* FROM logs WHERE block_number = ");
		query_builder
			.push_bind(block_number as i64)
			.push(" AND block_hash = ")
			.push_bind(ethereum_hash.as_bytes().to_vec())
			.push(" ORDER BY log_index LIMIT ")
			.push_bind(MAX_LOG_RESULTS as i64);

		let logs = query_builder
			.build()
			.try_map(parse_log_row)
			.fetch_all(&self.db_ctx.pool)
			.await?;

		if logs.len() == MAX_LOG_RESULTS {
			log::warn!(
				target: LOG_TARGET,
				"Log query for block {block_number} hit limit of {MAX_LOG_RESULTS}; results may be truncated",
			);
		}

		Ok(logs)
	}

	/// Get the number of receipts per block.
	pub async fn receipts_count_per_block(&self, block_hash: &H256) -> Option<usize> {
		let block_hash = block_hash.as_ref();
		let row = query!(
			r#"
            SELECT COUNT(*) as count
            FROM transaction_hashes
            WHERE block_hash = $1
            "#,
			block_hash
		)
		.fetch_one(&self.db_ctx.pool)
		.await
		.ok()?;

		let count = row.count as usize;
		Some(count)
	}

	/// Return all transaction hashes for the given block hash.
	pub async fn block_transaction_hashes(
		&self,
		block_hash: &H256,
	) -> Option<HashMap<usize, H256>> {
		let block_hash = block_hash.as_ref();
		let rows = query!(
			r#"
		      SELECT transaction_index, transaction_hash
		      FROM transaction_hashes
		      WHERE block_hash = $1
		      "#,
			block_hash
		)
		.map(|row| {
			let transaction_index = row.transaction_index as usize;
			let transaction_hash = H256::from_slice(&row.transaction_hash);
			(transaction_index, transaction_hash)
		})
		.fetch_all(&self.db_ctx.pool)
		.await
		.ok()?;

		Some(rows.into_iter().collect())
	}

	/// Get the receipt for the given block hash and transaction index.
	///
	/// Served from the database when the block's receipts were stored at index time, rebuilt
	/// from the node otherwise.
	pub async fn receipt_by_block_hash_and_index(
		&self,
		block_hash: &H256,
		transaction_index: usize,
	) -> Option<ReceiptInfo> {
		let (_, receipt) =
			self.transaction_by_block_hash_and_index(block_hash, transaction_index).await?;
		Some(receipt)
	}

	/// Get the receipt for the given transaction hash.
	///
	/// Served from the database when the block's receipts were stored at index time, rebuilt
	/// from the node otherwise.
	pub async fn receipt_by_hash(&self, transaction_hash: &H256) -> Option<ReceiptInfo> {
		let (block_hash, transaction_index) = self.find_transaction(transaction_hash).await?;
		self.receipt_by_block_hash_and_index(&block_hash, transaction_index).await
	}

	/// Get the signed transaction and the receipt for the given transaction hash.
	///
	/// Served from the database when the block's receipts were stored at index time, rebuilt
	/// from the node otherwise.
	pub async fn transaction_by_hash(
		&self,
		transaction_hash: &H256,
	) -> Option<(TransactionSigned, ReceiptInfo)> {
		let (block_hash, transaction_index) = self.find_transaction(transaction_hash).await?;
		self.transaction_by_block_hash_and_index(&block_hash, transaction_index).await
	}

	/// Get the signed transaction and the receipt for the given block hash and transaction
	/// index.
	///
	/// Served from the database when the block's receipts were stored at index time, rebuilt
	/// from the node otherwise.
	pub async fn transaction_by_block_hash_and_index(
		&self,
		block_hash: &H256,
		transaction_index: usize,
	) -> Option<(TransactionSigned, ReceiptInfo)> {
		match self.stored_transaction(block_hash, transaction_index).await {
			Ok(StoredTransaction::Found(signed_tx, receipt)) => return Some((signed_tx, receipt)),
			Ok(StoredTransaction::Missing) => return None,
			Ok(StoredTransaction::NotStored) => {},
			Err(err) => log::warn!(target: LOG_TARGET,
				"transaction_by_block_hash_and_index: failed to read stored transaction at \
				 index {transaction_index} in block {block_hash:?}, rebuilding it: {err:?}"),
		}

		let block = match self.block_provider.block_by_hash(block_hash).await {
			Ok(Some(block)) => block,
			Ok(None) => {
				log::trace!(target: LOG_TARGET,
					"transaction_by_block_hash_and_index: block {block_hash:?} not available \
					 from node (pruned?)");
				return None;
			},
			Err(err) => {
				log::trace!(target: LOG_TARGET,
					"transaction_by_block_hash_and_index: failed to fetch block {block_hash:?}: \
					 {err:?}");
				return None;
			},
		};
		self.receipt_extractor
			.extract_from_transaction(&block, transaction_index)
			.await
			.inspect_err(|err| {
				log::trace!(target: LOG_TARGET,
					"transaction_by_block_hash_and_index: extraction failed for tx index \
					 {transaction_index} in block {block_hash:?}: {err:?}");
			})
			.ok()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		ReceiptInfo,
		test::{MockBlockInfo, MockBlockInfoProvider},
	};
	use pallet_revive::evm::TransactionSigned;
	use pretty_assertions::assert_eq;
	use sp_core::{H160, H256};
	use sp_crypto_hashing::keccak_256;
	use sqlx::SqlitePool;

	async fn count(pool: &SqlitePool, table: &str, block_hash: Option<H256>) -> usize {
		let count: i64 = match block_hash {
			None => {
				sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
					.fetch_one(pool)
					.await
			},
			Some(hash) => {
				sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE block_hash = ?"))
					.bind(hash.as_ref())
					.fetch_one(pool)
					.await
			},
		}
		.unwrap();

		count as _
	}

	fn mock_provider() -> ReceiptProvider<MockBlockInfoProvider> {
		ReceiptProvider {
			db_ctx: DbContext::new(
				SqlitePool::connect_lazy("sqlite::memory:").unwrap(),
				DbContext::DEFAULT_MAX_VARIABLE_NUMBER,
			),
			block_provider: MockBlockInfoProvider::default(),
			receipt_extractor: ReceiptExtractor::new_mock(),
			keep_latest_n_blocks: None,
			block_number_to_hashes: Default::default(),
		}
	}

	/// Test resolver that handles Latest → `latest` and Earliest → 0.
	fn mock_resolve_block_number_with_latest(
		latest: u64,
	) -> impl Fn(BlockNumberOrTag) -> std::future::Ready<anyhow::Result<U256>> {
		move |block: BlockNumberOrTag| {
			std::future::ready(Ok(match block {
				BlockNumberOrTag::Number(v) => U256::from(v),
				BlockNumberOrTag::Earliest => U256::zero(),
				// The mock only tracks `latest`, so the remaining tags resolve to it.
				_ => U256::from(latest),
			}))
		}
	}

	impl ReceiptProvider<MockBlockInfoProvider> {
		fn with_db_ctx(mut self, db_ctx: DbContext) -> Self {
			self.db_ctx = db_ctx;
			self
		}

		fn with_extractor(mut self, extractor: ReceiptExtractor) -> Self {
			self.receipt_extractor = extractor;
			self
		}

		fn with_keep_latest(mut self, n: Option<usize>) -> Self {
			self.keep_latest_n_blocks = n;
			self
		}

		/// How often a lookup asked the node for a block to rebuild a receipt from.
		fn node_calls(&self) -> usize {
			self.block_provider
				.block_by_hash_calls
				.load(std::sync::atomic::Ordering::Relaxed)
		}
	}

	async fn setup_sqlite_provider(pool: SqlitePool) -> ReceiptProvider<MockBlockInfoProvider> {
		mock_provider()
			.with_db_ctx(DbContext::new(pool, DbContext::DEFAULT_MAX_VARIABLE_NUMBER))
			.with_keep_latest(Some(10))
	}

	/// Preserve empty payloads across inserts and reads of legacy rows containing SQL NULL.
	#[sqlx::test]
	async fn empty_log_data_is_stored_as_bytes_and_legacy_null_reads_as_empty(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		// Arrange
		let provider = setup_sqlite_provider(pool).await;
		let block = MockBlockInfo { hash: H256::repeat_byte(1), number: 1 };
		let ethereum_hash = H256::repeat_byte(2);
		let log = Log {
			block_hash: ethereum_hash,
			block_number: block.number.into(),
			..Default::default()
		};
		let receipts = vec![(
			TransactionSigned::default(),
			ReceiptInfo { logs: vec![log.clone()], ..Default::default() },
		)];

		// Act
		provider.insert(&block, &receipts, &ethereum_hash).await?;
		let stored_data = sqlx::query_scalar::<_, Option<Vec<u8>>>("SELECT data FROM logs")
			.fetch_one(&provider.db_ctx.pool)
			.await?;
		sqlx::query("UPDATE logs SET data = NULL")
			.execute(&provider.db_ctx.pool)
			.await?;
		let logs = provider
			.logs(
				Some(Filter::new().at_block_hash(ethereum_hash)),
				mock_resolve_block_number_with_latest(block.number),
			)
			.await?;

		// Assert
		assert_eq!(stored_data, Some(Vec::new()));
		assert_eq!(logs, vec![log]);
		assert_eq!(serde_json::to_value(&logs)?[0]["data"], "0x");
		Ok(())
	}

	#[sqlx::test]
	async fn test_insert_remove(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block = MockBlockInfo { hash: H256::default(), number: 0 };
		let receipts = vec![(
			TransactionSigned::default(),
			ReceiptInfo {
				logs: vec![Log { block_hash: block.hash, ..Default::default() }],
				..Default::default()
			},
		)];
		let ethereum_hash = H256::from([1_u8; 32]);
		let block_map = BlockHashMap::new(block.hash(), ethereum_hash);

		provider.insert(&block, &receipts, &ethereum_hash).await?;
		let row = provider.find_transaction(&receipts[0].1.transaction_hash).await;
		assert_eq!(row, Some((block.hash, 0)));
		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", Some(block.hash())).await, 1);
		assert_eq!(count(&provider.db_ctx.pool, "logs", Some(ethereum_hash)).await, 1);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", Some(block.hash())).await, 1);

		provider.remove(&[block_map]).await?;
		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", Some(block.hash())).await, 0);
		assert_eq!(count(&provider.db_ctx.pool, "logs", Some(ethereum_hash)).await, 0);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", Some(block.hash())).await, 0);
		assert_eq!(provider.stored_block_receipts(&block.hash).await?, None);
		Ok(())
	}

	#[sqlx::test]
	async fn test_prune(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let n = provider.keep_latest_n_blocks.unwrap();

		for i in 0..2 * n {
			let block = MockBlockInfo { hash: H256::from([i as u8; 32]), number: i as _ };
			let transaction_hash = H256::from([i as u8; 32]);
			let receipts = vec![(
				TransactionSigned::default(),
				ReceiptInfo {
					transaction_hash,
					logs: vec![Log {
						block_hash: block.hash,
						transaction_hash,
						..Default::default()
					}],
					..Default::default()
				},
			)];
			let ethereum_hash = H256::from([(i + 1) as u8; 32]);
			provider.insert(&block, &receipts, &ethereum_hash).await?;
		}
		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", None).await, n);
		assert_eq!(count(&provider.db_ctx.pool, "logs", None).await, n);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", None).await, n);
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, n);
		assert_eq!(provider.block_number_to_hashes.lock().await.len(), n);

		return Ok(());
	}

	#[sqlx::test]
	async fn test_fork(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;

		let build_block = |seed, number| {
			let block = MockBlockInfo { hash: H256::from([seed; 32]), number };
			let transaction_hash = H256::from([seed; 32]);
			let receipts = vec![(
				TransactionSigned::default(),
				ReceiptInfo {
					transaction_hash,
					logs: vec![Log {
						block_hash: block.hash,
						transaction_hash,
						..Default::default()
					}],
					..Default::default()
				},
			)];
			let ethereum_hash = H256::from([seed + 1; 32]);

			(block, receipts, ethereum_hash)
		};

		// Build 4 blocks on consecutive heights: 0,1,2,3.
		let (block0, receipts, ethereum_hash_0) = build_block(0, 0);
		provider.insert(&block0, &receipts, &ethereum_hash_0).await?;
		let (block1, receipts, ethereum_hash_1) = build_block(1, 1);
		provider.insert(&block1, &receipts, &ethereum_hash_1).await?;
		let (block2, receipts, ethereum_hash_2) = build_block(2, 2);
		provider.insert(&block2, &receipts, &ethereum_hash_2).await?;
		let (block3, receipts, ethereum_hash_3) = build_block(3, 3);
		provider.insert(&block3, &receipts, &ethereum_hash_3).await?;

		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", None).await, 4);
		assert_eq!(count(&provider.db_ctx.pool, "logs", None).await, 4);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", None).await, 4);
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 4);
		assert_eq!(
			provider.block_number_to_hashes.lock().await.clone(),
			[
				(0, BlockHashMap::new(block0.hash, ethereum_hash_0)),
				(1, BlockHashMap::new(block1.hash, ethereum_hash_1)),
				(2, BlockHashMap::new(block2.hash, ethereum_hash_2)),
				(3, BlockHashMap::new(block3.hash, ethereum_hash_3))
			]
			.into(),
		);

		// Now build another block on height 1.
		let (fork_block, receipts, ethereum_hash_fork) = build_block(4, 1);
		provider.insert(&fork_block, &receipts, &ethereum_hash_fork).await?;

		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", None).await, 2);
		assert_eq!(count(&provider.db_ctx.pool, "logs", None).await, 2);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", None).await, 2);
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 2);
		// The receipts of the replaced blocks are removed with them.
		for removed in [&block1, &block2, &block3] {
			assert_eq!(count(&provider.db_ctx.pool, "receipts", Some(removed.hash)).await, 0);
		}
		assert_eq!(count(&provider.db_ctx.pool, "receipts", Some(block0.hash)).await, 1);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", Some(fork_block.hash)).await, 1);

		assert_eq!(
			provider.block_number_to_hashes.lock().await.clone(),
			[
				(0, BlockHashMap::new(block0.hash, ethereum_hash_0)),
				(1, BlockHashMap::new(fork_block.hash, ethereum_hash_fork))
			]
			.into(),
		);

		return Ok(());
	}

	/// The rows the database holds for a block: its transaction hashes, logs, receipts and
	/// mappings, in this order.
	async fn block_rows(
		provider: &ReceiptProvider<MockBlockInfoProvider>,
		block: &MockBlockInfo,
		ethereum_hash: H256,
	) -> [usize; 4] {
		let pool = &provider.db_ctx.pool;
		[
			count(pool, "transaction_hashes", Some(block.hash)).await,
			count(pool, "logs", Some(ethereum_hash)).await,
			count(pool, "receipts", Some(block.hash)).await,
			provider.get_ethereum_hash(&block.hash).await.into_iter().count(),
		]
	}

	/// Two blocks at height 1 contain the same transaction. After a restart, with the in-memory
	/// map cleared, the second one is indexed and finalized as the finalized-block subscription
	/// does. The first one's rows are removed: the transaction resolves to the second block's
	/// receipt, and the first block's receipt is no longer served.
	#[sqlx::test]
	async fn test_reorg_same_transaction_hash(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block_a = MockBlockInfo { hash: H256::repeat_byte(1), number: 1 };
		let ethereum_hash_a = H256::repeat_byte(2);
		let receipts_a = indexed_receipts(&block_a, ethereum_hash_a, &[1]);
		let block_b = MockBlockInfo { hash: H256::repeat_byte(3), number: 1 };
		let ethereum_hash_b = H256::repeat_byte(4);
		let receipts_b = indexed_receipts(&block_b, ethereum_hash_b, &[1]);
		let tx_hash = receipts_a[0].1.transaction_hash;
		assert_eq!(receipts_b[0].1.transaction_hash, tx_hash);

		provider.insert(&block_a, &receipts_a, &ethereum_hash_a).await?;
		assert_eq!(provider.find_transaction(&tx_hash).await, Some((block_a.hash, 0)));
		provider.block_number_to_hashes.lock().await.clear();
		provider.insert(&block_b, &receipts_b, &ethereum_hash_b).await?;
		provider.remove_forks_of_finalized(block_b.number, &block_b.hash).await?;

		assert_eq!(block_rows(&provider, &block_a, ethereum_hash_a).await, [0; 4]);
		assert_eq!(block_rows(&provider, &block_b, ethereum_hash_b).await, [1; 4]);
		assert_eq!(provider.find_transaction(&tx_hash).await, Some((block_b.hash, 0)));
		assert_eq!(provider.receipt_by_hash(&tx_hash).await, Some(receipts_b[0].1.clone()));
		assert_eq!(provider.node_calls(), 0);
		assert_eq!(provider.receipt_by_block_hash_and_index(&block_a.hash, 0).await, None);
		assert_eq!(provider.node_calls(), 1);
		Ok(())
	}

	/// After a restart, with the in-memory map cleared, a finalized block at the height of another
	/// one and without the other's transaction removes the other block's rows: the transaction is
	/// unknown instead of served with the replaced block's receipt.
	#[sqlx::test]
	async fn reorg_to_a_block_without_the_transaction_forgets_it(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block_a = MockBlockInfo { hash: H256::repeat_byte(1), number: 1 };
		let ethereum_hash_a = H256::repeat_byte(2);
		let receipts_a = indexed_receipts(&block_a, ethereum_hash_a, &[1]);
		let block_b = MockBlockInfo { hash: H256::repeat_byte(3), number: 1 };
		let ethereum_hash_b = H256::repeat_byte(4);
		let tx_hash = receipts_a[0].1.transaction_hash;

		provider.insert(&block_a, &receipts_a, &ethereum_hash_a).await?;
		assert_eq!(provider.receipt_by_hash(&tx_hash).await, Some(receipts_a[0].1.clone()));
		provider.block_number_to_hashes.lock().await.clear();
		provider.insert(&block_b, &[], &ethereum_hash_b).await?;
		provider.remove_forks_of_finalized(block_b.number, &block_b.hash).await?;

		assert_eq!(block_rows(&provider, &block_a, ethereum_hash_a).await, [0; 4]);
		assert_eq!(block_rows(&provider, &block_b, ethereum_hash_b).await, [0, 0, 0, 1]);
		assert_eq!(provider.find_transaction(&tx_hash).await, None);
		assert_eq!(provider.receipt_by_hash(&tx_hash).await, None);
		assert_eq!(provider.transaction_by_hash(&tx_hash).await, None);
		assert_eq!(provider.node_calls(), 0);
		Ok(())
	}

	/// A finalized block indexed without updating the in-memory map, as historic sync does through
	/// [`ReceiptProvider::insert_block_receipts_past`], removes the rows of another block at its
	/// height. Blocks at other heights keep theirs.
	#[sqlx::test]
	async fn finalized_block_from_historic_sync_removes_a_block_at_its_height(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block_a = MockBlockInfo { hash: H256::repeat_byte(1), number: 1 };
		let ethereum_hash_a = H256::repeat_byte(2);
		let receipts_a = indexed_receipts(&block_a, ethereum_hash_a, &[1]);
		let block_b = MockBlockInfo { hash: H256::repeat_byte(3), number: 1 };
		let ethereum_hash_b = H256::repeat_byte(4);
		let receipts_b = indexed_receipts(&block_b, ethereum_hash_b, &[1]);
		let other_height = MockBlockInfo { hash: H256::repeat_byte(5), number: 2 };
		let ethereum_hash_other_height = H256::repeat_byte(6);
		let receipts_other_height = make_receipts(100, 1, 1);
		let tx_hash = receipts_a[0].1.transaction_hash;

		provider.insert(&block_a, &receipts_a, &ethereum_hash_a).await?;
		provider
			.insert(&other_height, &receipts_other_height, &ethereum_hash_other_height)
			.await?;
		provider.insert_into_db(&block_b, &receipts_b, &ethereum_hash_b).await?;
		provider.remove_forks_of_finalized(block_b.number, &block_b.hash).await?;

		assert_eq!(block_rows(&provider, &block_a, ethereum_hash_a).await, [0; 4]);
		assert_eq!(block_rows(&provider, &block_b, ethereum_hash_b).await, [1; 4]);
		assert_eq!(block_rows(&provider, &other_height, ethereum_hash_other_height).await, [1; 4]);
		assert_eq!(provider.receipt_by_hash(&tx_hash).await, Some(receipts_b[0].1.clone()));
		assert_eq!(provider.node_calls(), 0);
		assert_eq!(provider.receipt_by_block_hash_and_index(&block_a.hash, 0).await, None);
		assert_eq!(provider.node_calls(), 1);
		Ok(())
	}

	/// A best block arriving after the finalized block at its height was stored by historic
	/// sync, so not in the in-memory map, keeps the finalized block's rows: only finalized blocks
	/// remove other blocks at their height.
	#[sqlx::test]
	async fn best_block_keeps_a_block_stored_at_its_height(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let finalized = MockBlockInfo { hash: H256::repeat_byte(1), number: 1 };
		let ethereum_hash_finalized = H256::repeat_byte(2);
		let receipts_finalized = indexed_receipts(&finalized, ethereum_hash_finalized, &[1]);
		let best = MockBlockInfo { hash: H256::repeat_byte(3), number: 1 };
		let ethereum_hash_best = H256::repeat_byte(4);
		let receipts_best = make_receipts(100, 1, 1);
		let tx_hash = receipts_finalized[0].1.transaction_hash;

		provider
			.insert_into_db(&finalized, &receipts_finalized, &ethereum_hash_finalized)
			.await?;
		provider.remove_forks_of_finalized(finalized.number, &finalized.hash).await?;
		provider.insert(&best, &receipts_best, &ethereum_hash_best).await?;

		assert_eq!(block_rows(&provider, &finalized, ethereum_hash_finalized).await, [1; 4]);
		assert_eq!(block_rows(&provider, &best, ethereum_hash_best).await, [1; 4]);
		assert_eq!(provider.find_transaction(&tx_hash).await, Some((finalized.hash, 0)));
		assert_eq!(provider.receipt_by_hash(&tx_hash).await, Some(receipts_finalized[0].1.clone()));
		Ok(())
	}

	/// A block indexed before the `block_number` column existed has none, and finalizing a block
	/// does not remove it.
	#[sqlx::test]
	async fn block_without_a_block_number_survives_finalization(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let legacy_hash = H256::repeat_byte(1);
		let legacy_ethereum_hash = H256::repeat_byte(2);
		let legacy_tx_hash = H256::repeat_byte(3);
		let finalized = MockBlockInfo { hash: H256::repeat_byte(4), number: 1 };
		let ethereum_hash_finalized = H256::repeat_byte(5);
		let receipts_finalized = indexed_receipts(&finalized, ethereum_hash_finalized, &[1]);
		sqlx::query(
			"INSERT INTO eth_to_substrate_blocks (ethereum_block_hash, substrate_block_hash) \
			 VALUES (?, ?)",
		)
		.bind(legacy_ethereum_hash.as_ref())
		.bind(legacy_hash.as_ref())
		.execute(&provider.db_ctx.pool)
		.await?;
		sqlx::query(
			"INSERT INTO transaction_hashes (transaction_hash, transaction_index, block_hash) \
			 VALUES (?, 0, ?)",
		)
		.bind(legacy_tx_hash.as_ref())
		.bind(legacy_hash.as_ref())
		.execute(&provider.db_ctx.pool)
		.await?;

		provider
			.insert(&finalized, &receipts_finalized, &ethereum_hash_finalized)
			.await?;
		provider.remove_forks_of_finalized(finalized.number, &finalized.hash).await?;

		assert_eq!(provider.get_ethereum_hash(&legacy_hash).await, Some(legacy_ethereum_hash));
		assert_eq!(provider.find_transaction(&legacy_tx_hash).await, Some((legacy_hash, 0)));
		assert_eq!(block_rows(&provider, &finalized, ethereum_hash_finalized).await, [1; 4]);
		Ok(())
	}

	/// A finalized block that has no rows, as when indexing it failed, removes the rows of another
	/// block at its height.
	#[sqlx::test]
	async fn finalized_block_without_rows_removes_a_block_at_its_height(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block_a = MockBlockInfo { hash: H256::repeat_byte(1), number: 1 };
		let ethereum_hash_a = H256::repeat_byte(2);
		let receipts_a = indexed_receipts(&block_a, ethereum_hash_a, &[1]);
		let finalized = MockBlockInfo { hash: H256::repeat_byte(3), number: 1 };
		let ethereum_hash_finalized = H256::repeat_byte(4);
		let tx_hash = receipts_a[0].1.transaction_hash;

		provider.insert(&block_a, &receipts_a, &ethereum_hash_a).await?;
		provider.remove_forks_of_finalized(finalized.number, &finalized.hash).await?;

		assert_eq!(block_rows(&provider, &block_a, ethereum_hash_a).await, [0; 4]);
		assert_eq!(block_rows(&provider, &finalized, ethereum_hash_finalized).await, [0; 4]);
		assert_eq!(provider.find_transaction(&tx_hash).await, None);
		assert_eq!(provider.receipt_by_hash(&tx_hash).await, None);
		Ok(())
	}

	/// Run `operation` while another connection holds the write lock and commits a change after
	/// a delay.
	///
	/// In WAL mode, a database transaction whose first statement reads takes a snapshot; if the
	/// other connection commits before its first write, the write fails with
	/// `SQLITE_BUSY_SNAPSHOT` instead of waiting for the busy timeout.
	async fn while_another_connection_writes(
		pool: &SqlitePool,
		operation: impl Future<Output = Result<(), ClientError>>,
	) -> anyhow::Result<()> {
		let mut writer = pool.acquire().await?;
		sqlx::query("BEGIN IMMEDIATE").execute(&mut *writer).await?;
		sqlx::query(
			"INSERT OR REPLACE INTO sync_state (label, block_number) VALUES ('other-writer', 0)",
		)
		.execute(&mut *writer)
		.await?;
		let commit = async {
			tokio::time::sleep(std::time::Duration::from_millis(500)).await;
			sqlx::query("COMMIT").execute(&mut *writer).await
		};
		let (committed, operated) = tokio::join!(commit, operation);
		committed?;
		operated?;
		Ok(())
	}

	/// In a file-backed WAL database with a concurrent writer, as in archive mode, indexing a
	/// finalized block and removing the blocks at its height wait for the writer to commit
	/// instead of failing.
	#[tokio::test]
	async fn indexing_a_finalized_block_waits_for_a_concurrent_writer() -> anyhow::Result<()> {
		let dir = tempfile::tempdir()?;
		let options = sqlx::sqlite::SqliteConnectOptions::new()
			.filename(dir.path().join("eth-rpc.db"))
			.create_if_missing(true)
			.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
		let pool = SqlitePool::connect_with(options).await?;
		sqlx::migrate!().run(&pool).await?;
		let provider = setup_sqlite_provider(pool.clone()).await;
		let block_a = MockBlockInfo { hash: H256::repeat_byte(1), number: 1 };
		let ethereum_hash_a = H256::repeat_byte(2);
		let receipts_a = indexed_receipts(&block_a, ethereum_hash_a, &[1]);
		let block_b = MockBlockInfo { hash: H256::repeat_byte(3), number: 1 };
		let ethereum_hash_b = H256::repeat_byte(4);
		let receipts_b = indexed_receipts(&block_b, ethereum_hash_b, &[1]);
		provider.insert_into_db(&block_a, &receipts_a, &ethereum_hash_a).await?;

		while_another_connection_writes(
			&pool,
			provider.insert_into_db(&block_b, &receipts_b, &ethereum_hash_b),
		)
		.await?;
		while_another_connection_writes(
			&pool,
			provider.remove_forks_of_finalized(block_b.number, &block_b.hash),
		)
		.await?;

		assert_eq!(block_rows(&provider, &block_a, ethereum_hash_a).await, [0; 4]);
		assert_eq!(block_rows(&provider, &block_b, ethereum_hash_b).await, [1; 4]);
		Ok(())
	}

	#[sqlx::test]
	async fn test_receipts_count_per_block(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block = MockBlockInfo { hash: H256::default(), number: 0 };
		let receipts = vec![
			(
				TransactionSigned::default(),
				ReceiptInfo { transaction_hash: H256::from([0u8; 32]), ..Default::default() },
			),
			(
				TransactionSigned::default(),
				ReceiptInfo { transaction_hash: H256::from([1u8; 32]), ..Default::default() },
			),
		];
		let ethereum_hash = H256::from([2u8; 32]);

		provider.insert(&block, &receipts, &ethereum_hash).await?;
		let count = provider.receipts_count_per_block(&block.hash).await;
		assert_eq!(count, Some(2));
		Ok(())
	}

	#[sqlx::test]
	async fn logs_are_ordered_by_block_and_log_index_before_truncation(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		// Arrange
		let provider = setup_sqlite_provider(pool).await;
		let logs_per_block = MAX_LOG_RESULTS as u64 / 2 + 1;
		let expected = (1..=2u64)
			.flat_map(|block_number| {
				(0..logs_per_block).map(move |log_index| Log {
					block_hash: H256::from_low_u64_be(block_number),
					block_number: block_number.into(),
					transaction_hash: H256::from_low_u64_be(block_number + 2),
					log_index: log_index.into(),
					address: H160::from_low_u64_be(logs_per_block - log_index),
					..Default::default()
				})
			})
			.collect::<Vec<_>>();
		for block_number in (1..=2u64).rev() {
			let block = MockBlockInfo {
				hash: H256::from_low_u64_be(block_number + 4),
				number: block_number,
			};
			let receipt = ReceiptInfo {
				transaction_hash: H256::from_low_u64_be(block_number + 2),
				logs: expected
					.iter()
					.filter(|log| log.block_number == U256::from(block_number))
					.rev()
					.cloned()
					.collect(),
				..Default::default()
			};
			provider
				.insert(
					&block,
					&[(TransactionSigned::default(), receipt)],
					&H256::from_low_u64_be(block_number),
				)
				.await?;
		}

		// Act
		let logs = provider
			.logs(
				Some(Filter::new().from_block(1u64).to_block(2u64)),
				mock_resolve_block_number_with_latest(2),
			)
			.await?;

		// Assert
		assert_eq!(logs.len(), MAX_LOG_RESULTS);
		assert_eq!(logs, expected.into_iter().take(MAX_LOG_RESULTS).collect::<Vec<_>>());
		Ok(())
	}

	#[sqlx::test]
	async fn test_query_logs(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block1 = MockBlockInfo { hash: H256::from([1u8; 32]), number: 1 };
		let block2 = MockBlockInfo { hash: H256::from([2u8; 32]), number: 2 };
		let ethereum_hash1 = H256::from([3u8; 32]);
		let ethereum_hash2 = H256::from([4u8; 32]);
		let log1 = Log {
			block_hash: ethereum_hash1,
			block_number: block1.number.into(),
			address: H160::from([1u8; 20]),
			topics: vec![H256::from([1u8; 32]), H256::from([2u8; 32])],
			data: vec![0u8; 32].into(),
			transaction_hash: H256::default(),
			transaction_index: U256::from(1),
			log_index: U256::from(1),
			..Default::default()
		};
		let log2 = Log {
			block_hash: ethereum_hash2,
			block_number: block2.number.into(),
			address: H160::from([2u8; 20]),
			topics: vec![H256::from([2u8; 32]), H256::from([3u8; 32])],
			data: vec![1u8; 32].into(),
			transaction_hash: H256::from([1u8; 32]),
			transaction_index: U256::from(2),
			log_index: U256::from(1),
			..Default::default()
		};

		provider
			.insert(
				&block1,
				&vec![(
					TransactionSigned::default(),
					ReceiptInfo {
						logs: vec![log1.clone()],
						transaction_hash: log1.transaction_hash,
						transaction_index: log1.transaction_index,
						..Default::default()
					},
				)],
				&ethereum_hash1,
			)
			.await?;
		provider
			.insert(
				&block2,
				&vec![(
					TransactionSigned::default(),
					ReceiptInfo {
						logs: vec![log2.clone()],
						transaction_hash: log2.transaction_hash,
						transaction_index: log2.transaction_index,
						..Default::default()
					},
				)],
				&ethereum_hash2,
			)
			.await?;

		let resolve_block_number = mock_resolve_block_number_with_latest(block2.number.into());

		// Empty filter
		let logs = provider.logs(None, &resolve_block_number).await?;
		assert_eq!(logs, vec![log2.clone()]);

		// from_block filter
		let logs = provider
			.logs(Some(Filter::new().from_block(log2.block_number.as_u64())), &resolve_block_number)
			.await?;
		assert_eq!(logs, vec![log2.clone()]);

		// from_block filter (using latest block)
		let logs = provider
			.logs(Some(Filter::new().from_block(BlockNumberOrTag::Latest)), &resolve_block_number)
			.await?;
		assert_eq!(logs, vec![log2.clone()]);

		// to_block filter (a bare `to_block` in the past is `latest..to`, an invalid range)
		let logs = provider
			.logs(
				Some(
					Filter::new()
						.from_block(BlockNumberOrTag::Earliest)
						.to_block(log1.block_number.as_u64()),
				),
				&resolve_block_number,
			)
			.await?;
		assert_eq!(logs, vec![log1.clone()]);

		// block_hash filter
		let logs = provider
			.logs(Some(Filter::new().at_block_hash(log1.block_hash)), &resolve_block_number)
			.await?;
		assert_eq!(logs, vec![log1.clone()]);

		// single address
		let logs = provider
			.logs(
				Some(Filter::new().from_block(BlockNumberOrTag::Earliest).address([log1.address])),
				&resolve_block_number,
			)
			.await?;
		assert_eq!(logs, vec![log1.clone()]);

		// multiple addresses
		let logs = provider
			.logs(
				Some(
					Filter::new()
						.from_block(BlockNumberOrTag::Earliest)
						.address([log1.address, log2.address]),
				),
				&resolve_block_number,
			)
			.await?;
		assert_eq!(logs, vec![log1.clone(), log2.clone()]);

		// single topic
		let logs = provider
			.logs(
				Some(
					Filter::new()
						.from_block(BlockNumberOrTag::Earliest)
						.event_signature([log1.topics[0]]),
				),
				&resolve_block_number,
			)
			.await?;
		assert_eq!(logs, vec![log1.clone()]);

		// multiple topic
		let logs = provider
			.logs(
				Some(
					Filter::new()
						.from_block(BlockNumberOrTag::Earliest)
						.event_signature([log1.topics[0]])
						.topic1([log1.topics[1]]),
				),
				&resolve_block_number,
			)
			.await?;
		assert_eq!(logs, vec![log1.clone()]);

		// multiple topic for topic_0
		let logs = provider
			.logs(
				Some(
					Filter::new()
						.from_block(BlockNumberOrTag::Earliest)
						.event_signature([log1.topics[0], log2.topics[0]]),
				),
				&resolve_block_number,
			)
			.await?;
		assert_eq!(logs, vec![log1.clone(), log2.clone()]);

		// A trailing wildcard position still requires the log to have a topic there
		let filter = serde_json::from_value::<Filter>(serde_json::json!({
			"fromBlock": "earliest",
			"topics": [H256::from([1u8; 32]), null, null],
		}))?;
		let logs = provider.logs(Some(filter), &resolve_block_number).await?;
		assert_eq!(logs, Vec::<Log>::new());

		// Altogether
		let logs = provider
			.logs(
				Some(
					Filter::new()
						.from_block(BlockNumberOrTag::Earliest)
						.to_block(BlockNumberOrTag::Latest)
						.address([log1.address, log2.address])
						.event_signature([log1.topics[0], log2.topics[0]]),
				),
				&resolve_block_number,
			)
			.await?;
		assert_eq!(logs, vec![log1.clone(), log2.clone()]);

		for tag in [BlockNumberOrTag::Latest, BlockNumberOrTag::Finalized, BlockNumberOrTag::Safe] {
			let logs = provider
				.logs(Some(Filter::new().from_block(tag)), &resolve_block_number)
				.await?;
			assert_eq!(logs, vec![log2.clone()], "tag {tag:?} should resolve to the latest block");
		}

		let logs = provider
			.logs(
				Some(
					Filter::new()
						.from_block(log1.block_number.as_u64())
						.to_block(log1.block_number.as_u64()),
				),
				&resolve_block_number,
			)
			.await?;
		assert_eq!(logs, vec![log1.clone()], "from == to selects the single block");

		let result = provider
			.logs(Some(Filter::new().from_block(BlockNumberOrTag::Pending)), &resolve_block_number)
			.await;
		assert!(result.is_err(), "pending logs are unsupported");

		let result = provider
			.logs(
				Some(
					Filter::new()
						.from_block(log2.block_number.as_u64())
						.to_block(log1.block_number.as_u64()),
				),
				&resolve_block_number,
			)
			.await;
		assert!(result.is_err(), "from > to should be rejected");

		let result = provider
			.logs(
				Some(Filter::new().from_block(log2.block_number.as_u64() + 100)),
				&resolve_block_number,
			)
			.await;
		assert!(result.is_err(), "block number beyond latest should be rejected");

		let error = provider
			.logs(
				Some(
					Filter::new()
						.from_block(log2.block_number.as_u64())
						.to_block(log2.block_number.as_u64() + 100),
				),
				&resolve_block_number,
			)
			.await
			.unwrap_err();
		assert_eq!(error.downcast_ref::<FilterError>(), Some(&FilterError::BlockRangeFuture));

		let failing = |_: BlockNumberOrTag| {
			std::future::ready(Err::<U256, anyhow::Error>(anyhow::anyhow!("resolver failed")))
		};
		let result = provider
			.logs(Some(Filter::new().from_block(BlockNumberOrTag::Latest)), &failing)
			.await;
		assert!(result.is_err(), "a resolver error should propagate");

		Ok(())
	}

	#[sqlx::test]
	async fn test_block_mapping_insert_get(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let ethereum_hash = H256::from([1u8; 32]);
		let substrate_hash = H256::from([2u8; 32]);
		let block_map = BlockHashMap::new(substrate_hash, ethereum_hash);

		// Insert mapping
		insert_block_mapping(&provider.db_ctx.pool, 1, &block_map).await?;

		// Test forward lookup
		let resolved = provider.get_substrate_hash(&ethereum_hash).await;
		assert_eq!(resolved, Some(substrate_hash));

		// Test reverse lookup
		let resolved = provider.get_ethereum_hash(&substrate_hash).await;
		assert_eq!(resolved, Some(ethereum_hash));

		Ok(())
	}

	#[sqlx::test]
	async fn test_block_mapping_remove(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let ethereum_hash1 = H256::from([1u8; 32]);
		let ethereum_hash2 = H256::from([2u8; 32]);
		let substrate_hash1 = H256::from([3u8; 32]);
		let substrate_hash2 = H256::from([4u8; 32]);
		let block_map1 = BlockHashMap::new(substrate_hash1, ethereum_hash1);
		let block_map2 = BlockHashMap::new(substrate_hash2, ethereum_hash2);

		// Insert mappings
		insert_block_mapping(&provider.db_ctx.pool, 1, &block_map1).await?;
		insert_block_mapping(&provider.db_ctx.pool, 2, &block_map2).await?;

		// Verify they exist
		assert_eq!(
			provider.get_substrate_hash(&block_map1.ethereum_hash).await,
			Some(block_map1.substrate_hash)
		);
		assert_eq!(
			provider.get_substrate_hash(&block_map2.ethereum_hash).await,
			Some(block_map2.substrate_hash)
		);

		// Remove one mapping
		provider.remove(&[block_map1]).await?;

		// Verify removal
		assert_eq!(provider.get_substrate_hash(&ethereum_hash1).await, None);
		assert_eq!(provider.get_substrate_hash(&ethereum_hash2).await, Some(substrate_hash2));

		Ok(())
	}

	#[sqlx::test]
	async fn test_block_mapping_pruning_integration(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let ethereum_hash = H256::from([1u8; 32]);
		let substrate_hash = H256::from([2u8; 32]);
		let block_map = BlockHashMap::new(substrate_hash, ethereum_hash);

		// Insert mapping
		insert_block_mapping(&provider.db_ctx.pool, 1, &block_map).await?;
		assert_eq!(
			provider.get_substrate_hash(&block_map.ethereum_hash).await,
			Some(block_map.substrate_hash)
		);

		// Remove substrate block (this should also remove the mapping)
		provider.remove(&[block_map.clone()]).await?;

		// Mapping should be gone
		assert_eq!(provider.get_substrate_hash(&block_map.ethereum_hash).await, None);

		Ok(())
	}

	#[sqlx::test]
	async fn test_logs_with_ethereum_block_hash_mapping(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let ethereum_hash = H256::from([1u8; 32]);
		let substrate_hash = H256::from([2u8; 32]);
		let block_number = 1u64;

		// Create a log with ethereum hash
		let log = Log {
			block_hash: ethereum_hash,
			block_number: block_number.into(),
			address: H160::from([1u8; 20]),
			topics: vec![H256::from([1u8; 32])],
			transaction_hash: H256::from([3u8; 32]),
			transaction_index: U256::from(0),
			log_index: U256::from(0),
			data: vec![0u8; 32].into(),
			..Default::default()
		};

		// Insert the log
		let block = MockBlockInfo { hash: substrate_hash, number: block_number };
		let receipts = vec![(
			TransactionSigned::default(),
			ReceiptInfo {
				logs: vec![log.clone()],
				transaction_hash: log.transaction_hash,
				transaction_index: log.transaction_index,
				..Default::default()
			},
		)];
		provider.insert(&block, &receipts, &ethereum_hash).await?;

		// Query logs using Ethereum block hash (should resolve to substrate hash)
		let logs = provider
			.logs(
				Some(Filter::new().at_block_hash(ethereum_hash)),
				mock_resolve_block_number_with_latest(block.number.into()),
			)
			.await?;
		assert_eq!(logs, vec![log]);

		Ok(())
	}

	#[sqlx::test]
	async fn test_mapping_count(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;

		// Initially no mappings
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 0);

		let block_map1 = BlockHashMap::new(H256::from([1u8; 32]), H256::from([2u8; 32]));
		let block_map2 = BlockHashMap::new(H256::from([3u8; 32]), H256::from([4u8; 32]));

		// Insert some mappings
		insert_block_mapping(&provider.db_ctx.pool, 1, &block_map1).await?;
		insert_block_mapping(&provider.db_ctx.pool, 2, &block_map2).await?;

		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 2);

		// Remove one
		provider.remove(&[block_map1]).await?;
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 1);

		Ok(())
	}

	#[sqlx::test]
	async fn restore_first_evm_block_clears_stale(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;

		// Persist first_evm_block = 42.
		provider
			.set_sync_label(ChainMetadata::FirstEvmBlock, SyncCheckpoint::from_number(42))
			.await?;

		// MockBlockInfoProvider returns no blocks, so has_evm_hash is always false.
		// This means evm_first=42 is stale (no longer has an EVM hash).
		provider.restore_first_evm_block().await?;

		// The value should have been cleared (not restored to the extractor).
		assert_eq!(provider.first_evm_block(), None);

		// DB row should have been deleted.
		let checkpoint = provider.get_sync_label(ChainMetadata::FirstEvmBlock).await?;
		assert!(checkpoint.is_none());
		Ok(())
	}

	#[sqlx::test]
	async fn advance_sync_label_only_increases(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let hash_a = H256::repeat_byte(0xAA);
		let hash_b = H256::repeat_byte(0xBB);

		// First insert creates the row.
		provider
			.advance_sync_label(SyncLabel::Head, SyncCheckpoint::new(100, hash_a))
			.await?;
		let checkpoint = provider.get_sync_label(SyncLabel::Head).await?.unwrap();
		assert_eq!((checkpoint.block_number, checkpoint.block_hash), (100, Some(hash_a)));

		// Higher value advances.
		provider
			.advance_sync_label(SyncLabel::Head, SyncCheckpoint::new(200, hash_b))
			.await?;
		let checkpoint = provider.get_sync_label(SyncLabel::Head).await?.unwrap();
		assert_eq!((checkpoint.block_number, checkpoint.block_hash), (200, Some(hash_b)));

		// Lower and equal values are ignored (strict >).
		provider
			.advance_sync_label(SyncLabel::Head, SyncCheckpoint::new(50, hash_a))
			.await?;
		provider
			.advance_sync_label(SyncLabel::Head, SyncCheckpoint::new(200, hash_a))
			.await?;
		let checkpoint = provider.get_sync_label(SyncLabel::Head).await?.unwrap();
		assert_eq!((checkpoint.block_number, checkpoint.block_hash), (200, Some(hash_b)));

		Ok(())
	}

	#[sqlx::test]
	async fn recede_sync_label_only_decreases(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let hash_a = H256::repeat_byte(0xAA);
		let hash_b = H256::repeat_byte(0xBB);

		// First insert creates the row.
		provider
			.recede_sync_label(SyncLabel::Tail, SyncCheckpoint::new(100, hash_a))
			.await?;
		let checkpoint = provider.get_sync_label(SyncLabel::Tail).await?.unwrap();
		assert_eq!((checkpoint.block_number, checkpoint.block_hash), (100, Some(hash_a)));

		// Lower value recedes.
		provider
			.recede_sync_label(SyncLabel::Tail, SyncCheckpoint::new(50, hash_b))
			.await?;
		let checkpoint = provider.get_sync_label(SyncLabel::Tail).await?.unwrap();
		assert_eq!((checkpoint.block_number, checkpoint.block_hash), (50, Some(hash_b)));

		// Higher and equal values are ignored (strict <).
		provider
			.recede_sync_label(SyncLabel::Tail, SyncCheckpoint::new(200, hash_a))
			.await?;
		provider
			.recede_sync_label(SyncLabel::Tail, SyncCheckpoint::new(50, hash_a))
			.await?;
		let checkpoint = provider.get_sync_label(SyncLabel::Tail).await?.unwrap();
		assert_eq!((checkpoint.block_number, checkpoint.block_hash), (50, Some(hash_b)));

		Ok(())
	}

	#[tokio::test]
	async fn is_before_earliest_block_edge_cases() {
		// U256 > u32::MAX should never be considered "before floor"
		let extractor = ReceiptExtractor::new_mock();
		extractor.set_first_evm_block(10);
		let provider = mock_provider().with_extractor(extractor);

		let huge = BlockNumberOrTag::Number(u64::MAX);
		assert!(!provider.is_before_earliest_block(&huge));

		let just_over = BlockNumberOrTag::Number(u32::MAX as u64 + 1);
		assert!(!provider.is_before_earliest_block(&just_over));

		// Sentinel first_evm_block (u32::MAX) is permissive — no queries rejected.
		let provider = mock_provider();
		assert!(!provider.is_before_earliest_block(&BlockNumberOrTag::Number(0)));
		assert!(!provider.is_before_earliest_block(&BlockNumberOrTag::Number(1_000_000)));

		// Tag-based queries are never rejected.
		assert!(!provider.is_before_earliest_block(&BlockNumberOrTag::Latest));
	}

	#[sqlx::test]
	async fn persistent_mode_caps_in_memory_map(pool: SqlitePool) -> anyhow::Result<()> {
		// Persistent DB mode: keep_latest_n_blocks = None
		let provider = mock_provider()
			.with_db_ctx(DbContext::new(pool, DbContext::DEFAULT_MAX_VARIABLE_NUMBER));

		// Insert more than MAX_CACHED_BLOCKS blocks.
		let start_block: u64 = 1;
		let n = MAX_CACHED_BLOCKS + 1;
		let end_block = start_block + n as u64;
		for i in start_block..end_block {
			let block = MockBlockInfo { hash: H256::from_low_u64_be(i), number: i as _ };
			let receipts = vec![(
				TransactionSigned::default(),
				ReceiptInfo {
					transaction_hash: H256::from_low_u64_be(i),
					logs: vec![Log {
						block_hash: block.hash,
						transaction_hash: H256::from_low_u64_be(i),
						..Default::default()
					}],
					..Default::default()
				},
			)];
			let ethereum_hash = H256::from_low_u64_be(i + 1);
			provider.insert(&block, &receipts, &ethereum_hash).await?;
		}

		// The map is capped at MAX_CACHED_BLOCKS.
		let map = provider.block_number_to_hashes.lock().await;
		assert_eq!(map.len(), MAX_CACHED_BLOCKS);

		// The oldest block (1) should have been evicted, keeping blocks 2..=MAX+1.
		assert!(!map.contains_key(&1));
		assert!(map.contains_key(&2));
		assert!(map.contains_key(&(MAX_CACHED_BLOCKS as u64 + 1)));
		drop(map);

		// All blocks are still in the DB.
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, n);

		Ok(())
	}

	fn make_hash(i: usize, fill: u8) -> H256 {
		let mut hash = [fill; 32];
		hash[..8].copy_from_slice(&i.to_le_bytes());
		H256::from(hash)
	}

	fn make_receipts(
		tx_offset: usize,
		n_tx: usize,
		n_logs: usize,
	) -> Vec<(TransactionSigned, ReceiptInfo)> {
		let mut receipts = Vec::with_capacity(n_tx);

		for i in 0..n_tx {
			let transaction_hash = make_hash(tx_offset + i, 0x00);

			let mut logs = Vec::with_capacity(n_logs);
			for j in 0..n_logs {
				logs.push(Log { transaction_hash, log_index: U256::from(j), ..Default::default() });
			}

			receipts.push((
				TransactionSigned::default(),
				ReceiptInfo {
					transaction_hash,
					transaction_index: U256::from(i),
					logs,
					..Default::default()
				},
			));
		}

		receipts
	}

	async fn assert_receipts_inserted(
		provider: &ReceiptProvider<MockBlockInfoProvider>,
		block: &MockBlockInfo,
		ethereum_hash: &H256,
		receipts: &[(TransactionSigned, ReceiptInfo)],
	) {
		let mut expected_logs = 0;
		for (_, receipt) in receipts {
			assert_eq!(
				provider.find_transaction(&receipt.transaction_hash).await,
				Some((block.hash(), receipt.transaction_index.as_u32() as usize))
			);
			expected_logs += receipt.logs.len();
		}
		assert_eq!(count(&provider.db_ctx.pool, "logs", Some(*ethereum_hash)).await, expected_logs);
		assert_eq!(
			count(&provider.db_ctx.pool, "receipts", Some(block.hash)).await,
			receipts.len()
		);
	}

	#[sqlx::test]
	async fn test_bulk_insert(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await.with_keep_latest(None);
		let tx_chunk = provider.db_ctx.tx_insert_chunk_size;
		let log_chunk = provider.db_ctx.log_insert_chunk_size;

		let cases = [
			(tx_chunk, 1),             // exact tx chunk boundary
			(tx_chunk + 1, log_chunk), // crosses tx boundary; exact log chunk boundary
			(1000, 3),                 // multiple tx and log chunks
		];

		let mut tx_offset = 0;
		for (i, (n_tx, n_logs)) in cases.into_iter().enumerate() {
			let block = MockBlockInfo { hash: make_hash(i, 0x00), number: i as u64 + 1 };
			let ethereum_hash = make_hash(i, 0xff);
			let receipts = make_receipts(tx_offset, n_tx, n_logs);
			tx_offset += n_tx;
			provider.insert(&block, &receipts, &ethereum_hash).await?;
			assert_receipts_inserted(&provider, &block, &ethereum_hash, &receipts).await;
		}
		Ok(())
	}

	#[sqlx::test]
	async fn test_duplicate_insert_succeeds(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await.with_keep_latest(None);
		let block = MockBlockInfo { hash: make_hash(0, 0xAA), number: 1 };
		let ethereum_hash = make_hash(0, 0xBB);
		let receipts = make_receipts(0, 5, 3);

		// First insert.
		provider.insert_into_db(&block, &receipts, &ethereum_hash).await?;
		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", None).await, 5);
		assert_eq!(count(&provider.db_ctx.pool, "logs", Some(ethereum_hash)).await, 15);
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 1);

		// Delete only the block mapping so the EXISTS guard won't short-circuit.
		sqlx::query("DELETE FROM eth_to_substrate_blocks")
			.execute(&provider.db_ctx.pool)
			.await?;
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 0);

		// Second insert hits the actual INSERT OR REPLACE statements.
		provider.insert_into_db(&block, &receipts, &ethereum_hash).await?;

		// Row counts unchanged — no duplicates.
		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", None).await, 5);
		assert_eq!(count(&provider.db_ctx.pool, "logs", Some(ethereum_hash)).await, 15);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", None).await, 5);
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 1);

		Ok(())
	}

	#[sqlx::test]
	async fn test_insert_empty_receipts(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await.with_keep_latest(None);
		let block = MockBlockInfo { hash: H256::from([1u8; 32]), number: 1 };
		let ethereum_hash = H256::from([2u8; 32]);

		provider.insert(&block, &[], &ethereum_hash).await?;

		// Block mapping is stored as a deduplication marker.
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 1);
		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", None).await, 0);
		assert_eq!(count(&provider.db_ctx.pool, "logs", None).await, 0);
		// The block is known to have no receipts, so none are rebuilt from the node.
		assert_eq!(provider.stored_block_receipts(&block.hash).await?, Some(Vec::new()));

		// Second insert for the same block is a no-op, even with receipts.
		let receipts = make_receipts(0, 3, 2);
		provider.insert(&block, &receipts, &ethereum_hash).await?;
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 1);
		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", None).await, 0);
		assert_eq!(count(&provider.db_ctx.pool, "logs", None).await, 0);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", None).await, 0);

		Ok(())
	}

	#[sqlx::test]
	async fn test_bulk_delete(pool: SqlitePool) -> anyhow::Result<()> {
		// Use the smallest valid limit to force chunked INSERTs and DELETEs.
		let db_ctx = DbContext::new(pool, DbContext::LOG_COLUMNS);
		let provider = mock_provider().with_db_ctx(db_ctx).with_keep_latest(None);

		let n_blocks = 25;
		let n_tx_per_block = 5;
		let n_logs_per_receipt = 3;
		let mut block_mappings = Vec::new();

		for i in 0..n_blocks {
			let block = MockBlockInfo { hash: make_hash(i, 0xAA), number: i as u64 + 1 };
			let ethereum_hash = make_hash(i, 0xBB);
			let receipts = make_receipts(i * n_tx_per_block, n_tx_per_block, n_logs_per_receipt);
			provider.insert_into_db(&block, &receipts, &ethereum_hash).await?;
			block_mappings.push(BlockHashMap::new(block.hash, ethereum_hash));
		}

		assert_eq!(
			count(&provider.db_ctx.pool, "transaction_hashes", None).await,
			n_blocks * n_tx_per_block
		);
		assert_eq!(
			count(&provider.db_ctx.pool, "logs", None).await,
			n_blocks * n_tx_per_block * n_logs_per_receipt
		);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", None).await, n_blocks * n_tx_per_block);
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, n_blocks);

		provider.remove(&block_mappings).await?;

		assert_eq!(count(&provider.db_ctx.pool, "transaction_hashes", None).await, 0);
		assert_eq!(count(&provider.db_ctx.pool, "logs", None).await, 0);
		assert_eq!(count(&provider.db_ctx.pool, "receipts", None).await, 0);
		assert_eq!(count(&provider.db_ctx.pool, "eth_to_substrate_blocks", None).await, 0);

		Ok(())
	}

	#[sqlx::test]
	async fn test_get_processed_eth_block_hash(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block = MockBlockInfo { hash: H256::from([0xAA; 32]), number: 10 };
		let ethereum_hash = H256::from([0xBB; 32]);
		let receipts = vec![(TransactionSigned::default(), ReceiptInfo::default())];

		// Not cached yet
		assert!(provider.get_processed_eth_block_hash(10, block.hash).await.is_none());

		// Insert also populates the in-memory cache
		provider.insert(&block, &receipts, &ethereum_hash).await?;
		assert_eq!(
			provider.get_processed_eth_block_hash(10, block.hash).await,
			Some(ethereum_hash)
		);

		// Wrong hash for same block number
		assert!(
			provider
				.get_processed_eth_block_hash(10, H256::from([0xCC; 32]))
				.await
				.is_none()
		);

		// Wrong block number
		assert!(provider.get_processed_eth_block_hash(11, block.hash).await.is_none());

		Ok(())
	}

	#[sqlx::test]
	async fn test_logs_by_block_number(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let substrate_hash = H256::from([0xAA; 32]);
		let tx_hash = H256::from([0xBB; 32]);
		let block = MockBlockInfo { hash: substrate_hash, number: 42 };
		let ethereum_hash = H256::from([0xCC; 32]);

		let log0 = Log {
			block_hash: ethereum_hash,
			block_number: U256::from(42),
			transaction_hash: tx_hash,
			log_index: U256::from(0),
			address: H160::from([0x01; 20]),
			..Default::default()
		};
		let log1 = Log {
			block_hash: ethereum_hash,
			block_number: U256::from(42),
			transaction_hash: tx_hash,
			log_index: U256::from(1),
			address: H160::from([0x02; 20]),
			..Default::default()
		};

		let receipts = vec![(
			TransactionSigned::default(),
			ReceiptInfo {
				transaction_hash: tx_hash,
				block_hash: ethereum_hash,
				logs: vec![log0.clone(), log1.clone()],
				..Default::default()
			},
		)];

		// No logs before insert
		let logs = provider.logs_by_block_number(42, ethereum_hash).await?;
		assert!(logs.is_empty());

		provider.insert(&block, &receipts, &ethereum_hash).await?;

		// Logs returned in log_index order
		let logs = provider.logs_by_block_number(42, ethereum_hash).await?;
		assert_eq!(logs.len(), 2);
		assert_eq!(logs[0].address, log0.address);
		assert_eq!(logs[1].address, log1.address);
		assert_eq!(logs[0].log_index, U256::from(0));
		assert_eq!(logs[1].log_index, U256::from(1));

		// Different block number returns empty
		let logs = provider.logs_by_block_number(43, ethereum_hash).await?;
		assert!(logs.is_empty());

		// Wrong ethereum hash returns empty
		let logs = provider.logs_by_block_number(42, H256::from([0xDD; 32])).await?;
		assert!(logs.is_empty());

		Ok(())
	}

	// A block-range filter walks the (block_number, address, topics) index, which without the
	// ORDER BY hands each block's logs back in address order.
	#[sqlx::test]
	async fn filtered_logs_come_back_in_block_and_log_index_order(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let tx_hash = H256::from([0xBB; 32]);

		let log = |block_number: u64, log_index: u64, address: u8| Log {
			block_hash: H256::from([block_number as u8; 32]),
			block_number: U256::from(block_number),
			transaction_hash: tx_hash,
			log_index: U256::from(log_index),
			address: H160::from([address; 20]),
			..Default::default()
		};
		let insert = |logs: Vec<Log>| async {
			let block_number = logs[0].block_number.as_u64();
			let ethereum_hash = logs[0].block_hash;
			let block = MockBlockInfo { hash: ethereum_hash, number: block_number };
			let receipts = vec![(
				TransactionSigned::default(),
				ReceiptInfo {
					transaction_hash: tx_hash,
					block_hash: ethereum_hash,
					logs,
					..Default::default()
				},
			)];
			provider.insert(&block, &receipts, &ethereum_hash).await
		};
		// The later block goes in first and holds the lowest address.
		insert(vec![log(2, 0, 0x00)]).await?;
		insert(vec![log(1, 0, 0x02), log(1, 1, 0x01)]).await?;

		let resolve = mock_resolve_block_number_with_latest(2);
		let found = provider.logs(Some(Filter::new().from_block(1).to_block(2)), &resolve).await?;
		assert_eq!(found, vec![log(1, 0, 0x02), log(1, 1, 0x01), log(2, 0, 0x00)]);

		Ok(())
	}

	/// Receipts as the extractor builds them, one per entry of `logs_per_receipt`: every log
	/// carries the block, transaction and position of its receipt, and every signed transaction
	/// is distinct.
	fn indexed_receipts(
		block: &MockBlockInfo,
		ethereum_hash: H256,
		logs_per_receipt: &[u64],
	) -> Vec<(TransactionSigned, ReceiptInfo)> {
		let mut log_index = 0u64;
		logs_per_receipt
			.iter()
			.enumerate()
			.map(|(i, n_logs)| {
				let signed_tx = signed_legacy_tx(i as u64, Some(H160::repeat_byte(0x22)));
				let transaction_hash = H256(keccak_256(&signed_tx.signed_payload()));
				let transaction_index = U256::from(i);
				let logs = (0..*n_logs)
					.map(|_| {
						log_index += 1;
						Log {
							address: H160::from_low_u64_be(log_index),
							block_hash: ethereum_hash,
							block_number: block.number.into(),
							data: vec![log_index as u8; 3].into(),
							log_index: (log_index - 1).into(),
							topics: vec![H256::from_low_u64_be(log_index); i % 5],
							transaction_hash,
							transaction_index,
							removed: false,
						}
					})
					.collect();
				let receipt = ReceiptInfo {
					block_hash: ethereum_hash,
					block_number: block.number.into(),
					from: H160::from_low_u64_be(i as u64 + 1),
					gas_used: U256::from(21_000 + i),
					status: Some(U256::one()),
					transaction_hash,
					transaction_index,
					logs,
					..Default::default()
				};
				(signed_tx, receipt)
			})
			.collect()
	}

	/// A legacy transaction with `nonce`, signed by the default dev account.
	fn signed_legacy_tx(nonce: u64, to: Option<H160>) -> TransactionSigned {
		use pallet_revive::evm::{Account, TransactionLegacyUnsigned};

		Account::default().sign_transaction(
			TransactionLegacyUnsigned {
				chain_id: Some(U256::from(420_420_420)),
				nonce: nonce.into(),
				to,
				gas: U256::from(100_000),
				gas_price: U256::from(1_000),
				..Default::default()
			}
			.into(),
		)
	}

	/// The receipts of `receipts`, without their signed transactions.
	fn receipts_only(receipts: &[(TransactionSigned, ReceiptInfo)]) -> Vec<ReceiptInfo> {
		receipts.iter().map(|(_, receipt)| receipt.clone()).collect()
	}

	/// Receipts, their logs and their signed transactions are served from what was stored at
	/// index time, without asking the node.
	#[sqlx::test]
	async fn stored_receipts_are_served_without_the_node(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block = MockBlockInfo { hash: H256::repeat_byte(0xAA), number: 7 };
		let ethereum_hash = H256::repeat_byte(0xBB);
		let receipts = indexed_receipts(&block, ethereum_hash, &[2, 0, 3]);

		provider.insert(&block, &receipts, &ethereum_hash).await?;

		assert_eq!(count(&provider.db_ctx.pool, "receipts", Some(block.hash)).await, 3);
		for (signed_tx, receipt) in &receipts {
			let hash = receipt.transaction_hash;
			let index = receipt.transaction_index.as_usize();
			let transaction = Some((signed_tx.clone(), receipt.clone()));
			assert_eq!(provider.receipt_by_hash(&hash).await.as_ref(), Some(receipt));
			assert_eq!(
				provider.receipt_by_block_hash_and_index(&block.hash, index).await.as_ref(),
				Some(receipt)
			);
			assert_eq!(provider.transaction_by_hash(&hash).await, transaction);
			assert_eq!(
				provider.transaction_by_block_hash_and_index(&block.hash, index).await,
				transaction
			);
		}
		assert_eq!(
			provider.stored_block_receipts(&block.hash).await?,
			Some(receipts_only(&receipts))
		);
		assert_eq!(provider.node_calls(), 0);
		Ok(())
	}

	/// A block whose receipts are stored has no transaction past its last one: a lookup there is
	/// answered from the database without asking the node. A block without stored receipts is
	/// looked up on the node.
	#[sqlx::test]
	async fn missing_index_of_a_stored_block_is_not_rebuilt(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block = MockBlockInfo { hash: H256::repeat_byte(0xAA), number: 7 };
		let ethereum_hash = H256::repeat_byte(0xBB);
		let receipts = indexed_receipts(&block, ethereum_hash, &[2, 0, 3]);
		provider.insert(&block, &receipts, &ethereum_hash).await?;
		let empty_block = MockBlockInfo { hash: H256::repeat_byte(0xCC), number: 8 };
		provider.insert(&empty_block, &[], &H256::repeat_byte(0xDD)).await?;

		for (block_hash, index) in [(block.hash, 3), (empty_block.hash, 0)] {
			assert_eq!(provider.receipt_by_block_hash_and_index(&block_hash, index).await, None);
			assert_eq!(
				provider.transaction_by_block_hash_and_index(&block_hash, index).await,
				None
			);
		}
		assert_eq!(provider.node_calls(), 0);

		let unknown_block = H256::repeat_byte(0xEE);
		assert_eq!(provider.stored_block_receipts(&unknown_block).await?, None);
		assert_eq!(provider.receipt_by_block_hash_and_index(&unknown_block, 0).await, None);
		assert_eq!(provider.node_calls(), 1);
		assert_eq!(provider.transaction_by_block_hash_and_index(&unknown_block, 0).await, None);
		assert_eq!(provider.node_calls(), 2);
		Ok(())
	}

	/// What is served from the database equals what the extractor builds for the block: a call
	/// with logs, a reverted call, a contract creation and the synthetic transaction carrying the
	/// block's outside-of-frame logs. The signed transactions round-trip through their stored RLP
	/// encoding, the synthetic one included.
	#[sqlx::test]
	async fn stored_receipts_equal_the_extracted_ones(pool: SqlitePool) -> anyhow::Result<()> {
		use crate::ReceiptGasInfoV1;

		let provider = setup_sqlite_provider(pool).await;
		let extractor = ReceiptExtractor::new_mock();
		let block = MockBlockInfo { hash: H256::repeat_byte(0xAA), number: 9 };
		let ethereum_hash = H256::repeat_byte(0xBB);
		let block_number = U256::from(block.number);
		let gas = |gas_used: u64| ReceiptGasInfoV1 {
			gas_used: gas_used.into(),
			effective_gas_price: U256::from(1_000),
		};
		let mut next_log_index = 0u64;
		let mut logs = |payload: &[u8], transaction_index: usize, n_logs: u64| {
			(0..n_logs)
				.map(|i| {
					next_log_index += 1;
					Log {
						address: H160::from_low_u64_be(next_log_index),
						block_hash: ethereum_hash,
						block_number,
						data: vec![i as u8; 5].into(),
						log_index: (next_log_index - 1).into(),
						topics: vec![H256::from_low_u64_be(next_log_index); i as usize + 1],
						transaction_hash: H256(keccak_256(payload)),
						transaction_index: transaction_index.into(),
						removed: false,
					}
				})
				.collect::<Vec<_>>()
		};

		let call = signed_legacy_tx(0, Some(H160::repeat_byte(0x22))).signed_payload();
		let reverted = signed_legacy_tx(1, Some(H160::repeat_byte(0x22))).signed_payload();
		let creation = signed_legacy_tx(2, None).signed_payload();
		let call_logs = logs(&call, 0, 2);
		let creation_logs = logs(&creation, 2, 1);
		let synthetic_index = 4;
		// The synthetic transaction's hash is only known to the extractor; its logs carry it.
		let (_, synthetic) = extractor.build_synthetic_receipt_for_test(
			ethereum_hash,
			block_number,
			synthetic_index,
			gas(0),
			vec![],
		)?;
		let synthetic_logs = logs(&[], synthetic_index, 3)
			.into_iter()
			.map(|log| Log { transaction_hash: synthetic.transaction_hash, ..log })
			.collect();

		let receipts = vec![
			extractor.build_receipt_for_test(
				ethereum_hash,
				block_number,
				call,
				0,
				gas(30_000),
				false,
				call_logs,
			)?,
			extractor.build_receipt_for_test(
				ethereum_hash,
				block_number,
				reverted,
				1,
				gas(25_000),
				true,
				vec![],
			)?,
			extractor.build_receipt_for_test(
				ethereum_hash,
				block_number,
				creation,
				2,
				gas(90_000),
				false,
				creation_logs,
			)?,
			extractor.build_synthetic_receipt_for_test(
				ethereum_hash,
				block_number,
				synthetic_index,
				gas(0),
				synthetic_logs,
			)?,
		];
		// The cases are what they claim to be.
		assert!(receipts[0].1.is_success() && receipts[0].1.contract_address.is_none());
		assert!(!receipts[1].1.is_success());
		assert!(receipts[2].1.contract_address.is_some() && receipts[2].1.to.is_none());
		assert_eq!(receipts[3].1.from, H160::zero());

		provider.insert(&block, &receipts, &ethereum_hash).await?;

		assert_eq!(
			provider.stored_block_receipts(&block.hash).await?,
			Some(receipts_only(&receipts))
		);
		for (signed_tx, receipt) in &receipts {
			let hash = receipt.transaction_hash;
			let index = receipt.transaction_index.as_usize();
			let transaction = Some((signed_tx.clone(), receipt.clone()));
			assert_eq!(provider.receipt_by_hash(&hash).await.as_ref(), Some(receipt));
			assert_eq!(
				provider.receipt_by_block_hash_and_index(&block.hash, index).await.as_ref(),
				Some(receipt)
			);
			assert_eq!(provider.transaction_by_hash(&hash).await, transaction);
			assert_eq!(
				provider.transaction_by_block_hash_and_index(&block.hash, index).await,
				transaction
			);
		}
		assert_eq!(provider.node_calls(), 0);
		Ok(())
	}

	/// Rows written in another format version are not served: the receipts are rebuilt from the
	/// node (here: none, the mock node knows no blocks).
	#[sqlx::test]
	async fn receipts_stored_in_another_version_are_rebuilt(
		pool: SqlitePool,
	) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block = MockBlockInfo { hash: H256::repeat_byte(0xAA), number: 7 };
		let ethereum_hash = H256::repeat_byte(0xBB);
		let receipts = indexed_receipts(&block, ethereum_hash, &[1, 2]);
		provider.insert(&block, &receipts, &ethereum_hash).await?;
		assert_eq!(
			provider.stored_block_receipts(&block.hash).await?,
			Some(receipts_only(&receipts))
		);

		sqlx::query("UPDATE eth_to_substrate_blocks SET receipts_version = ?")
			.bind(RECEIPTS_VERSION + 1)
			.execute(&provider.db_ctx.pool)
			.await?;

		assert_eq!(count(&provider.db_ctx.pool, "receipts", Some(block.hash)).await, 2);
		assert_eq!(provider.stored_block_receipts(&block.hash).await?, None);
		for (n, (_, receipt)) in receipts.iter().enumerate() {
			let hash = receipt.transaction_hash;
			let index = receipt.transaction_index.as_usize();
			assert_eq!(provider.receipt_by_hash(&hash).await, None);
			assert_eq!(provider.receipt_by_block_hash_and_index(&block.hash, index).await, None);
			assert_eq!(provider.transaction_by_hash(&hash).await, None);
			assert_eq!(
				provider.transaction_by_block_hash_and_index(&block.hash, index).await,
				None
			);
			// Each lookup asked the node for the block.
			assert_eq!(provider.node_calls(), 4 * (n + 1));
		}
		Ok(())
	}

	/// A block indexed before receipts were stored has its mapping, transaction hashes and logs
	/// but no stored receipts. Its receipts are rebuilt from the node (here: none, the mock node
	/// knows no blocks), and indexing the block again does not store them.
	#[sqlx::test]
	async fn receipts_not_stored_at_index_time_are_rebuilt(pool: SqlitePool) -> anyhow::Result<()> {
		let provider = setup_sqlite_provider(pool).await;
		let block = MockBlockInfo { hash: H256::repeat_byte(0xAA), number: 7 };
		let ethereum_hash = H256::repeat_byte(0xBB);
		let receipts = indexed_receipts(&block, ethereum_hash, &[1, 2]);
		provider.insert(&block, &receipts, &ethereum_hash).await?;

		// The state an index written before the `receipts` table existed is in.
		sqlx::query("DELETE FROM receipts").execute(&provider.db_ctx.pool).await?;
		sqlx::query("UPDATE eth_to_substrate_blocks SET receipts_version = 0")
			.execute(&provider.db_ctx.pool)
			.await?;

		let check_rebuilt = || async {
			assert_eq!(provider.stored_block_receipts(&block.hash).await.unwrap(), None);
			for (_, receipt) in &receipts {
				let hash = receipt.transaction_hash;
				let index = receipt.transaction_index.as_usize();
				let node_calls = provider.node_calls();
				assert_eq!(provider.find_transaction(&hash).await, Some((block.hash, index)));
				assert_eq!(provider.receipt_by_hash(&hash).await, None);
				assert_eq!(
					provider.receipt_by_block_hash_and_index(&block.hash, index).await,
					None
				);
				assert_eq!(provider.transaction_by_hash(&hash).await, None);
				// Each lookup asked the node for the block.
				assert_eq!(provider.node_calls(), node_calls + 3);
			}
		};
		check_rebuilt().await;

		// The block mapping exists, so indexing the block again is skipped.
		provider.insert(&block, &receipts, &ethereum_hash).await?;
		assert_eq!(count(&provider.db_ctx.pool, "receipts", None).await, 0);
		check_rebuilt().await;
		Ok(())
	}

	/// The `receipt` column of a row in [`RECEIPTS_VERSION`] 1. Rows already on disk are read
	/// back with the current code, so a change to this encoding requires bumping
	/// [`RECEIPTS_VERSION`] and updating the expectation with it.
	#[test]
	fn stored_receipt_encoding_matches_version_1() -> anyhow::Result<()> {
		assert_eq!(RECEIPTS_VERSION, 1, "the expected encoding belongs to version 1");
		let receipt = ReceiptInfo {
			block_hash: H256::repeat_byte(0x11),
			block_number: U256::from(7),
			contract_address: None,
			cumulative_gas_used: U256::from(42_000),
			effective_gas_price: U256::from(1_000),
			from: H160::repeat_byte(0x22),
			gas_used: U256::from(21_000),
			logs: vec![Log { address: H160::repeat_byte(0x33), ..Default::default() }],
			status: Some(U256::one()),
			to: Some(H160::repeat_byte(0x44)),
			transaction_hash: H256::repeat_byte(0x55),
			transaction_index: U256::from(2),
			r#type: Some(2u8.into()),
			..Default::default()
		};
		let expected = concat!(
			r#"{"blockHash":"#,
			r#""0x1111111111111111111111111111111111111111111111111111111111111111","#,
			r#""blockNumber":"0x7","contractAddress":null,"cumulativeGasUsed":"0xa410","#,
			r#""effectiveGasPrice":"0x3e8","from":"0x2222222222222222222222222222222222222222","#,
			r#""gasUsed":"0x5208","logs":[],"logsBloom":"0x"#,
			"0000000000000000000000000000000000000000000000000000000000000000",
			"0000000000000000000000000000000000000000000000000000000000000000",
			"0000000000000000000000000000000000000000000000000000000000000000",
			"0000000000000000000000000000000000000000000000000000000000000000",
			"0000000000000000000000000000000000000000000000000000000000000000",
			"0000000000000000000000000000000000000000000000000000000000000000",
			"0000000000000000000000000000000000000000000000000000000000000000",
			"0000000000000000000000000000000000000000000000000000000000000000",
			r#"","status":"0x1","to":"0x4444444444444444444444444444444444444444","#,
			r#""transactionHash":"#,
			r#""0x5555555555555555555555555555555555555555555555555555555555555555","#,
			r#""transactionIndex":"0x2","type":"0x2"}"#,
		);

		let encoded = encode_stored_receipt(&receipt)?;
		assert_eq!(std::str::from_utf8(&encoded)?, expected);
		assert_eq!(
			decode_stored_receipt(expected.as_bytes())?,
			ReceiptInfo { logs: Vec::new(), ..receipt }
		);
		Ok(())
	}
}
