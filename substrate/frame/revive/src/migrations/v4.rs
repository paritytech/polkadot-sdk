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

//! # Multi-Block Migration v4
//!
//! Switches storage deposits from the native currency to PGAS.
//!
//! After the migration, for every account holding a deposit and its hold reason, the native part
//! on hold equals the sum of the account's [`crate::NativeDepositOf`] rows, and the total on hold
//! is unchanged. `refund_on_hold` refunds a payer's row from the native hold and everything else
//! from PGAS. To reconcile a holder, v4 sums its rows, one per iteration, with
//! [`crate::migrations::v4::Unchecked::reconcile_once`]. Then
//! [`crate::migrations::v4::Unchecked::swap_unrecorded_native`] burns the native hold the rows do
//! not account for and holds the same amount of PGAS under the same reason.
//!
//! Phase 1 reconciles the pallet account's `CodeUploadDepositReserve` hold, which carries every
//! code deposit. [`crate::CodeInfoOf`] does not record which asset paid a code deposit, so the
//! rows cannot be rebuilt from it in general. The one case where they can is a chain that has not
//! enabled `PGasDeposit` yet: the pallet account then has no rows and no PGAS on hold, every code
//! deposit was paid in native, and phase 1 records the uploader's deposit under
//! [`crate::NativeDepositOf`] for each code instead, leaving the native hold in place.
//!
//! Phase 2 iterates [`crate::AccountInfoOf`] and reconciles the `StorageDepositReserve` hold of
//! every contract and of every EIP-7702 delegated account. A deposit that has no row was paid in
//! native before `PGasDeposit` was enabled and is refunded in PGAS from then on.
//!
//! A PGAS hold needs the PGAS existential deposit free beside it, so every reconciled account is
//! given one, frozen, as a new contract is.
//!
//! A contract, or the pallet account for code deposits, has one [`crate::NativeDepositOf`] row per
//! payer, and nothing bounds how many. Every iteration of a step therefore does one item of work
//! and is charged its own benchmarked weight: a code entry, an account, one row, the swap once
//! the rows are summed, or a deletion-queue slot. The cursor keeps the payer of the last row read
//! and the native summed so far ([`crate::migrations::v4::RowSum`]), and nothing is written until
//! the swap. While migrations run the pallet refuses the calls that charge or refund storage and
//! code deposits ([`crate::Error::MigrationsOngoing`]), so the rows cannot change between
//! iterations.
//!
//! Phase 3 rewrites the [`crate::DeletionQueue`] entries from their old `TrieId` value into the
//! new `DeletionQueueItem` format. Entries already in the new format, queued by
//! contracts terminated after the runtime upgrade but before this migration ran, are left as
//! they are: they name the real contract account whose [`crate::NativeDepositOf`] rows the
//! deletion processor must clear.
//!
//! Phases 1 and 2 are skipped when [`crate::Config::Deposit`] does not support PGAS (i.e. the
//! default `()` backend); only phase 3 runs in that case.
//!
//! Whether v4 runs is decided by the storage version check of
//! [`crate::migrations::VersionedSteppedMigration`]: it runs at any on-chain version below 4 and
//! is skipped at 4 or above. Its steps return no error other than `InsufficientWeight`. A swap to
//! PGAS that fails, for example because the PGAS asset is not registered, rolls back, is logged
//! and leaves that account on native. Without the PGAS asset every swap with native to convert
//! fails this way: v4 still completes and puts storage version 4, so it does not run again, and
//! the deposits it could not swap stay in native. `pre_upgrade` rejects a missing PGAS asset and
//! `post_upgrade` rejects any account left on native, so `try-runtime` reports both.
//!
//! v4 declares the storage items of this pallet it reads and writes itself. It also reads
//! `OriginalAccount` through `T::AddressMapper`, which maps the address of every contract and
//! delegated account it visits to the account that holds the deposit.

use super::{UncheckedSteppedMigration, VersionedSteppedMigration};
use crate::{
	BalanceOf, Config, HoldReason, LOG_TARGET, Pallet, address::AddressMapper,
	deposit_payment::Deposit, weights::WeightInfo,
};
use codec::{Decode, DecodeAll, Encode, MaxEncodedLen};
use core::marker::PhantomData;
use frame_support::{migrations::SteppedMigrationError, weights::WeightMeter};
use layout::{
	AccountInfoOf, AccountType, CodeInfoOf, DeletionQueue, DeletionQueueItem, NativeDepositOf,
	TrieId, legacy,
};
use scale_info::TypeInfo;
use sp_core::{H160, H256};
use sp_runtime::traits::{Get, Saturating, TrailingZeroInput, Zero};

extern crate alloc;

#[cfg(feature = "try-runtime")]
use alloc::{
	collections::{btree_map::BTreeMap, btree_set::BTreeSet},
	vec::Vec,
};

/// The [`NativeDepositOf`] rows of one account that a swap has summed so far.
///
/// An account can have one row per payer, so the sum is carried across steps instead of reading
/// every row in one.
#[derive(Clone, Encode, Decode, MaxEncodedLen, TypeInfo, PartialEq, Eq, Debug)]
pub struct RowSum<AccountId, Balance> {
	/// Payer of the last row summed. The next step resumes after it.
	last_payer: Option<AccountId>,
	/// Native owed by the rows summed so far.
	owed: Balance,
	/// Whether no rows are left, so the next iteration swaps.
	complete: bool,
}

impl<AccountId, Balance: Zero> RowSum<AccountId, Balance> {
	/// A sum that has read no rows yet.
	pub fn new() -> Self {
		Self { last_payer: None, owed: Zero::zero(), complete: false }
	}
}

/// Cursor: code deposits, contracts and delegated accounts, and the deletion-queue rewrite.
#[derive(Clone, Encode, Decode, MaxEncodedLen, TypeInfo, PartialEq, Eq, Debug)]
pub enum Cursor<AccountId, Balance> {
	/// Last code hash processed in phase 1 (`CodeInfoOf` iteration).
	CodeUpload(H256),
	/// Last account address processed in phase 2 (`AccountInfoOf` iteration).
	///
	/// `None` is the transition sentinel from phase 1 to phase 2.
	Contract(Option<H160>),
	/// Last deletion-queue index processed in phase 3 (`DeletionQueue` rewrite).
	///
	/// `None` is the transition sentinel from phase 2 to phase 3.
	DeletionQueue(Option<u32>),
	/// Summing the pallet account's [`NativeDepositOf`] rows in phase 1, before swapping its
	/// unrecorded native code deposits.
	CodeRows(RowSum<AccountId, Balance>),
	/// Summing the [`NativeDepositOf`] rows of the account at this address in phase 2, before
	/// swapping its unrecorded native storage deposit.
	ContractRows(H160, RowSum<AccountId, Balance>),
}

/// The [`Cursor`] for a runtime's account id and balance.
pub type CursorOf<T> = Cursor<<T as frame_system::Config>::AccountId, BalanceOf<T>>;

/// Switches native storage deposits over to PGAS, at any on-chain storage version below 4.
pub type Migration<T> = VersionedSteppedMigration<0, 4, Unchecked<T>, T>;

/// The logic of [`Migration`], without the storage version check and write.
pub struct Unchecked<T>(PhantomData<T>);

impl<T: Config> UncheckedSteppedMigration for Unchecked<T> {
	type Cursor = CursorOf<T>;

	fn step(
		mut cursor: Option<Self::Cursor>,
		meter: &mut WeightMeter,
	) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
		let required = Self::required_weight();
		if !meter.can_consume(required) {
			return Err(SteppedMigrationError::InsufficientWeight { required });
		}

		loop {
			if meter.try_consume(Self::iteration_weight(&cursor)).is_err() {
				break;
			}
			cursor = Self::step_once(cursor);
			if cursor.is_none() {
				break;
			}
		}
		Ok(cursor)
	}

	/// Records the state `post_upgrade` checks against.
	///
	/// - The pallet account's rows expected after phase 1, whether phase 1 swaps its unrecorded
	///   native instead of rebuilding the rows, and its code-deposit hold.
	/// - Per contract and delegated account, the total deposit on hold and the native its rows owe.
	///   Without PGAS support phase 2 does not run and nothing is recorded.
	/// - Per deletion-queue slot, the item expected after phase 3. A legacy slot gets the zero
	///   placeholder, a slot already in the new format keeps its contract account.
	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
		use crate::deposit_payment::Deposit;

		let pallet_account = Pallet::<T>::account_id();
		let code_hold =
			T::Deposit::total_on_hold(HoldReason::CodeUploadDepositReserve, &pallet_account);
		let mut per_owner: BTreeMap<T::AccountId, BalanceOf<T>> = BTreeMap::new();
		let mut swap_code = false;
		if T::Deposit::SUPPORTS_PGAS {
			frame_support::ensure!(
				T::Deposit::pgas_asset_exists(),
				"v4: the PGAS asset is not registered; phase 2 would convert nothing",
			);
			swap_code = Self::code_deposits_need_reconcile();
			if swap_code {
				per_owner = NativeDepositOf::<T>::iter_prefix(&pallet_account).collect();
			} else {
				for (_hash, info) in CodeInfoOf::<T>::iter() {
					let entry = per_owner.entry(info.owner).or_default();
					*entry = entry.saturating_add(info.deposit);
				}
			}
		}

		let mut per_contract: BTreeMap<H160, (BalanceOf<T>, BalanceOf<T>)> = BTreeMap::new();
		for (addr, info) in AccountInfoOf::<T>::iter() {
			if !T::Deposit::SUPPORTS_PGAS || matches!(info.account_type, AccountType::EOA) {
				continue;
			}
			let contract = T::AddressMapper::to_account_id(&addr);
			let total = T::Deposit::total_on_hold(HoldReason::StorageDepositReserve, &contract);
			per_contract.insert(addr, (total, Self::recorded_native(&contract)));
		}

		let deletion_queue: BTreeMap<u32, DeletionQueueItem<T>> =
			legacy::DeletionQueue::<T>::iter_keys()
				.filter_map(|key| match Self::legacy_trie_id(key) {
					Some(trie_id) => {
						Some((key, DeletionQueueItem::new(trie_id, Self::zero_account())))
					},
					None => DeletionQueue::<T>::get(key).map(|item| (key, item)),
				})
				.collect();

		Ok((per_owner, swap_code, code_hold, per_contract, deletion_queue).encode())
	}

	/// Checks the deposits and every recorded deletion-queue slot.
	///
	/// Without PGAS support phases 1 and 2 do not run, so only the slots are checked.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(prev: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		use crate::deposit_payment::Deposit;

		let (per_owner, swap_code, code_hold, per_contract, deletion_queue) =
			<(
				BTreeMap<T::AccountId, BalanceOf<T>>,
				bool,
				BalanceOf<T>,
				BTreeMap<H160, (BalanceOf<T>, BalanceOf<T>)>,
				BTreeMap<u32, DeletionQueueItem<T>>,
			)>::decode(&mut &prev[..])
			.expect("Failed to decode pre_upgrade state");

		if T::Deposit::SUPPORTS_PGAS {
			Self::check_deposits(per_owner, swap_code, code_hold, per_contract)?;
		}

		for (key, expected) in deletion_queue {
			let got = DeletionQueue::<T>::get(key);
			if got.as_ref() != Some(&expected) {
				log::error!(
					target: LOG_TARGET,
					"v4: DeletionQueue[{key}] = {got:?}, expected {expected:?}",
				);
				return Err("v4: DeletionQueue entry does not match the expected item".into());
			}
		}
		Ok(())
	}
}

/// The storage items v4 reads or writes and the layouts of their values, as the chain holds them
/// when v4 runs. [`legacy`](layout::legacy) has the layout of `DeletionQueue` before v4.
mod layout {
	use crate::{AccountIdOf, BalanceOf, Config, Pallet};
	use codec::{Decode, Encode};
	use frame_support::{
		BoundedVec, DebugNoBound, Identity, PartialEqNoBound, Twox64Concat,
		pallet_prelude::{ConstU32, ValueQuery},
		storage_alias,
	};
	use sp_core::{H160, H256};

	/// Code hash to the data about the uploaded code.
	#[storage_alias]
	pub type CodeInfoOf<T: Config> = StorageMap<Pallet<T>, Identity, H256, CodeInfo<T>>;

	/// Address to the data of a contract or an externally owned account.
	#[storage_alias]
	pub type AccountInfoOf<T: Config> = StorageMap<Pallet<T>, Identity, H160, AccountInfo<T>>;

	/// `(holder, payer)` to the native deposit `payer` paid into a hold on `holder`.
	#[storage_alias]
	pub type NativeDepositOf<T: Config> = StorageDoubleMap<
		Pallet<T>,
		Identity,
		AccountIdOf<T>,
		Identity,
		AccountIdOf<T>,
		BalanceOf<T>,
		ValueQuery,
	>;

	/// Terminated contracts that await cleanup, in the layout v4 writes.
	#[storage_alias]
	pub type DeletionQueue<T: Config> =
		StorageMap<Pallet<T>, Twox64Concat, u32, DeletionQueueItem<T>>;

	/// The id of a contract's child trie.
	pub type TrieId = BoundedVec<u8, ConstU32<128>>;

	/// Whether code is PVM or EVM bytecode.
	#[derive(Encode, Decode)]
	pub enum BytecodeType {
		Pvm,
		Evm,
	}

	/// The value of [`CodeInfoOf`].
	#[derive(Encode, Decode)]
	pub struct CodeInfo<T: Config> {
		pub owner: AccountIdOf<T>,
		#[codec(compact)]
		pub deposit: BalanceOf<T>,
		#[codec(compact)]
		pub refcount: u64,
		pub code_len: u32,
		pub code_type: BytecodeType,
		pub behaviour_version: u32,
	}

	/// The value of [`AccountInfoOf`].
	#[derive(Encode, Decode)]
	pub struct AccountInfo<T: Config> {
		pub account_type: AccountType<T>,
		pub dust: u32,
	}

	/// What kind of account an [`AccountInfo`] describes.
	#[derive(Encode, Decode)]
	pub enum AccountType<T: Config> {
		Contract(ContractInfo<T>),
		EOA,
		DelegatedEOA {
			delegate_target: Option<H160>,
			contract_info: ContractInfo<T>,
			payer: Option<AccountIdOf<T>>,
		},
	}

	/// The contract data inside an [`AccountType`].
	#[derive(Encode, Decode)]
	pub struct ContractInfo<T: Config> {
		pub trie_id: TrieId,
		pub code_hash: H256,
		pub storage_bytes: u32,
		pub storage_items: u32,
		pub storage_byte_deposit: BalanceOf<T>,
		pub storage_item_deposit: BalanceOf<T>,
		pub storage_base_deposit: BalanceOf<T>,
		pub immutable_data_len: u32,
	}

	/// The value of [`DeletionQueue`].
	#[derive(Encode, Decode, PartialEqNoBound, DebugNoBound)]
	pub struct DeletionQueueItem<T: Config> {
		pub trie_id: TrieId,
		pub account_id: AccountIdOf<T>,
	}

	impl<T: Config> DeletionQueueItem<T> {
		/// The item for `trie_id` and `account_id`.
		pub fn new(trie_id: TrieId, account_id: AccountIdOf<T>) -> Self {
			Self { trie_id, account_id }
		}
	}

	/// `DeletionQueue` in the layout before v4.
	pub mod legacy {
		use super::TrieId;
		use crate::{Config, Pallet};
		use frame_support::{Twox64Concat, storage_alias};

		/// The slots of [`super::DeletionQueue`] in the layout before v4: a bare [`TrieId`] with
		/// no contract account. Phase 3 rewrites each slot in the layout v4 writes.
		#[storage_alias]
		pub type DeletionQueue<T: Config> = StorageMap<Pallet<T>, Twox64Concat, u32, TrieId>;
	}
}

impl<T: Config> Unchecked<T> {
	/// The weight of the most expensive iteration, which a block must have room for.
	fn required_weight() -> frame_support::weights::Weight {
		let first = Self::iteration_weight(&None);
		[
			<T as Config>::WeightInfo::v4_account_step(),
			<T as Config>::WeightInfo::v4_row_step(),
			<T as Config>::WeightInfo::v4_swap_step(),
			<T as Config>::WeightInfo::v4_deletion_queue_step(),
		]
		.into_iter()
		.fold(first, |max, weight| max.max(weight))
	}

	/// The weight of the next iteration from `cursor`.
	///
	/// The first iteration also decides between rebuilding and reconciling the code deposits,
	/// which takes three reads, before it does the first code entry.
	fn iteration_weight(cursor: &Option<CursorOf<T>>) -> frame_support::weights::Weight {
		match cursor {
			None => <T as Config>::WeightInfo::v4_code_upload_step()
				.saturating_add(T::DbWeight::get().reads(3)),
			Some(Cursor::CodeUpload(_)) => <T as Config>::WeightInfo::v4_code_upload_step(),
			Some(Cursor::Contract(_)) => <T as Config>::WeightInfo::v4_account_step(),
			Some(Cursor::CodeRows(sum)) | Some(Cursor::ContractRows(_, sum)) if sum.complete => {
				<T as Config>::WeightInfo::v4_swap_step()
			},
			Some(Cursor::CodeRows(_)) | Some(Cursor::ContractRows(..)) => {
				<T as Config>::WeightInfo::v4_row_step()
			},
			Some(Cursor::DeletionQueue(_)) => <T as Config>::WeightInfo::v4_deletion_queue_step(),
		}
	}

	/// Sum of the [`NativeDepositOf`] rows recorded against `holder`. Reads every row, so it is
	/// only for `try-runtime` checks and tests, never for a migration step.
	#[cfg(any(feature = "try-runtime", test))]
	fn recorded_native(holder: &T::AccountId) -> BalanceOf<T> {
		NativeDepositOf::<T>::iter_prefix_values(holder)
			.fold(BalanceOf::<T>::zero(), |sum, v| sum.saturating_add(v))
	}

	/// The deposit half of `post_upgrade`: every holder v4 visited holds exactly the native its
	/// rows owe and the same total as before, and no holder was left unvisited.
	///
	/// - The pallet account's rows are those phase 1 rebuilt from [`CodeInfoOf`] alone or, when it
	///   swapped the unrecorded native, the rows it found.
	/// - `remove_code` refunds the pallet account's rows from the native hold with
	///   `Precision::Exact`. After a swap the native hold is exactly the rows; a skipped swap
	///   leaves more.
	/// - Only the unrecorded part of a contract's deposit is swapped, so the native that stays is
	///   what its rows owe. A skipped swap leaves more.
	/// - Every account that can hold a storage deposit was visited.
	/// - Rows exist only on holders v4 visited, the pallet account, and terminated contracts
	///   awaiting deletion.
	#[cfg(feature = "try-runtime")]
	fn check_deposits(
		per_owner: BTreeMap<T::AccountId, BalanceOf<T>>,
		swap_code: bool,
		code_hold: BalanceOf<T>,
		per_contract: BTreeMap<H160, (BalanceOf<T>, BalanceOf<T>)>,
	) -> Result<(), sp_runtime::TryRuntimeError> {
		let pallet_account = Pallet::<T>::account_id();
		for (owner, got) in NativeDepositOf::<T>::iter_prefix(&pallet_account) {
			if !per_owner.contains_key(&owner) {
				log::error!(
					target: LOG_TARGET,
					"v4: NativeDepositOf[pallet][{owner:?}] = {got:?} left without code in CodeInfoOf",
				);
				return Err("v4: pallet-account NativeDepositOf row left without code".into());
			}
		}
		for (owner, expected) in per_owner {
			let got = NativeDepositOf::<T>::get(&pallet_account, &owner);
			if got != expected {
				log::error!(
					target: LOG_TARGET,
					"v4: NativeDepositOf[pallet][{owner:?}] = {got:?}, expected {expected:?}",
				);
				return Err("v4: pallet-account NativeDepositOf row does not match".into());
			}
		}
		{
			use frame_support::traits::fungible::InspectHold;

			let reason = HoldReason::CodeUploadDepositReserve;
			let total = T::Deposit::total_on_hold(reason, &pallet_account);
			if total != code_hold {
				log::error!(
					target: LOG_TARGET,
					"v4: pallet account code deposits changed: {total:?} != pre-migration {code_hold:?}",
				);
				return Err("v4: pallet account code deposits changed".into());
			}
			let credited = Self::recorded_native(&pallet_account);
			let native = T::Currency::balance_on_hold(&reason.into(), &pallet_account);
			if credited > native || (swap_code && credited != native) {
				log::error!(
					target: LOG_TARGET,
					"v4: pallet account credits {credited:?} native code deposits but holds {native:?}",
				);
				return Err("v4: pallet account native code deposits do not match its rows".into());
			}
		}

		for (addr, (expected, owed_native)) in &per_contract {
			let (expected, owed_native) = (*expected, *owed_native);
			use frame_support::traits::fungible::InspectHold;

			let contract = T::AddressMapper::to_account_id(&addr);
			let total = T::Deposit::total_on_hold(HoldReason::StorageDepositReserve, &contract);
			if total != expected {
				log::error!(
					target: LOG_TARGET,
					"v4: contract {addr:?} total_on_hold changed: {total:?} != pre-migration {expected:?}",
				);
				return Err("v4: contract total_on_hold changed".into());
			}
			let rows = Self::recorded_native(&contract);
			if rows != owed_native {
				log::error!(
					target: LOG_TARGET,
					"v4: contract {addr:?} NativeDepositOf rows changed: {rows:?} != {owed_native:?}",
				);
				return Err("v4: contract NativeDepositOf rows changed".into());
			}
			let native =
				T::Currency::balance_on_hold(&HoldReason::StorageDepositReserve.into(), &contract);
			if native != owed_native {
				log::error!(
					target: LOG_TARGET,
					"v4: contract {addr:?} native hold {native:?} != recorded native {owed_native:?}",
				);
				return Err(
					"v4: contract native hold does not match its NativeDepositOf rows".into()
				);
			}
		}

		for (addr, info) in AccountInfoOf::<T>::iter() {
			if !matches!(info.account_type, AccountType::EOA) && !per_contract.contains_key(&addr) {
				log::error!(target: LOG_TARGET, "v4: account {addr:?} was not visited");
				return Err("v4: account with a storage deposit was not visited".into());
			}
		}
		let visited: BTreeSet<T::AccountId> = per_contract
			.keys()
			.map(T::AddressMapper::to_account_id)
			.chain(DeletionQueue::<T>::iter_values().map(|item| item.account_id))
			.chain(core::iter::once(pallet_account))
			.collect();
		for (holder, _, _) in NativeDepositOf::<T>::iter() {
			if !visited.contains(&holder) {
				log::error!(target: LOG_TARGET, "v4: NativeDepositOf rows on unvisited {holder:?}");
				return Err("v4: NativeDepositOf rows on an account v4 did not visit".into());
			}
		}
		Ok(())
	}

	/// PGAS the pallet account holds under `CodeUploadDepositReserve`, i.e. code deposits that
	/// were paid in PGAS.
	fn pgas_code_deposits() -> BalanceOf<T> {
		use frame_support::traits::fungible::InspectHold;

		let reason = HoldReason::CodeUploadDepositReserve;
		let pallet_account = Pallet::<T>::account_id();
		let native = T::Currency::balance_on_hold(&reason.into(), &pallet_account);
		T::Deposit::total_on_hold(reason, &pallet_account).saturating_sub(native)
	}

	/// Whether phase 1 has to reconcile the pallet account's code deposits instead of rebuilding
	/// their rows from [`CodeInfoOf`].
	///
	/// Rebuilding is only right when every code deposit was paid in native and none has a row yet,
	/// which is the case until `PGasDeposit` is enabled.
	fn code_deposits_need_reconcile() -> bool {
		!Self::pgas_code_deposits().is_zero() ||
			NativeDepositOf::<T>::iter_key_prefix(&Pallet::<T>::account_id())
				.next()
				.is_some()
	}

	/// Run a single iteration of the migration's inner loop, returning the next cursor or
	/// `None` if the migration is complete.
	fn step_once(cursor: Option<CursorOf<T>>) -> Option<CursorOf<T>> {
		// Without PGAS support phases 1 and 2 are no-ops, so skip straight to phase 3.
		if !T::Deposit::SUPPORTS_PGAS {
			return match cursor {
				Some(Cursor::DeletionQueue(last)) => {
					Self::step_3_deletion_queue(last).map(|next| Cursor::DeletionQueue(Some(next)))
				},
				_ => Some(Cursor::DeletionQueue(None)),
			};
		}

		match cursor {
			None if Self::code_deposits_need_reconcile() => Some(Cursor::CodeRows(RowSum::new())),
			None => Self::step_1_code_upload(None),
			Some(Cursor::CodeUpload(last)) => Self::step_1_code_upload(Some(last)),
			Some(Cursor::CodeRows(sum)) => Some(
				match Self::reconcile_once(
					HoldReason::CodeUploadDepositReserve,
					&Pallet::<T>::account_id(),
					sum,
				) {
					Some(sum) => Cursor::CodeRows(sum),
					None => Cursor::Contract(None),
				},
			),
			Some(Cursor::Contract(last)) => Some(Self::step_2_account(last)),
			Some(Cursor::ContractRows(address, sum)) => Some(
				match Self::reconcile_once(
					HoldReason::StorageDepositReserve,
					&T::AddressMapper::to_account_id(&address),
					sum,
				) {
					Some(sum) => Cursor::ContractRows(address, sum),
					None => Cursor::Contract(Some(address)),
				},
			),
			Some(Cursor::DeletionQueue(last)) => {
				Self::step_3_deletion_queue(last).map(|next| Cursor::DeletionQueue(Some(next)))
			},
		}
	}

	/// One reconcile iteration for `who`'s `reason` hold: sum the next [`NativeDepositOf`] row
	/// into `sum`, or once none is left, swap. Returns the sum to continue with, or `None` once
	/// the swap is done.
	pub fn reconcile_once(
		reason: HoldReason,
		who: &T::AccountId,
		mut sum: RowSum<T::AccountId, BalanceOf<T>>,
	) -> Option<RowSum<T::AccountId, BalanceOf<T>>> {
		if sum.complete {
			Self::swap_unrecorded_native(reason, who, sum.owed);
			return None;
		}

		let mut rows = match &sum.last_payer {
			Some(last) => NativeDepositOf::<T>::iter_prefix_from(
				who,
				NativeDepositOf::<T>::hashed_key_for(who, last),
			),
			None => NativeDepositOf::<T>::iter_prefix(who),
		};
		match rows.next() {
			Some((payer, amount)) => {
				sum.owed = sum.owed.saturating_add(amount);
				sum.last_payer = Some(payer);
			},
			None => sum.complete = true,
		}
		Some(sum)
	}

	/// Swap the part of `who`'s native hold under `reason` that `owed_native`, the sum of its
	/// [`NativeDepositOf`] rows, does not account for to PGAS.
	///
	/// The rows were written by `PGasDeposit` for native paid after it was enabled, and
	/// `refund_on_hold` refunds them from the native hold with `Precision::Exact`; swapping that
	/// native would leave those payers unable to be refunded. A failed swap rolls back and is
	/// logged, leaving `who` on native; `post_upgrade` reports it.
	pub fn swap_unrecorded_native(
		reason: HoldReason,
		who: &T::AccountId,
		owed_native: BalanceOf<T>,
	) {
		use frame_support::traits::fungible::InspectHold;

		let held = T::Currency::balance_on_hold(&reason.into(), who);
		if owed_native > held {
			log::warn!(
				target: LOG_TARGET,
				"v4: {who:?} records {owed_native:?} native owed under {reason:?} but holds {held:?}",
			);
		}
		let to_swap = held.saturating_sub(owed_native);
		if let Err(err) = T::Deposit::migrate_native_to_pgas(reason, who, to_swap) {
			log::error!(
				target: LOG_TARGET,
				"v4: failed to migrate native -> PGAS {reason:?} deposit of {who:?}: {err:?}",
			);
		}
	}

	/// Phase 1: credit the next `CodeInfoOf` entry's owner in [`NativeDepositOf`]. Returns
	/// `Some(Cursor::Contract(None))` when phase 1 is exhausted.
	pub fn step_1_code_upload(last: Option<H256>) -> Option<CursorOf<T>> {
		let mut iter = match last {
			Some(last) => CodeInfoOf::<T>::iter_from(CodeInfoOf::<T>::hashed_key_for(last)),
			None => CodeInfoOf::<T>::iter(),
		};

		let Some((hash, info)) = iter.next() else { return Some(Cursor::Contract(None)) };

		let pallet_account = Pallet::<T>::account_id();
		NativeDepositOf::<T>::mutate(&pallet_account, &info.owner, |entitlement| {
			*entitlement = entitlement.saturating_add(info.deposit);
		});
		Some(Cursor::CodeUpload(hash))
	}

	/// Phase 2: move to the next account after `last`. A contract or delegated account continues
	/// with its rows, anything else is skipped. Returns phase 3 once there are no accounts left.
	pub fn step_2_account(last: Option<H160>) -> CursorOf<T> {
		let mut iter = match last {
			Some(last) => AccountInfoOf::<T>::iter_from(AccountInfoOf::<T>::hashed_key_for(last)),
			None => AccountInfoOf::<T>::iter(),
		};

		let Some((addr, info)) = iter.next() else { return Cursor::DeletionQueue(None) };
		if matches!(info.account_type, AccountType::EOA) {
			Cursor::Contract(Some(addr))
		} else {
			Cursor::ContractRows(addr, RowSum::new())
		}
	}

	/// Phase 3: rewrite the next [`DeletionQueue`] slot from the old `TrieId`-only layout
	/// into the new [`DeletionQueueItem`] format. Pre-v4 entries had no [`NativeDepositOf`]
	/// rows, so the recorded `account_id` is a zero placeholder; phase 1 of the deletion
	/// processor will clear an empty prefix on it. Slots already in the new format are left
	/// unchanged. Returns `None` when phase 3 finishes.
	///
	/// The legacy and the new layout share their slots: the insert overwrites the legacy value
	/// with the new encoding.
	pub fn step_3_deletion_queue(last: Option<u32>) -> Option<u32> {
		let mut keys = match last {
			Some(last) => legacy::DeletionQueue::<T>::iter_keys_from(
				legacy::DeletionQueue::<T>::hashed_key_for(last),
			),
			None => legacy::DeletionQueue::<T>::iter_keys(),
		};

		let key = keys.next()?;
		if let Some(trie_id) = Self::legacy_trie_id(key) {
			DeletionQueue::<T>::insert(
				key,
				DeletionQueueItem::<T>::new(trie_id, Self::zero_account()),
			);
		}
		Some(key)
	}

	/// The [`TrieId`] stored at `DeletionQueue[key]` if the slot is still in the legacy layout,
	/// or `None` if it is already a [`DeletionQueueItem`] (or holds neither).
	///
	/// The value is decoded with `decode_all`. A plain `decode` as `TrieId` accepts a new-format
	/// item and drops its trailing account. The layouts cannot be confused: a legacy value is
	/// one `AccountId` short of a `DeletionQueueItem`, and a `DeletionQueueItem` leaves the
	/// account bytes over when decoded as a `TrieId`.
	fn legacy_trie_id(key: u32) -> Option<TrieId> {
		let raw =
			frame_support::storage::unhashed::get_raw(&DeletionQueue::<T>::hashed_key_for(key))?;
		if DeletionQueueItem::<T>::decode_all(&mut &raw[..]).is_ok() {
			return None;
		}
		let trie_id = TrieId::decode_all(&mut &raw[..]);
		if trie_id.is_err() {
			log::error!(target: LOG_TARGET, "v4: DeletionQueue[{key}] decodes in neither layout");
		}
		trie_id.ok()
	}

	/// The placeholder account recorded for legacy deletion-queue entries.
	fn zero_account() -> T::AccountId {
		T::AccountId::decode(&mut TrailingZeroInput::zeroes())
			.expect("zero input decodes to a valid AccountId; qed")
	}
}

#[cfg(test)]
impl<T: Config> Unchecked<T> {
	/// Drive the migration to completion. Test helper.
	pub fn run_to_completion() {
		let mut cursor: Option<CursorOf<T>> = None;
		let mut meter = WeightMeter::new();
		while let Ok(Some(next)) = <Self as UncheckedSteppedMigration>::step(cursor, &mut meter) {
			cursor = Some(next);
		}
	}
}

#[cfg(any(feature = "runtime-benchmarks", test))]
impl<T: Config> Unchecked<T> {
	/// Remove every code entry v4 would visit. Test/benchmark helper.
	pub fn clear_code_infos() {
		let _ = CodeInfoOf::<T>::clear(u32::MAX, None);
	}

	/// Store unused PVM code of `owner` that paid `deposit`, as v4 finds it. Test/benchmark
	/// helper.
	pub fn insert_code_info(code_hash: H256, owner: T::AccountId, deposit: BalanceOf<T>) {
		CodeInfoOf::<T>::insert(
			code_hash,
			layout::CodeInfo {
				owner,
				deposit,
				refcount: 0,
				code_len: 0,
				code_type: layout::BytecodeType::Pvm,
				behaviour_version: 0,
			},
		);
	}

	/// Remove every account v4 would visit. Test/benchmark helper.
	pub fn clear_accounts() {
		let _ = AccountInfoOf::<T>::clear(u32::MAX, None);
	}

	/// Store a contract at `address` running `code_hash` with no storage, as v4 finds it.
	/// Test/benchmark helper.
	pub fn insert_contract(address: H160, code_hash: H256) {
		AccountInfoOf::<T>::insert(
			address,
			layout::AccountInfo {
				account_type: AccountType::Contract(Self::empty_contract_info(code_hash)),
				dust: 0,
			},
		);
	}

	/// Contract data of a contract running `code_hash` with no storage. The trie id has the
	/// length of a real one.
	fn empty_contract_info(code_hash: H256) -> layout::ContractInfo<T> {
		layout::ContractInfo {
			trie_id: TrieId::truncate_from(alloc::vec![0; 32]),
			code_hash,
			storage_bytes: 0,
			storage_items: 0,
			storage_byte_deposit: Zero::zero(),
			storage_item_deposit: Zero::zero(),
			storage_base_deposit: Zero::zero(),
			immutable_data_len: 0,
		}
	}

	/// Record that `payer` paid `amount` in native into a hold on `holder`. Test/benchmark helper.
	pub fn insert_native_deposit(
		holder: &T::AccountId,
		payer: &T::AccountId,
		amount: BalanceOf<T>,
	) {
		NativeDepositOf::<T>::insert(holder, payer, amount);
	}

	/// The native `payer` paid into a hold on `holder`. Test/benchmark helper.
	pub fn native_deposit(holder: &T::AccountId, payer: &T::AccountId) -> BalanceOf<T> {
		NativeDepositOf::<T>::get(holder, payer)
	}

	/// Whether the deletion-queue slot `key` holds an item in the layout v4 writes.
	/// Test/benchmark helper.
	pub fn has_deletion_queue_item(key: u32) -> bool {
		DeletionQueue::<T>::get(key).is_some()
	}

	/// Remove every deletion-queue slot, in either layout. Test/benchmark helper.
	pub fn clear_deletion_queue() {
		let _ = legacy::DeletionQueue::<T>::clear(u32::MAX, None);
	}

	/// Store `trie_id` at deletion-queue slot `key` in the layout before v4. Test/benchmark
	/// helper.
	pub fn insert_legacy_deletion_queue_item(key: u32, trie_id: TrieId) {
		legacy::DeletionQueue::<T>::insert(key, trie_id);
	}

	/// The value at deletion-queue slot `key` decoded as a bare trie id. Test/benchmark helper.
	///
	/// The decode is not exhaustive: a slot in the layout v4 writes also returns `Some`, with the
	/// account bytes dropped. Callers use it on slots in the layout before v4 only.
	pub fn legacy_deletion_queue_item(key: u32) -> Option<TrieId> {
		legacy::DeletionQueue::<T>::get(key)
	}
}

#[cfg(test)]
mod layout_tests;

#[cfg(test)]
mod tests;
