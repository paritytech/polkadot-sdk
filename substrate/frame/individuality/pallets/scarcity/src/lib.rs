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

//! # Scarcity Pallet
//!
//! `indiv-pallet-scarcity` defines NFT collections and item definitions, then mints instances using
//! a coinage-style ownership model: each purse key can hold at most one NFT. The pallet knows
//! ownership, supply, metadata, and deposits; it knows nothing about what an item means. Item
//! semantics and access-control policy can live in a higher-level runtime pallet or collection
//! contract. At this storage layer the collection owner has full control over its definitions,
//! metadata, and live instances, including force-transfer and force-burn. A runtime exposes the
//! pallet to `pallet-revive` contracts through `indiv-precompile-scarcity`.
//!
//! Purse keys are coinage-style receiving addresses, not identities: the pallet applies no
//! destination consent. Any collection owner can mint into, or force-transfer an instance to,
//! any empty purse key, and because each key holds at most one NFT, an unsolicited instance
//! blocks that key from receiving anything else until its holder burns it or transfers it away.
//! Holders should treat purse keys as disposable, minting to fresh keys they control, and
//! runtimes or contracts that need receive-consent or long-lived well-known destinations must
//! enforce that policy above this storage layer.
//!
//! A contract is the exception to the one-NFT rule. [`Config::ContractAccounts`] decides
//! which accounts are contracts. An instance that arrives at one is stored in [`ContractNfts`],
//! keyed by the contract, the collection and the instance, so a contract holds any number and an
//! unsolicited instance blocks nothing. Every other account is a purse key, including a contract
//! whose constructor still runs (see [`ContractAccounts::is_contract`]). An arriving instance does
//! not record its sender, so a contract that credits senders records the claimant while the
//! claimant still holds the instance.
//!
//! One aggregate consideration ticket backs all state of a collection. This keeps an ownership
//! handoff constant-time without constraining the runtime to fungible balance holds. Ownership
//! moves by nomination and then claim, so the successor can reject an unwanted or unaffordable
//! collection.
//!
//! Cleanup proceeds from leaves to roots so every call remains bounded. The collection owner
//! force-burns live instances (or holders burn their own), removes item metadata, deletes empty
//! item definitions, removes collection metadata, and finally deletes the empty collection.
//! Instance metadata is bounded and removed automatically on burn. Allocated identifiers are
//! never reused.
//!
//! Collection metadata supplies defaults inherited by every item definition, and item metadata
//! supplies defaults shared by every instance minted from that definition. A minted instance may
//! override either scope without affecting other instances.
//!
//! Keys and values are bounded raw bytes. Numeric metadata is a convention rather than a pallet
//! type: games should use SCALE-encoded `u128` values when they need a shared numeric convention,
//! and must decode and validate those bytes themselves.
//!
//! Transfers are feeless when authorized through the [`AsScarcity`](extension::AsScarcity)
//! transaction extension. Their transaction priority is the time since the NFT last moved or was
//! pledged, capped by the runtime. Moving an NFT consumes it from the old purse key and places it
//! at the new one. Each authorization names the permanent instance and its current state nonce. The
//! state nonce invalidates an authorization whenever that instance moves, including
//! collection-owner force-transfers away from and back to the same purse. Following Coinage's purse
//! model, [`AsScarcity`](extension::AsScarcity) replaces the signed origin before ordinary account
//! checks, so an NFT-only purse does not need a System account. Failed dispatch restores the NFT at
//! the next state nonce and locks the purse key, which retires the transaction that failed; see the
//! [replay rules](extension#replay).
//!
//! Each instance carries [`Config::MaximumMoves`] feeless moves, spends one per transfer, and any
//! paid move refills them, like Coinage's `MaximumAge` for coins. The holder refills it with
//! [`transfer_by_holder`](Pallet::transfer_by_holder), which the purse key signs and pays for.
//!
//! A holder can [`pledge`](Pallet::pledge) an instance to another account until a time it picks,
//! at most [`Config::MaxPledgeDuration`] ahead. The instance stays at the holder's key. Until that
//! time the holder cannot move or burn it, and only the pledgee can end the pledge: it seizes the
//! instance into an empty purse key or a contract with [`Pallet::do_seize`], or it gives it up with
//! [`Pallet::do_release`]. The holder has no revoke. A fee-less pledge spends a feeless move, and a
//! seize refills the budget like any paid move. The collection owner's force powers ignore
//! pledges, and every move clears one.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub use pallet::*;

/// Runtime-only integration for minting an NFT without instance-scoped storage deposits.
///
/// Implementations still enforce all collection, item, supply, and ownership invariants. The
/// calling runtime pallet is responsible for bounding depositless state growth through some
/// other scarce resource or protocol rule.
pub trait MintWithoutDeposit<AccountId> {
	/// Bounded metadata key accepted by the implementation.
	type MetadataKey;
	/// Bounded metadata value accepted by the implementation.
	type MetadataValue;

	/// Mint an instance and its initial metadata without storage deposits.
	fn mint_without_deposit(
		collection: CollectionId,
		item: ItemIndex,
		to: AccountId,
		metadata: alloc::vec::Vec<(Self::MetadataKey, Self::MetadataValue)>,
	) -> Result<InstanceId, sp_runtime::DispatchError>;

	/// Weight the implementation spends on runtime hooks its caller cannot see, for a mint
	/// carrying `pairs` metadata entries. A caller adds this to its own benchmarked weight, and
	/// undercharges by whatever the runtime wired behind the mint if it does not.
	///
	/// `pairs` is needed because the metadata policy runs once per entry, so a caller that mints
	/// with metadata pays for validation a caller minting without it does not.
	///
	/// A caller whose own benchmark mints against a runtime with those hooks wired measures
	/// them too, so regenerating its weights double-counts this.
	fn mint_hook_weight(pairs: u32) -> frame_support::weights::Weight;

	/// Makes `to` the costliest mint destination, for a caller's benchmark.
	#[cfg(feature = "runtime-benchmarks")]
	fn set_worst_case_destination(to: &AccountId);
}

/// Read-only view of a collection for runtime pallets that gate work on collection state
/// without depending on this pallet's `Config`.
pub trait InspectCollection<AccountId> {
	/// The account that may perform collection-owner-authorized operations, or `None` if the
	/// collection does not exist.
	fn collection_owner(collection: CollectionId) -> Option<AccountId>;

	/// The next item index the collection would allocate and its current number of item
	/// definitions, from one backend read, or `None` if the collection does not exist.
	/// Every allocated item index is below the next index, though deleted ones no longer
	/// resolve; deletions decrement the count but never the next index.
	fn item_draw_bounds(collection: CollectionId) -> Option<(ItemIndex, u32)>;

	/// Whether an item definition currently exists in the collection.
	/// Deleted indexes stay below the next item index forever, so backends must answer
	/// from their live item set, not from the allocation counter.
	fn item_exists(collection: CollectionId, item: ItemIndex) -> bool;
}

/// Notified when a collection is deleted, so runtime pallets can drop cross-pallet state keyed
/// by the collection without this pallet depending on theirs.
///
/// The handler runs inside `delete_collection` and must not fail; its weight is added to that
/// call through [`Self::on_delete_weight`], so an under-report undercharges the deletion.
pub trait OnCollectionDeleted {
	/// Runs after the collection record is removed. Deleted identifiers are never reused, so the
	/// cleanup is final.
	fn on_collection_deleted(collection: CollectionId);

	/// Worst-case weight of one [`Self::on_collection_deleted`], added to `delete_collection`.
	///
	/// Benchmarks run against a runtime that wires a real handler measure the handler inside
	/// `WeightInfo::delete_collection`, which the annotation then adds again. Regenerating
	/// weights therefore double-counts this unless the benchmark runs with
	/// `OnCollectionDeleted = ()`.
	fn on_delete_weight() -> frame_support::weights::Weight;
}

impl OnCollectionDeleted for () {
	fn on_collection_deleted(_collection: CollectionId) {}

	fn on_delete_weight() -> frame_support::weights::Weight {
		frame_support::weights::Weight::zero()
	}
}

/// Notified when a collection changes owner, so other pallets can drop state the previous owner
/// authorized without this pallet depending on theirs.
///
/// The handler runs inside `claim_collection_ownership` and must not fail. That call charges
/// [`Self::on_owner_change_weight`], so an under-report undercharges the handover.
pub trait OnCollectionOwnerChanged {
	/// Runs after the collection record holds the new owner.
	fn on_collection_owner_changed(collection: CollectionId);

	/// Worst-case weight of one [`Self::on_collection_owner_changed`], added to
	/// `claim_collection_ownership`.
	///
	/// A benchmark that runs a real handler measures it inside
	/// `WeightInfo::claim_collection_ownership`, which the annotation adds again. Regenerate
	/// weights with `OnCollectionOwnerChanged = ()` to avoid the double count.
	fn on_owner_change_weight() -> frame_support::weights::Weight;
}

impl OnCollectionOwnerChanged for () {
	fn on_collection_owner_changed(_collection: CollectionId) {}

	fn on_owner_change_weight() -> frame_support::weights::Weight {
		frame_support::weights::Weight::zero()
	}
}

/// Notified when an instance arrives at a purse key, so a runtime can make that key addressable
/// to its contract environment without this pallet depending on that environment.
///
/// A purse key needs no `system::Account` entry, so a runtime that registers addresses on
/// account creation never sees one. The handler runs inside the call that occupies the key and
/// must not fail; its weight is added through [`Self::on_purse_occupied_weight`], so an
/// under-report undercharges that call.
///
/// Every path that gives a key an instance notifies: mints and both moves. A holder that reached
/// its key by transfer is otherwise unregistered, and an address derived from an unregistered key
/// does not resolve back to it, so a caller reading a holder address gets one that names a
/// different account.
pub trait OnPurseOccupied<AccountId> {
	/// Runs after the instance is recorded against `purse`.
	fn on_purse_occupied(purse: &AccountId);

	/// Worst-case weight of one [`Self::on_purse_occupied`]. Every entry that occupies a key
	/// adds it: the extrinsic through its annotation, callers of
	/// [`MintWithoutDeposit`] through `mint_hook_weight`, and a
	/// precompile calling a pallet entry directly, where no annotation applies. The extrinsics
	/// and precompile refund it for a contract destination.
	///
	/// Benchmarks run against a runtime that wires a real handler measure the handler inside
	/// `WeightInfo::mint`, `WeightInfo::transfer` and `WeightInfo::force_transfer`, which each
	/// annotation then adds again. Regenerating weights double-counts all three unless the
	/// benchmark runs with `OnPurseOccupied = ()`.
	fn on_purse_occupied_weight() -> frame_support::weights::Weight;
}

impl<AccountId> OnPurseOccupied<AccountId> for () {
	fn on_purse_occupied(_purse: &AccountId) {}

	fn on_purse_occupied_weight() -> frame_support::weights::Weight {
		frame_support::weights::Weight::zero()
	}
}

/// Tells the pallet which accounts are contracts, so that a contract can hold more than one
/// instance.
///
/// The pallet asks only when an instance arrives, so a removed contract keeps what it received.
/// Benchmarks measure the check, so a runtime wires its real implementation for them too.
pub trait ContractAccounts<AccountId> {
	/// Whether `account` is a contract.
	///
	/// An implementation can answer false while a contract's constructor runs. The address then
	/// receives as a purse key: one instance at most, and none if it already holds one.
	fn is_contract(account: &AccountId) -> bool;

	/// Makes [`Self::is_contract`] true for `account`, so that a benchmark takes the contract
	/// branch.
	#[cfg(feature = "runtime-benchmarks")]
	fn set_contract(account: &AccountId);
}

impl<AccountId> ContractAccounts<AccountId> for () {
	fn is_contract(_account: &AccountId) -> bool {
		false
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn set_contract(_account: &AccountId) {}
}

/// Decides whether a metadata pair may be stored.
///
/// Metadata here is opaque bytes under opaque keys, and this pallet reserves no key for anything.
/// A runtime that also exposes its collections through an interface which types some keys, such as
/// an ERC-721 view where `name` is a `string`, states that rule here rather than at the interface.
/// Every write reaches one of the three per-scope setters, so this is the only place a rule holds
/// for all of them at once, including entries carried by `define_item`, `mint` and
/// [`MintWithoutDeposit`].
pub trait ValidateMetadata<Key, Value> {
	/// Runs before the pair is stored, on the value being written but not on a removal.
	fn validate(key: &Key, value: &Value) -> Result<(), sp_runtime::DispatchError>;

	/// Worst-case weight of validating `pairs` values, added to every call that writes metadata.
	///
	/// Benchmarks run against a runtime that wires a real policy measure it inside the metadata
	/// weights, which the annotations then add again. Regenerating weights therefore double-counts
	/// this unless the benchmark runs with `ValidateMetadata = ()`.
	fn validate_weight(pairs: u32) -> frame_support::weights::Weight;
}

impl<Key, Value> ValidateMetadata<Key, Value> for () {
	fn validate(_key: &Key, _value: &Value) -> Result<(), sp_runtime::DispatchError> {
		Ok(())
	}

	fn validate_weight(_pairs: u32) -> frame_support::weights::Weight {
		frame_support::weights::Weight::zero()
	}
}

#[cfg(feature = "runtime-benchmarks")]
pub trait BenchmarkHelper {
	/// Moves [`Config::UnixTime`] to `secs` since the UNIX epoch.
	fn set_unix_time(secs: u64);
}

#[cfg(feature = "runtime-benchmarks")]
impl BenchmarkHelper for () {
	fn set_unix_time(_secs: u64) {}
}

#[cfg(feature = "runtime-benchmarks")]
mod benchmarking;

#[cfg(test)]
mod mock;

#[cfg(test)]
mod tests;

pub mod extension;
pub mod migration;
pub mod runtime_api;
pub mod weights;

const LOG_TARGET: &str = "runtime::pallet-scarcity";

pub use weights::WeightInfo;

#[frame_support::pallet]
pub mod pallet {
	use crate::{
		weights::WeightInfo, ContractAccounts, OnCollectionDeleted, OnCollectionOwnerChanged,
		OnPurseOccupied, ValidateMetadata,
	};
	#[cfg(any(test, feature = "try-runtime"))]
	use alloc::collections::BTreeMap;
	use alloc::vec::Vec;
	use frame_support::{
		dispatch::PostDispatchInfo,
		pallet_prelude::*,
		traits::{tokens::Balance, Consideration, Footprint, IsSubType, UnixTime},
		transactional,
	};
	use frame_system::pallet_prelude::*;
	use indiv_support::weight_budget::OcwWeightBudget;
	#[cfg(any(test, feature = "try-runtime"))]
	use sp_runtime::TryRuntimeError;
	use sp_runtime::{
		traits::{CheckedAdd, CheckedSub, Convert, Zero},
		transaction_validity::TransactionPriority,
		ArithmeticError, DispatchError,
	};

	pub type CollectionId = u32;
	/// Index within a collection; `(CollectionId, ItemIndex)` names an item definition.
	pub type ItemIndex = u32;
	/// Permanent global serial, assigned at mint.
	pub type InstanceId = u64;
	pub type BalanceOf<T> = <T as Config>::Balance;
	pub type CollectionInfoOf<T> = CollectionInfo<
		<T as frame_system::Config>::AccountId,
		BalanceOf<T>,
		<T as Config>::Consideration,
	>;
	pub type MetadataKeyOf<T> = BoundedVec<u8, <T as Config>::MaxKeyLen>;
	pub type MetadataValueOf<T> = BoundedVec<u8, <T as Config>::MaxValueLen>;

	/// One stored metadata entry and the deposit backing it.
	#[derive(
		Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, TypeInfo, MaxEncodedLen,
	)]
	pub struct MetadataEntry<Value, Balance> {
		pub value: Value,
		/// Exact contribution to the collection's aggregate consideration.
		pub deposit: Balance,
	}

	/// Collection owner, ownership handoff, item allocation, and deposit accounting.
	#[derive(
		CloneNoBound,
		PartialEqNoBound,
		EqNoBound,
		DebugNoBound,
		Encode,
		Decode,
		DecodeWithMemTracking,
		TypeInfo,
		MaxEncodedLen,
	)]
	#[scale_info(skip_type_params(StorageConsideration))]
	pub struct CollectionInfo<AccountId, Balance, StorageConsideration>
	where
		AccountId: Member,
		Balance: Member,
		StorageConsideration: Member,
	{
		/// Only this account may perform collection-owner-authorized operations.
		pub owner: AccountId,
		/// Account nominated by `owner` to claim the collection.
		pub pending_owner: Option<AccountId>,
		/// The next item index to allocate, beginning at zero.
		pub next_item_index: ItemIndex,
		/// Number of item definitions which have not been deleted.
		pub item_count: u32,
		/// Number of collection-level metadata entries.
		pub metadata_count: u32,
		/// Exact deposit for the collection record itself.
		pub collection_deposit: Balance,
		/// Exact aggregate deposit represented by `consideration`.
		pub owner_deposit: Balance,
		/// Opaque consideration ticket backing `owner_deposit` on behalf of `owner`.
		pub consideration: StorageConsideration,
	}

	/// Whether instances of an item definition may move on their holder's authority.
	///
	/// Fixed when the item is defined and shared by every instance minted from it. The
	/// collection owner's `force_transfer` is a separate authority and ignores this.
	#[derive(
		Clone,
		Copy,
		PartialEq,
		Eq,
		Debug,
		Encode,
		Decode,
		DecodeWithMemTracking,
		TypeInfo,
		MaxEncodedLen,
	)]
	pub enum Transferability {
		/// The holder may move the instance to another purse key or contract.
		Transferable,
		/// The instance stays with the purse key or contract it was minted into.
		Soulbound,
	}

	/// The map that holds a live instance.
	#[derive(Clone, Copy, PartialEq, Eq, Debug)]
	pub enum Holding {
		/// [`NftsByOwner`], which holds at most one instance per key.
		Purse,
		/// [`ContractNfts`], which holds any number of instances per contract.
		Contract,
	}

	/// Immutable shared definition for every minted copy of an item.
	#[derive(
		CloneNoBound,
		PartialEqNoBound,
		EqNoBound,
		DebugNoBound,
		Encode,
		Decode,
		DecodeWithMemTracking,
		TypeInfo,
		MaxEncodedLen,
	)]
	pub struct ItemDefinition<Balance>
	where
		Balance: Member,
	{
		/// Number of instances ever minted from this definition; burns do not decrement it.
		pub supply: u32,
		/// Number of currently live instances; every burn decrements it.
		pub live_supply: u32,
		/// Number of item-level metadata entries.
		pub metadata_count: u32,
		/// Exact storage deposit included in the collection's aggregate consideration.
		pub deposit: Balance,
		/// Whether holders may move instances of this definition.
		pub transferability: Transferability,
	}

	/// A minted Scarcity instance.
	#[derive(
		Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, TypeInfo, MaxEncodedLen,
	)]
	pub struct Nft<AccountId> {
		pub instance: InstanceId,
		pub collection: CollectionId,
		pub item: ItemIndex,
		/// Unix seconds at mint.
		pub minted_at: u64,
		/// Unix seconds of the last move or pledge, and `minted_at` before the first.
		///
		/// The [`AsScarcity`](crate::extension::AsScarcity) extension derives rest-time priority
		/// from it.
		pub last_moved: u64,
		/// Monotonic ownership-state revision, incremented by every dispatch made under it.
		///
		/// An authorization names the nonce it was signed for, so each nonce authorizes one
		/// dispatch. An instance moved away and back returns at a later nonce, so no old
		/// authorization revives.
		pub state_nonce: u64,
		/// Feeless moves spent out of [`Config::MaximumMoves`].
		///
		/// [`Pallet::transfer`] adds one and a paid move resets it to zero. The
		/// [`AsScarcity`](crate::extension::AsScarcity) extension authorizes no transfer once the
		/// two are equal.
		pub moves: u16,
		/// The right of another account to take this instance, if one was granted.
		///
		/// A pledge has effect only before its `until`. Every move clears it.
		pub pledge: Option<Pledge<AccountId>>,
	}

	/// The NFT record as this runtime stores it.
	pub type NftOf<T> = Nft<<T as frame_system::Config>::AccountId>;

	/// The right of `pledgee` to seize or release an instance, granted by its holder.
	#[derive(
		Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, TypeInfo, MaxEncodedLen,
	)]
	pub struct Pledge<AccountId> {
		/// The only account that can seize or release the instance while the pledge has effect.
		pub pledgee: AccountId,
		/// Unix seconds at which the pledge stops having effect. The pledge has effect while the
		/// current time is below this value.
		pub until: u64,
	}

	/// Where a live instance is held.
	#[frame_support::stored]
	pub enum Location<AccountId> {
		/// The purse key holds the instance in [`NftsByOwner`].
		Purse(AccountId),
		/// The contract `holder` holds the instance in [`ContractNfts`].
		///
		/// A contract's instances are keyed by collection, so a lookup needs it.
		Contract { holder: AccountId, collection: CollectionId },
	}

	impl<AccountId> Location<AccountId> {
		/// The purse key or contract that holds the instance.
		pub fn holder(&self) -> &AccountId {
			match self {
				Self::Purse(holder) | Self::Contract { holder, .. } => holder,
			}
		}
	}

	/// Post-failure backoff lock for an NFT purse key.
	#[derive(
		Clone,
		Copy,
		PartialEq,
		Eq,
		Debug,
		Encode,
		Decode,
		DecodeWithMemTracking,
		TypeInfo,
		MaxEncodedLen,
	)]
	pub struct LockInfo {
		/// Number of consecutive failed purse-key dispatches.
		pub retries: u8,
		/// Unix timestamp (seconds) at which this lock expires.
		pub until: u64,
	}

	/// The next collection identifier to allocate.
	#[pallet::storage]
	pub type NextCollectionId<T> = StorageValue<_, CollectionId, ValueQuery>;

	/// Immutable item catalogues, grouped by their collection.
	#[pallet::storage]
	pub type Collections<T: Config> = StorageMap<
		_,
		Twox64Concat,
		CollectionId,
		CollectionInfo<T::AccountId, BalanceOf<T>, T::Consideration>,
	>;

	/// Immutable item definitions, indexed within their collection.
	#[pallet::storage]
	pub type ItemDefs<T: Config> = StorageDoubleMap<
		_,
		Twox64Concat,
		CollectionId,
		Twox64Concat,
		ItemIndex,
		ItemDefinition<BalanceOf<T>>,
	>;

	/// Collection-wide defaults inherited by every item in a collection.
	///
	/// Entries must be removed individually before the collection can be deleted.
	#[pallet::storage]
	pub type CollectionMetadata<T: Config> = StorageDoubleMap<
		_,
		Twox64Concat,
		CollectionId,
		Blake2_128Concat,
		MetadataKeyOf<T>,
		MetadataEntry<MetadataValueOf<T>, BalanceOf<T>>,
	>;

	/// Per-item defaults which override collection defaults for the same key.
	///
	/// These entries are shared by every instance minted from the item definition. Item
	/// definitions outlive minted instances, so burning an instance never removes them. Entries
	/// must be removed individually before the item definition can be deleted.
	#[pallet::storage]
	pub type ItemMetadata<T: Config> = StorageNMap<
		_,
		(
			NMapKey<Twox64Concat, CollectionId>,
			NMapKey<Twox64Concat, ItemIndex>,
			NMapKey<Blake2_128Concat, MetadataKeyOf<T>>,
		),
		MetadataEntry<MetadataValueOf<T>, BalanceOf<T>>,
	>;

	/// The next permanent instance identifier to allocate.
	#[pallet::storage]
	pub type NextInstanceId<T> = StorageValue<_, InstanceId, ValueQuery>;

	/// One NFT per owner key, as in the coinage model.
	#[pallet::storage]
	pub type NftsByOwner<T: Config> = StorageMap<_, Blake2_128Concat, T::AccountId, NftOf<T>>;

	/// Stable reverse index from instance identifier to its current holder and collection.
	#[pallet::storage]
	pub type Instances<T: Config> = StorageMap<_, Twox64Concat, InstanceId, Location<T::AccountId>>;

	/// Instances held by contracts, any number per contract, keyed by contract, collection and
	/// instance.
	///
	/// A walk over one collection of a contract reads no instance of another collection. A
	/// contract can also hold one instance in [`NftsByOwner`], if it received it before it had
	/// code.
	#[pallet::storage]
	pub type ContractNfts<T: Config> = StorageNMap<
		_,
		(
			NMapKey<Blake2_128Concat, T::AccountId>,
			NMapKey<Twox64Concat, CollectionId>,
			NMapKey<Twox64Concat, InstanceId>,
		),
		NftOf<T>,
	>;

	/// Number of instances of a collection that a contract holds in [`ContractNfts`].
	///
	/// Absent when zero.
	#[pallet::storage]
	pub type ContractNftCount<T: Config> = StorageDoubleMap<
		_,
		Blake2_128Concat,
		T::AccountId,
		Twox64Concat,
		CollectionId,
		u32,
		ValueQuery,
	>;

	/// Exact per-instance storage deposits, present only for deposit-paying mints.
	#[pallet::storage]
	pub type InstanceDeposits<T: Config> = StorageMap<_, Twox64Concat, InstanceId, BalanceOf<T>>;

	/// Number of metadata overrides stored for each live instance.
	///
	/// This entry exists even when the count is zero so burn cleanup remains bounded and
	/// `try_state` can verify that every live instance has explicit metadata accounting.
	#[pallet::storage]
	pub type InstanceMetadataCount<T: Config> =
		StorageMap<_, Twox64Concat, InstanceId, u32, ValueQuery>;

	/// Per-instance entries which override item and collection metadata for the same key.
	#[pallet::storage]
	pub type InstanceMetadata<T: Config> = StorageDoubleMap<
		_,
		Twox64Concat,
		InstanceId,
		Blake2_128Concat,
		MetadataKeyOf<T>,
		MetadataEntry<MetadataValueOf<T>, BalanceOf<T>>,
	>;

	/// Post-failure backoff locks for NFT purse keys.
	///
	/// A separate lock explicitly rejects transactions during backoff. Updating `last_moved`
	/// would only lower transaction priority and would not enforce a delay.
	#[pallet::storage]
	pub type Locked<T: Config> = StorageMap<_, Blake2_128Concat, T::AccountId, LockInfo>;

	/// Every instance event names its collection and both holders involved.
	///
	/// Off-chain consumers reconstruct per-collection views from these events alone, and the
	/// state a lookup would need is already gone by the time a burn is observed.
	#[pallet::event]
	#[pallet::generate_deposit(pub(super) fn deposit_event)]
	pub enum Event<T: Config> {
		/// A collection was created and assigned to its initial owner.
		CollectionCreated { collection: CollectionId, owner: T::AccountId },
		/// The collection owner nominated or cleared a prospective owner.
		CollectionOwnerNominated { collection: CollectionId, pending_owner: Option<T::AccountId> },
		/// A nominated account claimed the collection and assumed its aggregate storage deposit.
		CollectionOwnerChanged {
			collection: CollectionId,
			old_owner: T::AccountId,
			new_owner: T::AccountId,
		},
		/// An empty collection was deleted and its remaining deposit released.
		CollectionDeleted { collection: CollectionId },
		/// An immutable item definition was assigned within a collection.
		ItemDefined { collection: CollectionId, item: ItemIndex },
		/// An unused item definition was deleted and its deposit released.
		ItemDeleted { collection: CollectionId, item: ItemIndex },
		/// An instance was minted into an empty purse key or a contract.
		Minted {
			instance: InstanceId,
			collection: CollectionId,
			item: ItemIndex,
			owner: T::AccountId,
		},
		/// A holder moved an instance to another purse key or contract.
		Transferred {
			instance: InstanceId,
			collection: CollectionId,
			from: T::AccountId,
			to: T::AccountId,
		},
		/// A collection owner forced an instance to another purse key or contract.
		ForceTransferred {
			instance: InstanceId,
			collection: CollectionId,
			from: T::AccountId,
			to: T::AccountId,
		},
		/// An instance was permanently removed from the purse key or contract that held it.
		Burned { instance: InstanceId, collection: CollectionId, owner: T::AccountId },
		/// A collection-level metadata default was inserted or overwritten.
		CollectionMetadataSet { collection: CollectionId, key: MetadataKeyOf<T> },
		/// A collection-level metadata default was removed.
		CollectionMetadataRemoved { collection: CollectionId, key: MetadataKeyOf<T> },
		/// An item-level metadata override was inserted or overwritten.
		ItemMetadataSet { collection: CollectionId, item: ItemIndex, key: MetadataKeyOf<T> },
		/// An item-level metadata override was removed.
		ItemMetadataRemoved { collection: CollectionId, item: ItemIndex, key: MetadataKeyOf<T> },
		/// An instance-level metadata override was inserted or overwritten.
		InstanceMetadataSet { instance: InstanceId, key: MetadataKeyOf<T> },
		/// An instance-level metadata override was removed.
		InstanceMetadataRemoved { instance: InstanceId, key: MetadataKeyOf<T> },
		/// A holder gave `pledgee` the right to seize or release an instance until `until`.
		Pledged {
			instance: InstanceId,
			collection: CollectionId,
			holder: T::AccountId,
			pledgee: T::AccountId,
			until: u64,
		},
		/// A pledgee gave up its pledge, and the instance stays with its holder.
		PledgeReleased {
			instance: InstanceId,
			collection: CollectionId,
			holder: T::AccountId,
			pledgee: T::AccountId,
		},
		/// A pledgee moved a pledged instance from its holder to an empty purse key or a contract.
		Seized {
			instance: InstanceId,
			collection: CollectionId,
			from: T::AccountId,
			to: T::AccountId,
			pledgee: T::AccountId,
		},
	}

	#[pallet::error]
	pub enum Error<T> {
		/// The collection identifier space is exhausted.
		TooManyCollections,
		/// The collection does not exist.
		UnknownCollection,
		/// Only the current collection owner may perform this operation.
		NoPermission,
		/// The current collection owner cannot be nominated as its replacement.
		AlreadyCollectionOwner,
		/// The signer is not the account currently nominated to claim this collection.
		NotPendingCollectionOwner,
		/// The per-collection item index space is exhausted.
		TooManyItems,
		/// The requested item definition does not exist.
		UnknownItem,
		/// An item with live instances cannot be deleted.
		ItemInUse,
		/// Item metadata must be removed before deleting the item.
		ItemMetadataNotEmpty,
		/// Item definitions must be deleted before deleting the collection.
		CollectionItemsNotEmpty,
		/// Collection metadata must be removed before deleting the collection.
		CollectionMetadataNotEmpty,
		/// Stored dependency counters or deposits do not permit deletion.
		DeletionInvariant,
		/// The destination purse key already holds an NFT.
		AddressOccupied,
		/// The permanent instance identifier space is exhausted.
		TooManyInstances,
		/// An item definition's minted supply is exhausted.
		SupplyOverflow,
		/// The requested live instance does not exist.
		UnknownInstance,
		/// The configured per-instance metadata entry limit was reached.
		TooManyInstanceMetadata,
		/// An NFT cannot be transferred to its current purse key.
		SelfTransfer,
		/// An NFT has exhausted its ownership-state nonce.
		StateNonceOverflow,
		/// The item definition binds its instances to the purse key they were minted into.
		Soulbound,
		/// The configured per-collection metadata entry limit was reached.
		TooManyCollectionMetadata,
		/// The configured per-item metadata entry limit was reached.
		TooManyItemMetadata,
		/// The instance carries a pledge with effect, so its holder cannot move or burn it.
		Pledged,
		/// The caller holds no pledge with effect on the instance.
		NotPledgee,
		/// The instance already carries a pledge with effect.
		AlreadyPledged,
		/// A pledge must end in the future and within [`Config::MaxPledgeDuration`].
		PledgeExpiry,
		/// An instance cannot be pledged to its own holder.
		PledgeToSelf,
		/// A contract holds the instance in [`ContractNfts`], and such an instance cannot be
		/// pledged.
		ContractHolding,
	}

	/// Hold reason available to runtimes which back [`Config::Consideration`] with fungible holds.
	#[pallet::composite_enum]
	pub enum HoldReason {
		/// Funds held for a collection's aggregate storage consideration.
		StorageDeposit,
	}

	/// Version 1 added `transferability` to `ItemDefinition`, version 2 `moves` to `Nft`. Version 3
	/// changed the `Instances` value from a holder to a `Location`, which names the map and, for a
	/// contract, the collection. Version 4 added `pledge` to `Nft`.
	const STORAGE_VERSION: StorageVersion = StorageVersion::new(4);

	#[pallet::pallet]
	#[pallet::storage_version(STORAGE_VERSION)]
	pub struct Pallet<T>(_);

	#[pallet::hooks]
	impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {
		/// Check the configuration values a runtime picks.
		///
		/// [`Config::MaxInstanceMetadata`] sets the entries a mint carries and a burn removes, and
		/// the weights of [`Config::MetadataPolicy`], [`Config::OnPurseOccupied`] and
		/// [`Config::OnCollectionDeleted`] ride on the calls that run them. A runtime that
		/// overshoots on any of them produces a call that no block can hold.
		/// [`Config::LockPeriod`] must pace the retries of a failing purse key, and
		/// [`Config::MaxPledgeDuration`] must admit some pledge.
		fn integrity_test() {
			let budget = OcwWeightBudget::from_normal_max::<T>();
			let pairs = T::MaxInstanceMetadata::get();

			budget.assert_fits(
				"mint",
				T::WeightInfo::mint(pairs)
					.saturating_add(T::OnPurseOccupied::on_purse_occupied_weight())
					.saturating_add(T::MetadataPolicy::validate_weight(pairs)),
			);
			budget.assert_fits("burn", T::WeightInfo::burn(pairs));
			budget.assert_fits("force_burn", T::WeightInfo::force_burn(pairs));
			budget.assert_fits(
				"delete_collection",
				T::WeightInfo::delete_collection()
					.saturating_add(T::OnCollectionDeleted::on_delete_weight()),
			);

			// A zero lock period expires the lock in the block that creates it, so a purse key
			// that fails dispatch retries in the next block at no cost.
			assert!(T::LockPeriod::get() > 0, "`LockPeriod` must be greater than zero");
			// A zero duration leaves no `until` that is both in the future and within the cap.
			assert!(
				T::MaxPledgeDuration::get() > 0,
				"`MaxPledgeDuration` must be greater than zero"
			);
		}

		#[cfg(feature = "try-runtime")]
		fn try_state(_n: BlockNumberFor<T>) -> Result<(), TryRuntimeError> {
			Self::do_try_state()
		}
	}

	/// A Scarcity NFT held by the custom dispatch origin.
	#[pallet::origin]
	#[derive(
		CloneNoBound,
		PartialEqNoBound,
		EqNoBound,
		DebugNoBound,
		Encode,
		Decode,
		DecodeWithMemTracking,
		TypeInfo,
		MaxEncodedLen,
	)]
	pub enum Origin<T: Config> {
		/// The NFT is removed from storage by `AsScarcity` before dispatch and held by this
		/// origin.
		Nft { owner: T::AccountId, nft: NftOf<T> },
	}

	#[pallet::config]
	pub trait Config:
		frame_system::Config<
			RuntimeOrigin: Into<Result<Origin<Self>, Self::RuntimeOrigin>> + From<Origin<Self>>,
			RuntimeCall: IsSubType<Call<Self>>,
		> + Send
		+ Sync
	{
		#[allow(deprecated)]
		type RuntimeEvent: From<Event<Self>> + IsType<<Self as frame_system::Config>::RuntimeEvent>;

		/// A type representing the weights required by the dispatchables of this pallet.
		type WeightInfo: crate::weights::WeightInfo;

		/// Unix time source for `minted_at`, `last_moved`, rest-time priority, and failure locks.
		type UnixTime: UnixTime;

		/// Unit in which the pallet calculates aggregate storage deposits.
		type Balance: Balance;

		/// Cost mechanism backing one collection's aggregate storage deposit.
		///
		/// The input is the exact sum produced by the deposit converters below. Each converter
		/// receives logical records and encoded payload bytes, not trie keys, so it prices trie
		/// and hash-prefix overhead through its per-record base.
		type Consideration: Consideration<Self::AccountId, BalanceOf<Self>>;

		/// Price of a collection record.
		type CollectionDeposit: Convert<Footprint, BalanceOf<Self>>;

		/// Price of an item definition.
		type ItemDeposit: Convert<Footprint, BalanceOf<Self>>;

		/// Price of one ordinary minted instance.
		type InstanceDeposit: Convert<Footprint, BalanceOf<Self>>;

		/// Price of one metadata entry.
		///
		/// The footprint contains one logical record plus the encoded key and value.
		type MetadataDeposit: Convert<Footprint, BalanceOf<Self>>;

		/// Maximum byte length of one metadata key.
		#[pallet::constant]
		type MaxKeyLen: Get<u32>;

		/// Maximum byte length of one metadata value.
		#[pallet::constant]
		type MaxValueLen: Get<u32>;

		/// Maximum number of metadata entries stored on one collection.
		///
		/// This bounds what one collection query in the metadata runtime API can read.
		#[pallet::constant]
		type MaxCollectionMetadata: Get<u32>;

		/// Maximum number of metadata entries stored on one item definition.
		///
		/// This bounds what one item query in the metadata runtime API can read.
		#[pallet::constant]
		type MaxItemMetadata: Get<u32>;

		/// Maximum number of metadata overrides stored on one live instance.
		///
		/// This bounds burn cleanup independently of how many mutation calls are submitted.
		#[pallet::constant]
		type MaxInstanceMetadata: Get<u32>;

		/// Base lock period after a failed purse-key dispatch, in seconds.
		#[pallet::constant]
		type LockPeriod: Get<u64>;

		/// Priority ceiling for rested NFT transfers.
		#[pallet::constant]
		type MaxTransferPriority: Get<TransactionPriority>;

		/// Feeless moves one instance gets between paid moves.
		///
		/// This bounds the block space one mint buys, since nothing else charges for a feeless
		/// move.
		#[pallet::constant]
		type MaximumMoves: Get<u16>;

		/// Longest a pledge may run, in seconds.
		///
		/// The holder cannot revoke a pledge, so this bounds how long a pledgee that never seizes
		/// or releases keeps the holder from moving or burning the instance.
		#[pallet::constant]
		type MaxPledgeDuration: Get<u64>;

		/// Cross-pallet cleanup run when a collection is deleted. Defaults to `()` for runtimes
		/// with nothing keyed by a collection.
		type OnCollectionDeleted: crate::OnCollectionDeleted;

		/// Cross-pallet cleanup run when a collection changes owner. Defaults to `()` for
		/// runtimes with nothing bound to a collection's owner.
		type OnCollectionOwnerChanged: crate::OnCollectionOwnerChanged;

		/// Cross-pallet registration run when a mint occupies a purse key. Defaults to `()` for
		/// runtimes where holding an instance implies nothing about the key.
		type OnPurseOccupied: crate::OnPurseOccupied<Self::AccountId>;

		/// Rule every stored metadata value must satisfy. Defaults to `()` for runtimes that
		/// read metadata as the opaque bytes this pallet stores.
		type MetadataPolicy: crate::ValidateMetadata<MetadataKeyOf<Self>, MetadataValueOf<Self>>;

		/// The accounts that can hold more than one instance. Defaults to `()` for runtimes
		/// without contracts.
		type ContractAccounts: crate::ContractAccounts<Self::AccountId>;

		/// Helper for benchmarks.
		#[cfg(feature = "runtime-benchmarks")]
		type BenchmarkHelper: crate::BenchmarkHelper;
	}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		/// Create a collection owned by the signer.
		#[pallet::call_index(0)]
		#[pallet::weight(T::WeightInfo::create_collection())]
		pub fn create_collection(origin: OriginFor<T>) -> DispatchResult {
			let owner = ensure_signed(origin)?;
			Self::do_create_collection(owner).map(|_| ())
		}

		/// Define one immutable item and its shared metadata defaults.
		///
		/// The supplied metadata is inherited by every instance minted from this definition.
		/// Instance-specific values belong on [`Self::mint`] or [`Self::set_instance_metadata`].
		/// `transferability` is fixed here and cannot be changed once instances exist.
		#[pallet::call_index(1)]
		#[pallet::weight(
			T::WeightInfo::define_item(metadata.len() as u32)
				.saturating_add(T::MetadataPolicy::validate_weight(metadata.len() as u32))
		)]
		pub fn define_item(
			origin: OriginFor<T>,
			collection: CollectionId,
			transferability: Transferability,
			metadata: Vec<(MetadataKeyOf<T>, MetadataValueOf<T>)>,
		) -> DispatchResult {
			let owner = ensure_signed(origin)?;
			Self::do_define_item(owner, collection, transferability, metadata).map(|_| ())
		}

		/// Mint an instance of an immutable item definition into an empty purse key or a contract.
		///
		/// Any empty purse key or contract is a valid destination, without its consent. See the
		/// module documentation on purse-key occupancy.
		///
		/// `metadata` contains instance-specific overrides. Item metadata remains the shared
		/// default for every instance minted from the definition.
		#[pallet::call_index(2)]
		#[pallet::weight(
			T::WeightInfo::mint(metadata.len() as u32)
				.saturating_add(T::OnPurseOccupied::on_purse_occupied_weight())
				.saturating_add(T::MetadataPolicy::validate_weight(metadata.len() as u32))
		)]
		pub fn mint(
			origin: OriginFor<T>,
			collection: CollectionId,
			item: ItemIndex,
			to: T::AccountId,
			metadata: Vec<(MetadataKeyOf<T>, MetadataValueOf<T>)>,
		) -> DispatchResultWithPostInfo {
			let owner = ensure_signed(origin)?;
			let pairs = metadata.len() as u32;
			let hook = Self::purse_hook_weight(&to);
			Self::do_mint(owner, collection, item, to, metadata)?;
			Ok(Some(
				T::WeightInfo::mint(pairs)
					.saturating_add(hook)
					.saturating_add(T::MetadataPolicy::validate_weight(pairs)),
			)
			.into())
		}

		/// Transfer an NFT held by the `Origin::Nft` purse-key origin.
		///
		/// Fails for an instance of a [`Transferability::Soulbound`] definition and for a pledged
		/// one.
		#[pallet::call_index(3)]
		#[pallet::weight(
			T::WeightInfo::transfer()
				.saturating_add(T::OnPurseOccupied::on_purse_occupied_weight())
		)]
		pub fn transfer(origin: OriginFor<T>, to: T::AccountId) -> DispatchResultWithPostInfo {
			let Ok(Origin::Nft { owner, nft }) = origin.into() else {
				return Err(DispatchError::BadOrigin.into());
			};
			let now = T::UnixTime::now().as_secs();
			ensure!(Self::live_pledge(&nft, now).is_none(), Error::<T>::Pledged);
			ensure!(to != owner, Error::<T>::SelfTransfer);
			let destination = Self::destination_of(&to)?;
			Self::ensure_transferable(&nft)?;
			let hook = Self::purse_hook_weight(&to);

			let from = owner;
			let state_nonce =
				nft.state_nonce.checked_add(1).ok_or(Error::<T>::StateNonceOverflow)?;
			// The extension checked the budget against this state. Only another move of this
			// instance could spend it since, and that changes the state nonce the authorization
			// names.
			let moves = nft.moves.saturating_add(1);
			let nft = Nft { last_moved: now, state_nonce, moves, pledge: None, ..nft };
			Self::place(&to, &nft, destination);
			Self::deposit_event(Event::Transferred {
				instance: nft.instance,
				collection: nft.collection,
				from,
				to,
			});
			Ok(PostDispatchInfo {
				actual_weight: Some(T::WeightInfo::transfer().saturating_add(hook)),
				pays_fee: Pays::No,
			})
		}

		/// Burn an NFT held by the `Origin::Nft` purse-key origin.
		///
		/// Item-definition supply counts minted-ever instances and is deliberately monotonic.
		/// Item metadata belongs to the definition and remains untouched. Instance metadata is
		/// removed and its exact deposits are released. Fails for a pledged instance.
		#[pallet::call_index(4)]
		#[pallet::weight(T::WeightInfo::burn(T::MaxInstanceMetadata::get()))]
		#[transactional]
		pub fn burn(origin: OriginFor<T>) -> DispatchResultWithPostInfo {
			let Ok(Origin::Nft { owner, nft }) = origin.into() else {
				return Err(DispatchError::BadOrigin.into());
			};
			let now = T::UnixTime::now().as_secs();
			ensure!(Self::live_pledge(&nft, now).is_none(), Error::<T>::Pledged);
			let metadata_count = Self::do_burn(owner, nft)?;
			Ok((Some(T::WeightInfo::burn(metadata_count)), Pays::No).into())
		}

		/// Nominate an account to claim ownership of a collection.
		///
		/// Only the current owner may nominate or clear a prospective owner. Nomination does not
		/// change authority or move deposits.
		#[pallet::call_index(5)]
		#[pallet::weight(T::WeightInfo::nominate_collection_owner())]
		pub fn nominate_collection_owner(
			origin: OriginFor<T>,
			collection: CollectionId,
			pending_owner: Option<T::AccountId>,
		) -> DispatchResult {
			let owner = ensure_signed(origin)?;
			Collections::<T>::try_mutate(collection, |maybe_info| {
				let info = maybe_info.as_mut().ok_or(Error::<T>::UnknownCollection)?;
				ensure!(info.owner == owner, Error::<T>::NoPermission);
				ensure!(
					pending_owner.as_ref() != Some(&info.owner),
					Error::<T>::AlreadyCollectionOwner
				);
				info.pending_owner = pending_owner.clone();
				Ok::<_, DispatchError>(())
			})?;
			Self::deposit_event(Event::CollectionOwnerNominated { collection, pending_owner });
			Ok(())
		}

		/// Set or remove a collection-level metadata default.
		///
		/// Only the collection owner may mutate metadata. `None` releases an existing entry's
		/// deposit; when the key is absent it is a successful no-op.
		#[pallet::call_index(6)]
		#[pallet::weight(
			T::WeightInfo::set_collection_metadata()
				.saturating_add(T::MetadataPolicy::validate_weight(1))
		)]
		#[transactional]
		pub fn set_collection_metadata(
			origin: OriginFor<T>,
			collection: CollectionId,
			key: MetadataKeyOf<T>,
			value: Option<MetadataValueOf<T>>,
		) -> DispatchResult {
			let owner = ensure_signed(origin)?;
			Self::do_set_collection_metadata(&owner, collection, key, value)
		}

		/// Set or remove a metadata default shared by every instance of an item.
		///
		/// This scope overrides the collection default without changing any instance-specific
		/// override. Only the collection owner may mutate metadata. `None` releases an existing
		/// entry's deposit; when the key is absent it is a successful no-op.
		#[pallet::call_index(7)]
		#[pallet::weight(
			T::WeightInfo::set_item_metadata().saturating_add(T::MetadataPolicy::validate_weight(1))
		)]
		#[transactional]
		pub fn set_item_metadata(
			origin: OriginFor<T>,
			collection: CollectionId,
			item: ItemIndex,
			key: MetadataKeyOf<T>,
			value: Option<MetadataValueOf<T>>,
		) -> DispatchResult {
			let owner = ensure_signed(origin)?;
			Self::do_set_item_metadata(&owner, collection, item, key, value)
		}

		/// Claim a collection after nomination by its current owner.
		///
		/// An equivalent aggregate consideration is first created for the claimant and then the
		/// previous owner's ticket is dropped. The operation is atomic: failure to establish the
		/// claimant's consideration leaves ownership and both tickets unchanged.
		#[pallet::call_index(8)]
		#[pallet::weight(
			T::WeightInfo::claim_collection_ownership()
				.saturating_add(T::OnCollectionOwnerChanged::on_owner_change_weight())
		)]
		#[transactional]
		pub fn claim_collection_ownership(
			origin: OriginFor<T>,
			collection: CollectionId,
		) -> DispatchResult {
			let new_owner = ensure_signed(origin)?;
			let info = Collections::<T>::get(collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(
				info.pending_owner.as_ref() == Some(&new_owner),
				Error::<T>::NotPendingCollectionOwner
			);

			let old_owner = info.owner.clone();
			let info = Self::change_collection_owner(info, new_owner.clone())?;
			Collections::<T>::insert(collection, info);
			T::OnCollectionOwnerChanged::on_collection_owner_changed(collection);
			Self::deposit_event(Event::CollectionOwnerChanged { collection, old_owner, new_owner });
			Ok(())
		}

		/// Set or remove an instance-specific metadata override.
		///
		/// Only the collection owner may mutate metadata. `None` releases an existing entry's
		/// deposit; when the key is absent it is a successful no-op.
		#[pallet::call_index(9)]
		#[pallet::weight(
			T::WeightInfo::set_instance_metadata()
				.saturating_add(T::MetadataPolicy::validate_weight(1))
		)]
		#[transactional]
		pub fn set_instance_metadata(
			origin: OriginFor<T>,
			instance: InstanceId,
			key: MetadataKeyOf<T>,
			value: Option<MetadataValueOf<T>>,
		) -> DispatchResult {
			let owner = ensure_signed(origin)?;
			Self::do_set_instance_metadata(&owner, instance, key, value, true)
		}

		/// Force-burn one live instance as its collection owner.
		///
		/// The collection layer intentionally applies no holder-level ACL. When a runtime exposes
		/// this call to its contract environment, a contract-owned collection can enforce its own
		/// consent and game rules before calling it. A pledge on the instance does not stop it.
		#[pallet::call_index(10)]
		#[pallet::weight(T::WeightInfo::force_burn(T::MaxInstanceMetadata::get()))]
		#[transactional]
		pub fn force_burn(
			origin: OriginFor<T>,
			instance: InstanceId,
		) -> DispatchResultWithPostInfo {
			let owner = ensure_signed(origin)?;
			let metadata_count = Self::do_force_burn(&owner, instance)?;
			Ok(Some(T::WeightInfo::force_burn(metadata_count)).into())
		}

		/// Delete an unused item definition owned by the signer.
		///
		/// Every live instance must be burned and every item metadata entry removed first.
		/// Deleted item indices are never reused, and the collection's next index does not drop, so
		/// anything selecting an item by that index can select a deleted one and fail. Defining a
		/// replacement raises the index rather than filling the hole, which changes what every
		/// outstanding selection resolves to.
		#[pallet::call_index(11)]
		#[pallet::weight(T::WeightInfo::delete_item())]
		#[transactional]
		pub fn delete_item(
			origin: OriginFor<T>,
			collection: CollectionId,
			item: ItemIndex,
		) -> DispatchResult {
			let owner = ensure_signed(origin)?;
			Self::do_delete_item(&owner, collection, item)
		}

		/// Delete an empty collection owned by the signer.
		///
		/// Every item definition and collection metadata entry must be removed first. Deleted
		/// collection identifiers are never reused.
		#[pallet::call_index(12)]
		#[pallet::weight(
			T::WeightInfo::delete_collection()
				.saturating_add(T::OnCollectionDeleted::on_delete_weight())
		)]
		#[transactional]
		pub fn delete_collection(origin: OriginFor<T>, collection: CollectionId) -> DispatchResult {
			let owner = ensure_signed(origin)?;
			Self::do_delete_collection(&owner, collection)
		}

		/// Force-transfer one live instance as its collection owner.
		///
		/// The collection layer intentionally applies no holder-level ACL. When a runtime exposes
		/// this call to its contract environment, a contract-owned collection can enforce its own
		/// consent and game rules before calling it. The move increments the instance state nonce,
		/// invalidating prior holder authorizations. A pledge on the instance does not stop it,
		/// and the move clears the pledge.
		#[pallet::call_index(13)]
		#[pallet::weight(
			T::WeightInfo::force_transfer()
				.saturating_add(T::OnPurseOccupied::on_purse_occupied_weight())
		)]
		#[transactional]
		pub fn force_transfer(
			origin: OriginFor<T>,
			instance: InstanceId,
			to: T::AccountId,
		) -> DispatchResultWithPostInfo {
			let owner = ensure_signed(origin)?;
			let hook = Self::purse_hook_weight(&to);
			Self::do_force_transfer(&owner, instance, to)?;
			Ok(Some(T::WeightInfo::force_transfer().saturating_add(hook)).into())
		}

		/// Move the instance the signer holds, with the fee paid from the signer's account.
		///
		/// The move refills the feeless move budget of [`Config::MaximumMoves`].
		///
		/// Fails for an instance of a [`Transferability::Soulbound`] definition and for a pledged
		/// one.
		#[pallet::call_index(14)]
		#[pallet::weight(
			T::WeightInfo::transfer_by_holder()
				.saturating_add(T::OnPurseOccupied::on_purse_occupied_weight())
		)]
		#[transactional]
		pub fn transfer_by_holder(
			origin: OriginFor<T>,
			instance: InstanceId,
			to: T::AccountId,
		) -> DispatchResultWithPostInfo {
			let holder = ensure_signed(origin)?;
			let hook = Self::purse_hook_weight(&to);
			Self::do_transfer_by_holder(&holder, instance, to)?;
			Ok(Some(T::WeightInfo::transfer_by_holder().saturating_add(hook)).into())
		}

		/// Pledge the NFT held by the `Origin::Nft` purse-key origin to `to` until `until`.
		///
		/// Until `until`, in Unix seconds, the holder cannot move or burn the instance, and only
		/// `to` can end the pledge, through [`Pallet::do_seize`] or [`Pallet::do_release`]. The
		/// holder cannot revoke it. The pledge spends a feeless move.
		#[pallet::call_index(15)]
		#[pallet::weight(T::WeightInfo::pledge())]
		pub fn pledge(
			origin: OriginFor<T>,
			to: T::AccountId,
			until: u64,
		) -> DispatchResultWithPostInfo {
			let Ok(Origin::Nft { owner, nft }) = origin.into() else {
				return Err(DispatchError::BadOrigin.into());
			};
			// The extension checked the budget against this state, as for `transfer`.
			let moves = nft.moves.saturating_add(1);
			Self::do_pledge(owner, Nft { moves, ..nft }, to, until)?;
			Ok(Pays::No.into())
		}
	}

	impl<T: Config> Pallet<T> {
		fn increase_owner_deposit(
			info: CollectionInfoOf<T>,
			amount: BalanceOf<T>,
		) -> Result<CollectionInfoOf<T>, DispatchError> {
			let total = info.owner_deposit.checked_add(&amount).ok_or(ArithmeticError::Overflow)?;
			Self::update_owner_deposit(info, total)
		}

		fn decrease_owner_deposit(
			info: CollectionInfoOf<T>,
			amount: BalanceOf<T>,
		) -> Result<CollectionInfoOf<T>, DispatchError> {
			let total =
				info.owner_deposit.checked_sub(&amount).ok_or(ArithmeticError::Underflow)?;
			Self::update_owner_deposit(info, total)
		}

		fn replace_owner_deposit(
			info: CollectionInfoOf<T>,
			old: BalanceOf<T>,
			new: BalanceOf<T>,
		) -> Result<CollectionInfoOf<T>, DispatchError> {
			let total_without_old =
				info.owner_deposit.checked_sub(&old).ok_or(ArithmeticError::Underflow)?;
			let total = total_without_old.checked_add(&new).ok_or(ArithmeticError::Overflow)?;
			Self::update_owner_deposit(info, total)
		}

		fn update_owner_deposit(
			info: CollectionInfoOf<T>,
			owner_deposit: BalanceOf<T>,
		) -> Result<CollectionInfoOf<T>, DispatchError> {
			let CollectionInfo {
				owner,
				pending_owner,
				next_item_index,
				item_count,
				metadata_count,
				collection_deposit,
				owner_deposit: _,
				consideration,
			} = info;
			let consideration = consideration.update(&owner, owner_deposit)?;
			Ok(CollectionInfo {
				owner,
				pending_owner,
				next_item_index,
				item_count,
				metadata_count,
				collection_deposit,
				owner_deposit,
				consideration,
			})
		}

		fn change_collection_owner(
			info: CollectionInfoOf<T>,
			new_owner: T::AccountId,
		) -> Result<CollectionInfoOf<T>, DispatchError> {
			let CollectionInfo {
				owner,
				pending_owner: _,
				next_item_index,
				item_count,
				metadata_count,
				collection_deposit,
				owner_deposit,
				consideration: old_consideration,
			} = info;
			// Charge the successor before refunding the former owner. The enclosing dispatchable
			// is transactional, so any failure leaves both tickets unchanged.
			let consideration = T::Consideration::new(&new_owner, owner_deposit)?;
			old_consideration.drop(&owner)?;
			Ok(CollectionInfo {
				owner: new_owner,
				pending_owner: None,
				next_item_index,
				item_count,
				metadata_count,
				collection_deposit,
				owner_deposit,
				consideration,
			})
		}

		/// Allocate a collection identifier and record its initial owner.
		pub fn do_create_collection(owner: T::AccountId) -> Result<CollectionId, DispatchError> {
			let collection = NextCollectionId::<T>::get();
			let next_collection =
				collection.checked_add(1).ok_or(Error::<T>::TooManyCollections)?;
			let footprint = Footprint::from_mel::<CollectionInfoOf<T>>();
			let collection_deposit = T::CollectionDeposit::convert(footprint);
			let consideration = T::Consideration::new(&owner, collection_deposit)?;

			NextCollectionId::<T>::put(next_collection);
			Collections::<T>::insert(
				collection,
				CollectionInfo {
					owner: owner.clone(),
					pending_owner: None,
					next_item_index: 0,
					item_count: 0,
					metadata_count: 0,
					collection_deposit,
					owner_deposit: collection_deposit,
					consideration,
				},
			);
			Self::deposit_event(Event::CollectionCreated { collection, owner });
			Ok(collection)
		}

		/// Add an immutable item definition to an owned collection.
		#[transactional]
		pub fn do_define_item(
			owner: T::AccountId,
			collection: CollectionId,
			transferability: Transferability,
			metadata: Vec<(MetadataKeyOf<T>, MetadataValueOf<T>)>,
		) -> Result<ItemIndex, DispatchError> {
			let mut info =
				Collections::<T>::get(collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == owner, Error::<T>::NoPermission);

			let item = info.next_item_index;
			info.next_item_index = item.checked_add(1).ok_or(Error::<T>::TooManyItems)?;
			info.item_count = info.item_count.checked_add(1).ok_or(Error::<T>::TooManyItems)?;
			let footprint = Footprint::from_mel::<ItemDefinition<BalanceOf<T>>>();
			let deposit = T::ItemDeposit::convert(footprint);
			info = Self::increase_owner_deposit(info, deposit)?;
			let definition = ItemDefinition {
				supply: 0,
				live_supply: 0,
				metadata_count: 0,
				deposit,
				transferability,
			};

			Collections::<T>::insert(collection, info);
			ItemDefs::<T>::insert(collection, item, definition);
			Self::deposit_event(Event::ItemDefined { collection, item });
			for (key, value) in metadata {
				Self::do_set_item_metadata(&owner, collection, item, key, Some(value))?;
			}
			Ok(item)
		}

		/// Effective value for `key` on `(collection, item)`.
		///
		/// An item-level entry wins; otherwise the collection-level default is returned.
		pub fn item_metadata_of(
			collection: CollectionId,
			item: ItemIndex,
			key: &MetadataKeyOf<T>,
		) -> Option<MetadataValueOf<T>> {
			ItemMetadata::<T>::get((collection, item, key.clone()))
				.map(|entry| entry.value)
				.or_else(|| Self::collection_metadata_of(collection, key))
		}

		/// Effective value for `key` on a live minted instance.
		///
		/// An instance-level entry wins, followed by the item definition and then collection.
		pub fn instance_metadata_of(
			instance: InstanceId,
			key: &MetadataKeyOf<T>,
		) -> Option<MetadataValueOf<T>> {
			let (_, nft, _) = Self::holding_of(instance)?;
			InstanceMetadata::<T>::get(instance, key)
				.map(|entry| entry.value)
				.or_else(|| Self::item_metadata_of(nft.collection, nft.item, key))
		}

		/// Only the collection-level value for `key`, without item-level resolution.
		pub fn collection_metadata_of(
			collection: CollectionId,
			key: &MetadataKeyOf<T>,
		) -> Option<MetadataValueOf<T>> {
			CollectionMetadata::<T>::get(collection, key).map(|entry| entry.value)
		}

		/// Returns the stored metadata layers for one existing target.
		///
		/// Missing targets return empty layers with no resolution so one bad query does not fail a
		/// batch. Entries within each layer are ordered by their raw key bytes.
		pub fn metadata_layers(
			query: crate::runtime_api::MetadataQuery,
		) -> crate::runtime_api::MetadataLayers {
			use crate::runtime_api::{MetadataLayers, MetadataQuery, MetadataTarget};

			let metadata = |entries: Vec<(
				MetadataKeyOf<T>,
				MetadataEntry<MetadataValueOf<T>, BalanceOf<T>>,
			)>| {
				let mut entries = entries
					.into_iter()
					.map(|(key, entry)| (key.into_inner(), entry.value.into_inner()))
					.collect::<Vec<_>>();
				entries.sort_unstable();
				entries
			};
			let collection_metadata = |collection| {
				metadata(CollectionMetadata::<T>::iter_prefix(collection).collect::<Vec<_>>())
			};
			let item_metadata = |collection, item| {
				metadata(ItemMetadata::<T>::iter_prefix((collection, item)).collect::<Vec<_>>())
			};
			let instance_metadata = |instance| {
				metadata(InstanceMetadata::<T>::iter_prefix(instance).collect::<Vec<_>>())
			};

			match query {
				MetadataQuery::Instance(instance) => {
					let Some((_, nft, _)) = Self::holding_of(instance) else {
						return MetadataLayers::default();
					};
					MetadataLayers {
						resolved: Some(MetadataTarget::Instance {
							instance,
							collection: nft.collection,
							item: nft.item,
						}),
						collection: collection_metadata(nft.collection),
						item: item_metadata(nft.collection, nft.item),
						instance: instance_metadata(instance),
					}
				},
				MetadataQuery::Item { collection, item } => {
					if !ItemDefs::<T>::contains_key(collection, item) {
						return MetadataLayers::default();
					}
					MetadataLayers {
						resolved: Some(MetadataTarget::Item { collection, item }),
						collection: collection_metadata(collection),
						item: item_metadata(collection, item),
						instance: Vec::new(),
					}
				},
				MetadataQuery::Collection(collection) => {
					if !Collections::<T>::contains_key(collection) {
						return MetadataLayers::default();
					}
					MetadataLayers {
						resolved: Some(MetadataTarget::Collection(collection)),
						collection: collection_metadata(collection),
						item: Vec::new(),
						instance: Vec::new(),
					}
				},
			}
		}

		/// Returns stored metadata layers for a positionally aligned query batch.
		/// The bounded argument enforces the batch ceiling at decode, before any allocation.
		pub fn metadata_batch(
			queries: crate::runtime_api::MetadataQueries,
		) -> Vec<crate::runtime_api::MetadataLayers> {
			queries.into_iter().map(Self::metadata_layers).collect::<Vec<_>>()
		}

		fn metadata_footprint(key: &MetadataKeyOf<T>, value: &MetadataValueOf<T>) -> Footprint {
			// Logical record footprint. Runtime pricing may include trie/hash overhead in its
			// per-record base rather than coupling this pallet to a storage backend.
			Footprint::from_parts(
				1,
				key.len()
					.saturating_add(value.len())
					.saturating_add(BalanceOf::<T>::max_encoded_len()),
			)
		}

		fn do_set_collection_metadata(
			owner: &T::AccountId,
			collection: CollectionId,
			key: MetadataKeyOf<T>,
			value: Option<MetadataValueOf<T>>,
		) -> DispatchResult {
			let mut info =
				Collections::<T>::get(collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == *owner, Error::<T>::NoPermission);
			if let Some(value) = &value {
				T::MetadataPolicy::validate(&key, value)?;
			}

			match (CollectionMetadata::<T>::get(collection, &key), value) {
				(Some(entry), Some(value)) => {
					let deposit =
						T::MetadataDeposit::convert(Self::metadata_footprint(&key, &value));
					info = Self::replace_owner_deposit(info, entry.deposit, deposit)?;
					CollectionMetadata::<T>::insert(
						collection,
						&key,
						MetadataEntry { value, deposit },
					);
					Self::deposit_event(Event::CollectionMetadataSet { collection, key });
				},
				(None, Some(value)) => {
					ensure!(
						info.metadata_count < T::MaxCollectionMetadata::get(),
						Error::<T>::TooManyCollectionMetadata
					);
					info.metadata_count =
						info.metadata_count.checked_add(1).ok_or(ArithmeticError::Overflow)?;
					let deposit =
						T::MetadataDeposit::convert(Self::metadata_footprint(&key, &value));
					info = Self::increase_owner_deposit(info, deposit)?;
					CollectionMetadata::<T>::insert(
						collection,
						&key,
						MetadataEntry { value, deposit },
					);
					Self::deposit_event(Event::CollectionMetadataSet { collection, key });
				},
				(Some(entry), None) => {
					info.metadata_count =
						info.metadata_count.checked_sub(1).ok_or(ArithmeticError::Underflow)?;
					info = Self::decrease_owner_deposit(info, entry.deposit)?;
					CollectionMetadata::<T>::remove(collection, &key);
					Self::deposit_event(Event::CollectionMetadataRemoved { collection, key });
				},
				(None, None) => {},
			}
			Collections::<T>::insert(collection, info);
			Ok(())
		}

		fn do_set_item_metadata(
			owner: &T::AccountId,
			collection: CollectionId,
			item: ItemIndex,
			key: MetadataKeyOf<T>,
			value: Option<MetadataValueOf<T>>,
		) -> DispatchResult {
			let mut info =
				Collections::<T>::get(collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == *owner, Error::<T>::NoPermission);
			let mut definition =
				ItemDefs::<T>::get(collection, item).ok_or(Error::<T>::UnknownItem)?;
			if let Some(value) = &value {
				T::MetadataPolicy::validate(&key, value)?;
			}

			match (ItemMetadata::<T>::get((collection, item, key.clone())), value) {
				(Some(entry), Some(value)) => {
					let deposit =
						T::MetadataDeposit::convert(Self::metadata_footprint(&key, &value));
					info = Self::replace_owner_deposit(info, entry.deposit, deposit)?;
					ItemMetadata::<T>::insert(
						(collection, item, key.clone()),
						MetadataEntry { value, deposit },
					);
					Self::deposit_event(Event::ItemMetadataSet { collection, item, key });
				},
				(None, Some(value)) => {
					ensure!(
						definition.metadata_count < T::MaxItemMetadata::get(),
						Error::<T>::TooManyItemMetadata
					);
					definition.metadata_count = definition
						.metadata_count
						.checked_add(1)
						.ok_or(ArithmeticError::Overflow)?;
					let deposit =
						T::MetadataDeposit::convert(Self::metadata_footprint(&key, &value));
					info = Self::increase_owner_deposit(info, deposit)?;
					ItemMetadata::<T>::insert(
						(collection, item, key.clone()),
						MetadataEntry { value, deposit },
					);
					ItemDefs::<T>::insert(collection, item, definition);
					Self::deposit_event(Event::ItemMetadataSet { collection, item, key });
				},
				(Some(entry), None) => {
					definition.metadata_count = definition
						.metadata_count
						.checked_sub(1)
						.ok_or(ArithmeticError::Underflow)?;
					info = Self::decrease_owner_deposit(info, entry.deposit)?;
					ItemMetadata::<T>::remove((collection, item, key.clone()));
					ItemDefs::<T>::insert(collection, item, definition);
					Self::deposit_event(Event::ItemMetadataRemoved { collection, item, key });
				},
				(None, None) => {},
			}
			Collections::<T>::insert(collection, info);
			Ok(())
		}

		fn do_set_instance_metadata(
			owner: &T::AccountId,
			instance: InstanceId,
			key: MetadataKeyOf<T>,
			value: Option<MetadataValueOf<T>>,
			with_deposit: bool,
		) -> DispatchResult {
			let (_, nft, _) = Self::holding_of(instance).ok_or(Error::<T>::UnknownInstance)?;

			let mut info =
				Collections::<T>::get(nft.collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == *owner, Error::<T>::NoPermission);
			if let Some(value) = &value {
				T::MetadataPolicy::validate(&key, value)?;
			}

			match (InstanceMetadata::<T>::get(instance, &key), value) {
				(Some(entry), Some(value)) => {
					let deposit = if with_deposit {
						T::MetadataDeposit::convert(Self::metadata_footprint(&key, &value))
					} else {
						Zero::zero()
					};
					info = Self::replace_owner_deposit(info, entry.deposit, deposit)?;
					InstanceMetadata::<T>::insert(instance, &key, MetadataEntry { value, deposit });
					Self::deposit_event(Event::InstanceMetadataSet { instance, key });
				},
				(None, Some(value)) => {
					let count = InstanceMetadataCount::<T>::get(instance);
					ensure!(
						count < T::MaxInstanceMetadata::get(),
						Error::<T>::TooManyInstanceMetadata
					);
					let next_count = count.checked_add(1).ok_or(ArithmeticError::Overflow)?;
					let deposit = if with_deposit {
						T::MetadataDeposit::convert(Self::metadata_footprint(&key, &value))
					} else {
						Zero::zero()
					};
					info = Self::increase_owner_deposit(info, deposit)?;
					InstanceMetadata::<T>::insert(instance, &key, MetadataEntry { value, deposit });
					InstanceMetadataCount::<T>::insert(instance, next_count);
					Self::deposit_event(Event::InstanceMetadataSet { instance, key });
				},
				(Some(entry), None) => {
					let count = InstanceMetadataCount::<T>::get(instance);
					let next_count = count.checked_sub(1).ok_or(ArithmeticError::Underflow)?;
					info = Self::decrease_owner_deposit(info, entry.deposit)?;
					InstanceMetadata::<T>::remove(instance, &key);
					InstanceMetadataCount::<T>::insert(instance, next_count);
					Self::deposit_event(Event::InstanceMetadataRemoved { instance, key });
				},
				(None, None) => {},
			}
			Collections::<T>::insert(nft.collection, info);
			Ok(())
		}

		fn do_burn(owner: T::AccountId, nft: NftOf<T>) -> Result<u32, DispatchError> {
			let instance = nft.instance;
			let expected_metadata_count = InstanceMetadataCount::<T>::take(instance);
			let mut actual_metadata_count = 0u32;
			let mut deposit = InstanceDeposits::<T>::take(instance).unwrap_or_else(Zero::zero);
			for (_, entry) in InstanceMetadata::<T>::drain_prefix(instance) {
				actual_metadata_count = actual_metadata_count.saturating_add(1);
				deposit = deposit.checked_add(&entry.deposit).ok_or(ArithmeticError::Overflow)?;
			}
			debug_assert_eq!(actual_metadata_count, expected_metadata_count);

			ItemDefs::<T>::try_mutate(nft.collection, nft.item, |maybe_definition| {
				let definition = maybe_definition.as_mut().ok_or(Error::<T>::UnknownItem)?;
				definition.live_supply =
					definition.live_supply.checked_sub(1).ok_or(ArithmeticError::Underflow)?;
				Ok::<_, DispatchError>(())
			})?;
			let info =
				Collections::<T>::get(nft.collection).ok_or(Error::<T>::UnknownCollection)?;
			let info = Self::decrease_owner_deposit(info, deposit)?;
			Collections::<T>::insert(nft.collection, info);
			Instances::<T>::remove(instance);
			Self::deposit_event(Event::Burned { instance, collection: nft.collection, owner });
			Ok(actual_metadata_count)
		}

		fn do_force_burn(owner: &T::AccountId, instance: InstanceId) -> Result<u32, DispatchError> {
			let (purse, nft, holding) =
				Self::holding_of(instance).ok_or(Error::<T>::UnknownInstance)?;
			let info =
				Collections::<T>::get(nft.collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == *owner, Error::<T>::NoPermission);

			Self::take(&purse, &nft, holding);
			Self::do_burn(purse, nft)
		}

		fn do_force_transfer(
			owner: &T::AccountId,
			instance: InstanceId,
			to: T::AccountId,
		) -> DispatchResult {
			let (from, nft, holding) =
				Self::holding_of(instance).ok_or(Error::<T>::UnknownInstance)?;
			let info =
				Collections::<T>::get(nft.collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == *owner, Error::<T>::NoPermission);
			ensure!(to != from, Error::<T>::SelfTransfer);
			let destination = Self::destination_of(&to)?;

			let collection = nft.collection;
			Self::make_paid_move((&from, holding), (&to, destination), nft)?;
			Self::deposit_event(Event::ForceTransferred { instance, collection, from, to });
			Ok(())
		}

		/// Move `nft` from `from` to `to` as a paid move, in the maps each names.
		///
		/// The state nonce advances, the feeless move budget refills, and any pledge clears. The
		/// destination must come from [`Self::destination_of`].
		fn make_paid_move(
			(from, holding): (&T::AccountId, Holding),
			(to, destination): (&T::AccountId, Holding),
			nft: NftOf<T>,
		) -> DispatchResult {
			let state_nonce =
				nft.state_nonce.checked_add(1).ok_or(Error::<T>::StateNonceOverflow)?;
			Self::take(from, &nft, holding);
			let nft = Nft {
				last_moved: T::UnixTime::now().as_secs(),
				state_nonce,
				moves: 0,
				pledge: None,
				..nft
			};
			Self::place(to, &nft, destination);
			Ok(())
		}

		/// The instance `instance` if `holder` holds it, and the map that holds it.
		///
		/// Reads [`Instances`] and then the one map that it names.
		pub(crate) fn nft_held_by(
			holder: &T::AccountId,
			instance: InstanceId,
		) -> Option<(NftOf<T>, Holding)> {
			let location =
				Instances::<T>::get(instance).filter(|location| location.holder() == holder)?;
			Self::nft_at(&location, instance)
		}

		/// The instance `instance` at `location`, and the map that holds it.
		fn nft_at(
			location: &Location<T::AccountId>,
			instance: InstanceId,
		) -> Option<(NftOf<T>, Holding)> {
			match location {
				Location::Purse(holder) => NftsByOwner::<T>::get(holder)
					.filter(|nft| nft.instance == instance)
					.map(|nft| (nft, Holding::Purse)),
				Location::Contract { holder, collection } =>
					ContractNfts::<T>::get((holder, collection, instance))
						.map(|nft| (nft, Holding::Contract)),
			}
		}

		/// The holder of the live instance `instance`, the instance and the map that holds it.
		pub fn holding_of(instance: InstanceId) -> Option<(T::AccountId, NftOf<T>, Holding)> {
			let location = Instances::<T>::get(instance)?;
			let Some((nft, holding)) = Self::nft_at(&location, instance) else {
				log::error!(
					target: crate::LOG_TARGET,
					"Instances entry {instance:?} has no matching NftsByOwner or ContractNfts entry"
				);
				return None;
			};
			Some((location.holder().clone(), nft, holding))
		}

		/// The map an instance arriving at `to` goes into.
		///
		/// Fails with [`Error::AddressOccupied`] when `to` is not a contract and already holds an
		/// instance.
		pub(crate) fn destination_of(to: &T::AccountId) -> Result<Holding, DispatchError> {
			if T::ContractAccounts::is_contract(to) {
				return Ok(Holding::Contract);
			}
			ensure!(!NftsByOwner::<T>::contains_key(to), Error::<T>::AddressOccupied);
			Ok(Holding::Purse)
		}

		/// Number of instances of `collection` that `holder` holds in both maps.
		pub fn balance_of(holder: &T::AccountId, collection: CollectionId) -> u32 {
			let purse = NftsByOwner::<T>::get(holder).filter(|nft| nft.collection == collection);
			ContractNftCount::<T>::get(holder, collection)
				.saturating_add(u32::from(purse.is_some()))
		}

		/// Store `nft` at `to` in the map [`Self::destination_of`] chose.
		///
		/// Cannot fail, so a move that has taken an instance always places it. The contract's
		/// count saturates, because no contract can hold `u32::MAX` instances of one collection.
		/// Notifies [`Config::OnPurseOccupied`] for a purse key.
		fn place(to: &T::AccountId, nft: &NftOf<T>, holding: Holding) {
			let location = match holding {
				Holding::Purse => {
					NftsByOwner::<T>::insert(to, nft);
					Location::Purse(to.clone())
				},
				Holding::Contract => {
					ContractNftCount::<T>::mutate(to, nft.collection, |count| {
						*count = count.saturating_add(1)
					});
					ContractNfts::<T>::insert((to, nft.collection, nft.instance), nft);
					Location::Contract { holder: to.clone(), collection: nft.collection }
				},
			};
			Instances::<T>::insert(nft.instance, location);
			if holding == Holding::Purse {
				T::OnPurseOccupied::on_purse_occupied(to);
			}
		}

		/// Weight of [`Config::OnPurseOccupied`] for an instance that arrives at `to`, or zero for
		/// a contract, where the hook does not run.
		pub fn purse_hook_weight(to: &T::AccountId) -> Weight {
			if T::ContractAccounts::is_contract(to) {
				Weight::zero()
			} else {
				T::OnPurseOccupied::on_purse_occupied_weight()
			}
		}

		/// Remove `nft` from `holder` in the map that holds it.
		///
		/// Clears the backoff lock of a purse, which keeps every `Locked` entry paired with an NFT.
		/// A contract cannot sign, so it never has a lock. A missing contract count is logged and
		/// does not stop the removal, so the collection owner can still force-burn the instance.
		fn take(holder: &T::AccountId, nft: &NftOf<T>, holding: Holding) {
			match holding {
				Holding::Purse => {
					NftsByOwner::<T>::remove(holder);
					Locked::<T>::remove(holder);
				},
				Holding::Contract => {
					ContractNftCount::<T>::mutate_exists(holder, nft.collection, |count| {
						if count.is_none() {
							log::error!(
								target: crate::LOG_TARGET,
								"ContractNftCount of {holder:?} for collection {} is absent for held instance {}",
								nft.collection,
								nft.instance
							);
						}
						*count =
							count.and_then(|count| count.checked_sub(1)).filter(|next| *next > 0);
					});
					ContractNfts::<T>::remove((holder, nft.collection, nft.instance));
				},
			}
		}

		/// Transferability of the definition `nft` was minted from.
		///
		/// The flag lives on the definition rather than the instance, so every holder-authorized
		/// move pays one `ItemDefs` read for it.
		pub fn transferability_of(nft: &NftOf<T>) -> Result<Transferability, DispatchError> {
			ItemDefs::<T>::get(nft.collection, nft.item)
				.map(|definition| definition.transferability)
				.ok_or_else(|| Error::<T>::UnknownItem.into())
		}

		fn ensure_transferable(nft: &NftOf<T>) -> DispatchResult {
			ensure!(
				Self::transferability_of(nft)? == Transferability::Transferable,
				Error::<T>::Soulbound
			);
			Ok(())
		}

		/// Move a live instance on its current holder's authority.
		///
		/// [`Self::transfer`] is the fee-less holder path and needs an `Origin::Nft`, which only
		/// the [`AsScarcity`](crate::extension::AsScarcity) extension can produce from a
		/// purse-signed transaction. This entry serves the paid paths: the signed
		/// [`Self::transfer_by_holder`] call and contract environments that establish holder
		/// consent by other means. It applies no consent check beyond `holder` currently holding
		/// `instance`. The rest-time priority and the feeless move budget guard the fee-less path
		/// only, so neither applies here. A pledge with effect stops it like the fee-less path.
		pub fn do_transfer_by_holder(
			holder: &T::AccountId,
			instance: InstanceId,
			to: T::AccountId,
		) -> DispatchResult {
			let (nft, holding) =
				Self::nft_held_by(holder, instance).ok_or(Error::<T>::UnknownInstance)?;
			let now = T::UnixTime::now().as_secs();
			ensure!(Self::live_pledge(&nft, now).is_none(), Error::<T>::Pledged);
			ensure!(to != *holder, Error::<T>::SelfTransfer);
			let destination = Self::destination_of(&to)?;
			Self::ensure_transferable(&nft)?;

			let collection = nft.collection;
			Self::make_paid_move((holder, holding), (&to, destination), nft)?;
			Self::deposit_event(Event::Transferred {
				instance,
				collection,
				from: holder.clone(),
				to,
			});
			Ok(())
		}

		/// The pledge on `nft` if it still has effect at `now`, in Unix seconds.
		///
		/// A pledge has effect while `now` is below its `until`. An expired pledge stays on the
		/// record until the next move and has no effect.
		pub fn live_pledge(nft: &NftOf<T>, now: u64) -> Option<&Pledge<T::AccountId>> {
			nft.pledge.as_ref().filter(|pledge| pledge.until > now)
		}

		/// Pledge `nft`, the record the purse key `holder` holds, to `pledgee` until `until` and
		/// store it under the holder's key.
		///
		/// The state nonce advances, so an authorization signed before the pledge does not apply
		/// after it. `last_moved` restarts the rest time as a move does, so a run of pledges does
		/// not keep the priority of a rested instance. The move budget is the caller's to spend
		/// before the call.
		fn do_pledge(
			holder: T::AccountId,
			nft: NftOf<T>,
			pledgee: T::AccountId,
			until: u64,
		) -> DispatchResult {
			ensure!(pledgee != holder, Error::<T>::PledgeToSelf);
			Self::ensure_transferable(&nft)?;
			let now = T::UnixTime::now().as_secs();
			ensure!(
				now < until && until <= now.saturating_add(T::MaxPledgeDuration::get()),
				Error::<T>::PledgeExpiry
			);
			ensure!(Self::live_pledge(&nft, now).is_none(), Error::<T>::AlreadyPledged);
			let state_nonce =
				nft.state_nonce.checked_add(1).ok_or(Error::<T>::StateNonceOverflow)?;

			let (instance, collection) = (nft.instance, nft.collection);
			let pledge = Some(Pledge { pledgee: pledgee.clone(), until });
			NftsByOwner::<T>::insert(&holder, Nft { last_moved: now, state_nonce, pledge, ..nft });
			Self::deposit_event(Event::Pledged { instance, collection, holder, pledgee, until });
			Ok(())
		}

		/// Pledge `instance` on its current holder's authority, for the paid paths.
		///
		/// [`Self::pledge`] is the fee-less path and needs an `Origin::Nft`. This entry serves
		/// contract environments that establish holder consent by other means. It applies no
		/// consent check beyond `holder` currently holding `instance`, and it spends no feeless
		/// move, because the caller pays. Fails with [`Error::ContractHolding`] for an instance in
		/// [`ContractNfts`].
		pub fn do_pledge_by_holder(
			holder: &T::AccountId,
			instance: InstanceId,
			pledgee: T::AccountId,
			until: u64,
		) -> DispatchResult {
			let (nft, holding) =
				Self::nft_held_by(holder, instance).ok_or(Error::<T>::UnknownInstance)?;
			ensure!(holding == Holding::Purse, Error::<T>::ContractHolding);
			Self::do_pledge(holder.clone(), nft, pledgee, until)
		}

		/// Resolve `instance` and check that `pledgee` holds a pledge on it with effect now.
		///
		/// An instance in [`ContractNfts`] carries no pledge, so it fails with
		/// [`Error::NotPledgee`].
		fn pledged_to(
			pledgee: &T::AccountId,
			instance: InstanceId,
		) -> Result<(T::AccountId, NftOf<T>), DispatchError> {
			let (holder, nft, holding) =
				Self::holding_of(instance).ok_or(Error::<T>::UnknownInstance)?;
			ensure!(
				holding == Holding::Purse &&
					Self::live_pledge(&nft, T::UnixTime::now().as_secs())
						.is_some_and(|pledge| pledge.pledgee == *pledgee),
				Error::<T>::NotPledgee
			);
			Ok((holder, nft))
		}

		/// Move a pledged instance from its holder to `to`, on the pledgee's authority.
		///
		/// `to` is an empty purse key or a contract, which can be the pledgee itself. Only the
		/// account the pledge names can call it, and only while the pledge has effect. It is a
		/// paid move: the move budget refills and the pledge clears. No runtime call reaches it;
		/// a contract environment calls it for a pledgee that pays.
		pub fn do_seize(
			pledgee: &T::AccountId,
			instance: InstanceId,
			to: T::AccountId,
		) -> DispatchResult {
			let (holder, nft) = Self::pledged_to(pledgee, instance)?;
			ensure!(to != holder, Error::<T>::SelfTransfer);
			let destination = Self::destination_of(&to)?;
			Self::ensure_transferable(&nft)?;

			let collection = nft.collection;
			Self::make_paid_move((&holder, Holding::Purse), (&to, destination), nft)?;
			Self::deposit_event(Event::Seized {
				instance,
				collection,
				from: holder,
				to,
				pledgee: pledgee.clone(),
			});
			Ok(())
		}

		/// Drop a pledge on the pledgee's authority. The instance stays with its purse key.
		///
		/// Only the account the pledge names can call it, and only while the pledge has effect.
		/// The state nonce advances, so an authorization the holder signed during the pledge does
		/// not apply after it. No runtime call reaches it; a contract environment calls it.
		pub fn do_release(pledgee: &T::AccountId, instance: InstanceId) -> DispatchResult {
			let (holder, nft) = Self::pledged_to(pledgee, instance)?;
			let state_nonce =
				nft.state_nonce.checked_add(1).ok_or(Error::<T>::StateNonceOverflow)?;
			let collection = nft.collection;
			NftsByOwner::<T>::insert(&holder, Nft { state_nonce, pledge: None, ..nft });
			Self::deposit_event(Event::PledgeReleased {
				instance,
				collection,
				holder,
				pledgee: pledgee.clone(),
			});
			Ok(())
		}

		fn do_delete_item(
			owner: &T::AccountId,
			collection: CollectionId,
			item: ItemIndex,
		) -> DispatchResult {
			let mut info =
				Collections::<T>::get(collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == *owner, Error::<T>::NoPermission);
			let definition = ItemDefs::<T>::get(collection, item).ok_or(Error::<T>::UnknownItem)?;
			ensure!(definition.live_supply == 0, Error::<T>::ItemInUse);
			ensure!(definition.metadata_count == 0, Error::<T>::ItemMetadataNotEmpty);
			ensure!(
				ItemMetadata::<T>::iter_prefix((collection, item)).next().is_none(),
				Error::<T>::DeletionInvariant
			);

			info.item_count = info.item_count.checked_sub(1).ok_or(ArithmeticError::Underflow)?;
			info = Self::decrease_owner_deposit(info, definition.deposit)?;
			Collections::<T>::insert(collection, info);
			ItemDefs::<T>::remove(collection, item);
			Self::deposit_event(Event::ItemDeleted { collection, item });
			Ok(())
		}

		fn do_delete_collection(owner: &T::AccountId, collection: CollectionId) -> DispatchResult {
			let info = Collections::<T>::get(collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == *owner, Error::<T>::NoPermission);
			ensure!(info.item_count == 0, Error::<T>::CollectionItemsNotEmpty);
			ensure!(info.metadata_count == 0, Error::<T>::CollectionMetadataNotEmpty);
			ensure!(
				ItemDefs::<T>::iter_prefix(collection).next().is_none(),
				Error::<T>::DeletionInvariant
			);
			ensure!(
				CollectionMetadata::<T>::iter_prefix(collection).next().is_none(),
				Error::<T>::DeletionInvariant
			);
			ensure!(info.owner_deposit == info.collection_deposit, Error::<T>::DeletionInvariant);

			let CollectionInfo { owner, consideration, .. } = info;
			consideration.drop(&owner)?;
			Collections::<T>::remove(collection);
			T::OnCollectionDeleted::on_collection_deleted(collection);
			Self::deposit_event(Event::CollectionDeleted { collection });
			Ok(())
		}

		/// Mint an instance after enforcing collection ownership and that a purse key holds at
		/// most one instance.
		pub fn do_mint(
			owner: T::AccountId,
			collection: CollectionId,
			item: ItemIndex,
			to: T::AccountId,
			metadata: Vec<(MetadataKeyOf<T>, MetadataValueOf<T>)>,
		) -> Result<InstanceId, DispatchError> {
			let info = Collections::<T>::get(collection).ok_or(Error::<T>::UnknownCollection)?;
			ensure!(info.owner == owner, Error::<T>::NoPermission);
			Self::do_mint_inner(collection, item, to, metadata, true)
		}

		#[transactional]
		fn do_mint_inner(
			collection: CollectionId,
			item: ItemIndex,
			to: T::AccountId,
			metadata: Vec<(MetadataKeyOf<T>, MetadataValueOf<T>)>,
			with_deposit: bool,
		) -> Result<InstanceId, DispatchError> {
			ensure!(
				metadata.len() <= T::MaxInstanceMetadata::get() as usize,
				Error::<T>::TooManyInstanceMetadata
			);
			let mut info =
				Collections::<T>::get(collection).ok_or(Error::<T>::UnknownCollection)?;
			let mut definition =
				ItemDefs::<T>::get(collection, item).ok_or(Error::<T>::UnknownItem)?;
			let destination = Self::destination_of(&to)?;

			let instance = NextInstanceId::<T>::get();
			let next_instance = instance.checked_add(1).ok_or(Error::<T>::TooManyInstances)?;
			let next_supply = definition.supply.checked_add(1).ok_or(Error::<T>::SupplyOverflow)?;
			let next_live_supply =
				definition.live_supply.checked_add(1).ok_or(Error::<T>::SupplyOverflow)?;
			let now = T::UnixTime::now().as_secs();
			let nft = Nft {
				instance,
				collection,
				item,
				minted_at: now,
				last_moved: now,
				state_nonce: 0,
				moves: 0,
				pledge: None,
			};
			let instance_deposit = if with_deposit {
				// Four storage entries back one instance: `NftsByOwner`, the `Instances`
				// reverse index, `InstanceDeposits`, and `InstanceMetadataCount`. This measures
				// their logical encoded payload; the runtime's per-record base can price trie
				// and hash-prefix overhead. The deposit does not follow the instance when it
				// moves, so every entry is priced at its larger shape: the NFT at its largest,
				// because the holder can grow it with a pledge, the holder entry as a
				// `ContractNfts` key, and the `Instances` value as a contract location. A
				// deposit taken before version 4 does not cover the pledge; see
				// `migration::v4`.
				let location = Location::Contract { holder: to.clone(), collection };
				let contract_key = (&to, collection, instance);
				let record_size = NftOf::<T>::max_encoded_len()
					.saturating_add(contract_key.encoded_size())
					.saturating_add(location.encoded_size())
					.saturating_add(instance.encoded_size().saturating_mul(3))
					.saturating_add(BalanceOf::<T>::max_encoded_len())
					.saturating_add(u32::max_encoded_len());
				let deposit = T::InstanceDeposit::convert(Footprint::from_parts(4, record_size));
				info = Self::increase_owner_deposit(info, deposit)?;
				Some(deposit)
			} else {
				None
			};

			definition.supply = next_supply;
			definition.live_supply = next_live_supply;
			NextInstanceId::<T>::put(next_instance);
			let collection_owner = info.owner.clone();
			Collections::<T>::insert(collection, info);
			ItemDefs::<T>::insert(collection, item, definition);
			Self::place(&to, &nft, destination);
			InstanceMetadataCount::<T>::insert(instance, 0);
			if let Some(deposit) = instance_deposit {
				InstanceDeposits::<T>::insert(instance, deposit);
			}
			for (key, value) in metadata {
				Self::do_set_instance_metadata(
					&collection_owner,
					instance,
					key,
					Some(value),
					with_deposit,
				)?;
			}
			Self::deposit_event(Event::Minted { instance, collection, item, owner: to });
			Ok(instance)
		}
	}

	impl<T: Config> crate::MintWithoutDeposit<T::AccountId> for Pallet<T> {
		type MetadataKey = MetadataKeyOf<T>;
		type MetadataValue = MetadataValueOf<T>;

		fn mint_without_deposit(
			collection: CollectionId,
			item: ItemIndex,
			to: T::AccountId,
			metadata: Vec<(Self::MetadataKey, Self::MetadataValue)>,
		) -> Result<InstanceId, DispatchError> {
			ensure!(Collections::<T>::contains_key(collection), Error::<T>::UnknownCollection);
			Self::do_mint_inner(collection, item, to, metadata, false)
		}

		fn mint_hook_weight(pairs: u32) -> frame_support::weights::Weight {
			T::OnPurseOccupied::on_purse_occupied_weight()
				.saturating_add(T::MetadataPolicy::validate_weight(pairs))
		}

		/// A contract, which also writes [`ContractNftCount`].
		#[cfg(feature = "runtime-benchmarks")]
		fn set_worst_case_destination(to: &T::AccountId) {
			T::ContractAccounts::set_contract(to);
		}
	}

	impl<T: Config> crate::InspectCollection<T::AccountId> for Pallet<T> {
		fn collection_owner(collection: CollectionId) -> Option<T::AccountId> {
			Collections::<T>::get(collection).map(|info| info.owner)
		}

		fn item_draw_bounds(collection: CollectionId) -> Option<(ItemIndex, u32)> {
			Collections::<T>::get(collection).map(|info| (info.next_item_index, info.item_count))
		}

		fn item_exists(collection: CollectionId, item: ItemIndex) -> bool {
			ItemDefs::<T>::contains_key(collection, item)
		}
	}

	#[cfg(any(test, feature = "try-runtime"))]
	impl<T: Config> Pallet<T> {
		/// Check allocation counters, catalogue references, ownership indexes, deposits, locks,
		/// and metadata references.
		pub(crate) fn do_try_state() -> Result<(), TryRuntimeError> {
			let next_collection = NextCollectionId::<T>::get();
			let next_instance = NextInstanceId::<T>::get();
			let mut expected_collection_deposits = BTreeMap::<CollectionId, BalanceOf<T>>::new();

			for (collection, info) in Collections::<T>::iter() {
				if collection >= next_collection {
					return Err(TryRuntimeError::Other(
						"collection identifier is not below NextCollectionId",
					));
				}
				expected_collection_deposits.insert(collection, info.collection_deposit);
			}

			let mut actual_item_counts = BTreeMap::<CollectionId, u32>::new();
			for (collection, item, definition) in ItemDefs::<T>::iter() {
				let info = Collections::<T>::get(collection)
					.ok_or(TryRuntimeError::Other("ItemDefs entry has no matching collection"))?;
				if item >= info.next_item_index {
					return Err(TryRuntimeError::Other(
						"item index is not below the collection's next item index",
					));
				}
				if definition.live_supply > definition.supply {
					return Err(TryRuntimeError::Other(
						"item live supply exceeds its minted supply",
					));
				}
				let item_count = actual_item_counts.entry(collection).or_default();
				*item_count = item_count
					.checked_add(1)
					.ok_or(TryRuntimeError::Other("collection item count overflowed"))?;
				let expected = expected_collection_deposits
					.get_mut(&collection)
					.ok_or(TryRuntimeError::Other("ItemDefs entry has no deposit aggregate"))?;
				*expected = expected
					.checked_add(&definition.deposit)
					.ok_or(TryRuntimeError::Other("collection deposit aggregate overflowed"))?;
			}
			for (collection, info) in Collections::<T>::iter() {
				let actual = actual_item_counts.get(&collection).copied().unwrap_or_default();
				if info.item_count != actual {
					return Err(TryRuntimeError::Other(
						"collection item count does not match stored definitions",
					));
				}
			}

			let mut live_by_item = BTreeMap::<(CollectionId, ItemIndex), u64>::new();
			for (owner, nft) in NftsByOwner::<T>::iter() {
				if nft.instance >= next_instance {
					return Err(TryRuntimeError::Other("NFT instance is not below NextInstanceId"));
				}
				if Instances::<T>::get(nft.instance) != Some(Location::Purse(owner.clone())) {
					return Err(TryRuntimeError::Other(
						"NftsByOwner entry has no matching Instances entry",
					));
				}
				let definition = ItemDefs::<T>::get(nft.collection, nft.item)
					.ok_or(TryRuntimeError::Other("NFT has no matching item definition"))?;
				// An expired pledge stays until the next move, so the checks cover it too.
				if let Some(pledge) = &nft.pledge {
					if pledge.pledgee == owner {
						return Err(TryRuntimeError::Other("NFT is pledged to its own holder"));
					}
					if definition.transferability != Transferability::Transferable {
						return Err(TryRuntimeError::Other("a soulbound NFT carries a pledge"));
					}
				}
				let live = live_by_item.entry((nft.collection, nft.item)).or_default();
				*live += 1;
				if *live > u64::from(definition.live_supply) {
					return Err(TryRuntimeError::Other(
						"item live supply is below its stored instance count",
					));
				}
			}
			let mut contract_counts = BTreeMap::<(T::AccountId, CollectionId), u32>::new();
			for ((holder, collection, instance), nft) in ContractNfts::<T>::iter() {
				if nft.instance != instance || nft.collection != collection {
					return Err(TryRuntimeError::Other(
						"ContractNfts entry is keyed by a different collection or instance",
					));
				}
				if instance >= next_instance {
					return Err(TryRuntimeError::Other("NFT instance is not below NextInstanceId"));
				}
				let location = Location::Contract { holder: holder.clone(), collection };
				if Instances::<T>::get(instance) != Some(location) {
					return Err(TryRuntimeError::Other(
						"ContractNfts entry has no matching Instances entry",
					));
				}
				if nft.pledge.is_some() {
					return Err(TryRuntimeError::Other("ContractNfts entry carries a pledge"));
				}
				let definition = ItemDefs::<T>::get(nft.collection, nft.item)
					.ok_or(TryRuntimeError::Other("NFT has no matching item definition"))?;
				let live = live_by_item.entry((nft.collection, nft.item)).or_default();
				*live += 1;
				if *live > u64::from(definition.live_supply) {
					return Err(TryRuntimeError::Other(
						"item live supply is below its stored instance count",
					));
				}
				*contract_counts.entry((holder, nft.collection)).or_default() += 1;
			}
			for (holder, collection, count) in ContractNftCount::<T>::iter() {
				if contract_counts.remove(&(holder, collection)) != Some(count) {
					return Err(TryRuntimeError::Other(
						"ContractNftCount does not match stored ContractNfts entries",
					));
				}
			}
			if !contract_counts.is_empty() {
				return Err(TryRuntimeError::Other(
					"ContractNfts entries have no ContractNftCount entry",
				));
			}

			for (collection, item, definition) in ItemDefs::<T>::iter() {
				let actual = live_by_item.get(&(collection, item)).copied().unwrap_or_default();
				if u64::from(definition.live_supply) != actual {
					return Err(TryRuntimeError::Other(
						"item live supply does not match stored instances",
					));
				}
			}

			for (instance, location) in Instances::<T>::iter() {
				if instance >= next_instance {
					return Err(TryRuntimeError::Other(
						"Instances identifier is not below NextInstanceId",
					));
				}
				if !InstanceMetadataCount::<T>::contains_key(instance) {
					return Err(TryRuntimeError::Other("live instance has no metadata count entry"));
				}
				if Self::nft_at(&location, instance).is_none() {
					return Err(TryRuntimeError::Other(
						"Instances entry has no matching NftsByOwner or ContractNfts entry",
					));
				}
			}

			for (instance, deposit) in InstanceDeposits::<T>::iter() {
				if instance >= next_instance {
					return Err(TryRuntimeError::Other(
						"InstanceDeposits identifier is not below NextInstanceId",
					));
				}
				if !Instances::<T>::contains_key(instance) {
					return Err(TryRuntimeError::Other(
						"InstanceDeposits entry has no matching instance",
					));
				}
				let location = Instances::<T>::get(instance).ok_or(TryRuntimeError::Other(
					"InstanceDeposits entry has no matching owner",
				))?;
				let (nft, _) = Self::nft_at(&location, instance)
					.ok_or(TryRuntimeError::Other("InstanceDeposits entry has no matching NFT"))?;
				let expected = expected_collection_deposits.get_mut(&nft.collection).ok_or(
					TryRuntimeError::Other(
						"InstanceDeposits entry has no collection deposit aggregate",
					),
				)?;
				*expected = expected
					.checked_add(&deposit)
					.ok_or(TryRuntimeError::Other("collection deposit aggregate overflowed"))?;
			}

			let mut actual_instance_metadata_counts = BTreeMap::<InstanceId, u32>::new();
			for (instance, _, entry) in InstanceMetadata::<T>::iter() {
				if instance >= next_instance {
					return Err(TryRuntimeError::Other(
						"InstanceMetadata identifier is not below NextInstanceId",
					));
				}
				let location = Instances::<T>::get(instance).ok_or(TryRuntimeError::Other(
					"InstanceMetadata entry has no matching instance",
				))?;
				let (nft, _) = Self::nft_at(&location, instance)
					.ok_or(TryRuntimeError::Other("InstanceMetadata entry has no matching NFT"))?;
				let count = actual_instance_metadata_counts.entry(instance).or_default();
				*count = count
					.checked_add(1)
					.ok_or(TryRuntimeError::Other("instance metadata count overflowed"))?;
				if *count > T::MaxInstanceMetadata::get() {
					return Err(TryRuntimeError::Other(
						"instance metadata count exceeds configured maximum",
					));
				}
				let expected = expected_collection_deposits.get_mut(&nft.collection).ok_or(
					TryRuntimeError::Other("InstanceMetadata entry has no deposit aggregate"),
				)?;
				*expected = expected
					.checked_add(&entry.deposit)
					.ok_or(TryRuntimeError::Other("collection deposit aggregate overflowed"))?;
			}

			for (instance, declared_count) in InstanceMetadataCount::<T>::iter() {
				if !Instances::<T>::contains_key(instance) {
					return Err(TryRuntimeError::Other(
						"InstanceMetadataCount entry has no matching instance",
					));
				}
				let actual_count =
					actual_instance_metadata_counts.get(&instance).copied().unwrap_or_default();
				if declared_count != actual_count {
					return Err(TryRuntimeError::Other(
						"instance metadata count does not match stored entries",
					));
				}
				if declared_count > T::MaxInstanceMetadata::get() {
					return Err(TryRuntimeError::Other(
						"instance metadata count exceeds configured maximum",
					));
				}
			}

			for (owner, lock) in Locked::<T>::iter() {
				if !NftsByOwner::<T>::contains_key(owner) {
					return Err(TryRuntimeError::Other("Locked entry has no matching NFT"));
				}
				if lock.retries == 0 {
					return Err(TryRuntimeError::Other("Locked retry count must begin at one"));
				}
			}

			let mut actual_collection_metadata_counts = BTreeMap::<CollectionId, u32>::new();
			for (collection, _, entry) in CollectionMetadata::<T>::iter() {
				if !Collections::<T>::contains_key(collection) {
					return Err(TryRuntimeError::Other(
						"CollectionMetadata entry has no matching collection",
					));
				}
				let count = actual_collection_metadata_counts.entry(collection).or_default();
				*count = count
					.checked_add(1)
					.ok_or(TryRuntimeError::Other("collection metadata count overflowed"))?;
				let expected = expected_collection_deposits.get_mut(&collection).ok_or(
					TryRuntimeError::Other("CollectionMetadata entry has no deposit aggregate"),
				)?;
				*expected = expected
					.checked_add(&entry.deposit)
					.ok_or(TryRuntimeError::Other("collection deposit aggregate overflowed"))?;
			}
			for (collection, info) in Collections::<T>::iter() {
				let actual =
					actual_collection_metadata_counts.get(&collection).copied().unwrap_or_default();
				if info.metadata_count != actual {
					return Err(TryRuntimeError::Other(
						"collection metadata count does not match stored entries",
					));
				}
				if info.metadata_count > T::MaxCollectionMetadata::get() {
					return Err(TryRuntimeError::Other(
						"collection metadata count exceeds configured maximum",
					));
				}
			}

			let mut actual_item_metadata_counts = BTreeMap::<(CollectionId, ItemIndex), u32>::new();
			for ((collection, item, _), entry) in ItemMetadata::<T>::iter() {
				if !Collections::<T>::contains_key(collection) {
					return Err(TryRuntimeError::Other(
						"ItemMetadata entry has no matching collection",
					));
				}
				if !ItemDefs::<T>::contains_key(collection, item) {
					return Err(TryRuntimeError::Other(
						"ItemMetadata entry has no matching item definition",
					));
				}
				let count = actual_item_metadata_counts.entry((collection, item)).or_default();
				*count = count
					.checked_add(1)
					.ok_or(TryRuntimeError::Other("item metadata count overflowed"))?;
				let expected = expected_collection_deposits
					.get_mut(&collection)
					.ok_or(TryRuntimeError::Other("ItemMetadata entry has no deposit aggregate"))?;
				*expected = expected
					.checked_add(&entry.deposit)
					.ok_or(TryRuntimeError::Other("collection deposit aggregate overflowed"))?;
			}
			for (collection, item, definition) in ItemDefs::<T>::iter() {
				let actual = actual_item_metadata_counts
					.get(&(collection, item))
					.copied()
					.unwrap_or_default();
				if definition.metadata_count != actual {
					return Err(TryRuntimeError::Other(
						"item metadata count does not match stored entries",
					));
				}
				if definition.metadata_count > T::MaxItemMetadata::get() {
					return Err(TryRuntimeError::Other(
						"item metadata count exceeds configured maximum",
					));
				}
			}

			for (collection, info) in Collections::<T>::iter() {
				let expected = expected_collection_deposits
					.get(&collection)
					.ok_or(TryRuntimeError::Other("collection has no deposit aggregate"))?;
				if info.owner_deposit != *expected {
					return Err(TryRuntimeError::Other(
						"collection owner deposit does not match its stored components",
					));
				}
			}

			Ok(())
		}
	}
}
