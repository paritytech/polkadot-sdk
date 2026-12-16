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

//! Benchmarks for `indiv_pallet_scarcity`.

extern crate alloc;

use alloc::{vec, vec::Vec};
use codec::Encode;
use frame_benchmarking::v2::*;
use frame_support::{
	dispatch::{DispatchInfo, GetDispatchInfo, PostDispatchInfo},
	ensure,
	storage::unhashed,
	traits::{Consideration, Get, StorageVersion, UnixTime},
};
use frame_system::RawOrigin;
use sp_runtime::{
	traits::{Bounded, Dispatchable, TransactionExtension, TxBaseImplication},
	transaction_validity::TransactionSource,
	DispatchError,
};

use super::*;
use crate::{
	extension::{AsScarcity, AsScarcityInfo},
	migration::{
		v3::{old, MigrateToLocations},
		v4::{Cursor, MigrateToPledges},
	},
};

fn metadata_key<T: Config>(seed: u32) -> MetadataKeyOf<T> {
	let mut bytes = vec![0; T::MaxKeyLen::get() as usize];
	for (destination, source) in bytes.iter_mut().zip(seed.to_le_bytes()) {
		*destination = source;
	}
	bytes.try_into().expect("key uses the configured maximum length")
}

fn metadata_value<T: Config>(byte: u8, len: u32) -> MetadataValueOf<T> {
	vec![byte; len as usize].try_into().expect("value length is benchmark-bounded")
}

fn fund<T: Config>(account: &T::AccountId) {
	T::Consideration::ensure_successful(account, BalanceOf::<T>::max_value() / 4u32.into());
}

fn create_definition<T: Config>(
	owner: &T::AccountId,
) -> Result<(CollectionId, ItemIndex), BenchmarkError> {
	fund::<T>(owner);
	let collection = Pallet::<T>::do_create_collection(owner.clone())?;
	let item = Pallet::<T>::do_define_item(
		owner.clone(),
		collection,
		Transferability::Transferable,
		Vec::new(),
	)?;
	Ok((collection, item))
}

/// The latest `until` a pledge made now may name.
fn longest_pledge<T: Config>() -> u64 {
	T::UnixTime::now().as_secs().saturating_add(T::MaxPledgeDuration::get())
}

/// Mint an instance from a new definition of `owner` into `holder` and pledge it to `pledgee`.
fn mint_pledged<T: Config>(
	owner: &T::AccountId,
	holder: &T::AccountId,
	pledgee: &T::AccountId,
) -> Result<InstanceId, BenchmarkError> {
	let (collection, item) = create_definition::<T>(owner)?;
	let instance =
		Pallet::<T>::do_mint(owner.clone(), collection, item, holder.clone(), Vec::new())?;
	let nft = NftsByOwner::<T>::take(holder).expect("holder has the minted NFT");
	let origin: T::RuntimeOrigin = Origin::<T>::Nft { owner: holder.clone(), nft }.into();
	Pallet::<T>::pledge(origin, pledgee.clone(), longest_pledge::<T>()).map_err(|e| e.error)?;
	Ok(instance)
}

/// The instance `instance` as `holder` holds it, in either map.
fn held<T: Config>(holder: &T::AccountId, instance: InstanceId) -> Option<NftOf<T>> {
	Pallet::<T>::nft_held_by(holder, instance).map(|(nft, _)| nft)
}

/// The instance `instance`, after a check that `holder` holds it.
fn assert_held<T: Config>(holder: &T::AccountId, instance: InstanceId) -> NftOf<T> {
	held::<T>(holder, instance).expect("holder holds the instance")
}

#[benchmarks(
	where
		T::RuntimeCall: From<Call<T>>
			+ Dispatchable<Info = DispatchInfo, PostInfo = PostDispatchInfo>
			+ GetDispatchInfo,
)]
mod benchmarks {
	use super::*;

	#[benchmark]
	fn create_collection() {
		let caller: T::AccountId = whitelisted_caller();
		fund::<T>(&caller);

		#[extrinsic_call]
		_(RawOrigin::Signed(caller.clone()));

		assert_eq!(NextCollectionId::<T>::get(), 1);
		assert_eq!(Collections::<T>::get(0).map(|info| info.owner), Some(caller));
	}

	#[benchmark]
	fn define_item(m: Linear<0, { T::MaxItemMetadata::get() }>) -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		fund::<T>(&caller);
		let collection = Pallet::<T>::do_create_collection(caller.clone())?;
		let metadata = (0..m)
			.map(|index| {
				let key = metadata_key::<T>(index);
				let value = metadata_value::<T>(0x42, T::MaxValueLen::get());
				(key, value)
			})
			.collect::<Vec<_>>();

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), collection, Transferability::Transferable, metadata);

		assert!(ItemDefs::<T>::contains_key(collection, 0));
		assert_eq!(ItemMetadata::<T>::iter_prefix((collection, 0)).count(), m as usize);
		Ok(())
	}

	#[benchmark]
	fn mint(m: Linear<0, { T::MaxInstanceMetadata::get() }>) -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let caller: T::AccountId = whitelisted_caller();
		let destination: T::AccountId = account("destination", 0, 0);
		NftsByOwner::<T>::remove(&destination);
		let (collection, item) = create_definition::<T>(&caller)?;
		T::ContractAccounts::set_contract(&destination);
		let metadata = (0..m)
			.map(|index| {
				let key = metadata_key::<T>(index);
				let value = metadata_value::<T>(0x44, T::MaxValueLen::get());
				(key, value)
			})
			.collect::<Vec<_>>();
		let instance = NextInstanceId::<T>::get();

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), collection, item, destination.clone(), metadata);

		assert_held::<T>(&destination, instance);
		assert_eq!(InstanceMetadataCount::<T>::get(instance), m);
		Ok(())
	}

	#[benchmark]
	fn transfer() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = whitelisted_caller();
		let destination: T::AccountId = account("destination", 0, 0);
		NftsByOwner::<T>::remove(&destination);
		let (collection, item) = create_definition::<T>(&owner)?;
		T::ContractAccounts::set_contract(&destination);
		Pallet::<T>::do_mint(owner.clone(), collection, item, owner.clone(), Vec::new())?;
		let nft = NftsByOwner::<T>::take(&owner).expect("owner has the minted NFT");
		let instance = nft.instance;
		let origin: T::RuntimeOrigin = Origin::<T>::Nft { owner, nft }.into();

		#[extrinsic_call]
		_(origin, destination.clone());

		assert_held::<T>(&destination, instance);
		Ok(())
	}

	#[benchmark]
	fn burn(m: Linear<0, { T::MaxInstanceMetadata::get() }>) -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = whitelisted_caller();
		let (collection, item) = create_definition::<T>(&owner)?;
		let metadata = (0..m)
			.map(|index| {
				let key = metadata_key::<T>(index);
				let value = metadata_value::<T>(0x44, T::MaxValueLen::get());
				(key, value)
			})
			.collect::<Vec<_>>();
		Pallet::<T>::do_mint(owner.clone(), collection, item, owner.clone(), metadata)?;
		let nft = NftsByOwner::<T>::take(&owner).expect("owner has the minted NFT");
		let instance = nft.instance;
		assert!(InstanceDeposits::<T>::contains_key(instance));
		assert_eq!(InstanceMetadataCount::<T>::get(instance), m);
		let origin: T::RuntimeOrigin = Origin::<T>::Nft { owner, nft }.into();

		#[extrinsic_call]
		_(origin);

		assert!(!Instances::<T>::contains_key(instance));
		assert!(!InstanceDeposits::<T>::contains_key(instance));
		assert!(!InstanceMetadataCount::<T>::contains_key(instance));
		assert_eq!(InstanceMetadata::<T>::iter_prefix(instance).count(), 0);
		Ok(())
	}

	#[benchmark]
	fn nominate_collection_owner() -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		let nominee: T::AccountId = account("nominee", 0, 0);
		fund::<T>(&caller);
		let collection = Pallet::<T>::do_create_collection(caller.clone())?;

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), collection, Some(nominee.clone()));

		assert_eq!(
			Collections::<T>::get(collection).and_then(|info| info.pending_owner),
			Some(nominee),
		);
		Ok(())
	}

	#[benchmark]
	fn set_collection_metadata() -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		fund::<T>(&caller);
		let collection = Pallet::<T>::do_create_collection(caller.clone())?;
		let key = metadata_key::<T>(0);
		let value = metadata_value::<T>(0x22, T::MaxValueLen::get());

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), collection, key.clone(), Some(value.clone()));

		assert_eq!(Pallet::<T>::collection_metadata_of(collection, &key), Some(value));
		frame_system::Pallet::<T>::assert_last_event(
			Event::<T>::CollectionMetadataSet { collection, key }.into(),
		);
		Ok(())
	}

	#[benchmark]
	fn set_item_metadata() -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		let (collection, item) = create_definition::<T>(&caller)?;
		let key = metadata_key::<T>(0);
		let value = metadata_value::<T>(0x22, T::MaxValueLen::get());

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), collection, item, key.clone(), Some(value.clone()));

		assert_eq!(Pallet::<T>::item_metadata_of(collection, item, &key), Some(value));
		frame_system::Pallet::<T>::assert_last_event(
			Event::<T>::ItemMetadataSet { collection, item, key }.into(),
		);
		Ok(())
	}

	#[benchmark]
	fn set_instance_metadata() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let caller: T::AccountId = whitelisted_caller();
		let destination: T::AccountId = account("destination", 0, 0);
		let (collection, item) = create_definition::<T>(&caller)?;
		T::ContractAccounts::set_contract(&destination);
		let instance =
			Pallet::<T>::do_mint(caller.clone(), collection, item, destination, Vec::new())?;
		let key = metadata_key::<T>(0);
		let value = metadata_value::<T>(0x66, T::MaxValueLen::get());

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), instance, key.clone(), Some(value.clone()));

		assert_eq!(Pallet::<T>::instance_metadata_of(instance, &key), Some(value));
		frame_system::Pallet::<T>::assert_last_event(
			Event::<T>::InstanceMetadataSet { instance, key }.into(),
		);
		Ok(())
	}

	#[benchmark]
	fn force_burn(m: Linear<0, { T::MaxInstanceMetadata::get() }>) -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let caller: T::AccountId = whitelisted_caller();
		let destination: T::AccountId = account("destination", 0, 0);
		let (collection, item) = create_definition::<T>(&caller)?;
		T::ContractAccounts::set_contract(&destination);
		let metadata = (0..m)
			.map(|index| {
				let key = metadata_key::<T>(index);
				let value = metadata_value::<T>(0x55, T::MaxValueLen::get());
				(key, value)
			})
			.collect::<Vec<_>>();
		let instance =
			Pallet::<T>::do_mint(caller.clone(), collection, item, destination.clone(), metadata)?;

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), instance);

		assert!(held::<T>(&destination, instance).is_none());
		assert!(!Instances::<T>::contains_key(instance));
		assert_eq!(InstanceMetadata::<T>::iter_prefix(instance).count(), 0);
		Ok(())
	}

	#[benchmark]
	fn force_transfer() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let caller: T::AccountId = whitelisted_caller();
		let from: T::AccountId = account("from", 0, 0);
		let to: T::AccountId = account("to", 0, 0);
		NftsByOwner::<T>::remove(&to);
		let (collection, item) = create_definition::<T>(&caller)?;
		T::ContractAccounts::set_contract(&from);
		T::ContractAccounts::set_contract(&to);
		let instance =
			Pallet::<T>::do_mint(caller.clone(), collection, item, from.clone(), Vec::new())?;
		// A runtime without contracts measures a purse source, whose worst case clears a lock.
		Locked::<T>::insert(&from, LockInfo { retries: u8::MAX, until: u64::MAX });

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), instance, to.clone());

		assert_eq!(assert_held::<T>(&to, instance).state_nonce, 1);
		assert!(held::<T>(&from, instance).is_none());
		Ok(())
	}

	/// Contract environments charge this weight for `do_transfer_by_holder` too. The extrinsic
	/// adds only the signed-origin check.
	#[benchmark]
	fn transfer_by_holder() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = account("owner", 0, 0);
		let from: T::AccountId = whitelisted_caller();
		let to: T::AccountId = account("to", 0, 0);
		NftsByOwner::<T>::remove(&to);
		let (collection, item) = create_definition::<T>(&owner)?;
		T::ContractAccounts::set_contract(&from);
		T::ContractAccounts::set_contract(&to);
		let instance =
			Pallet::<T>::do_mint(owner.clone(), collection, item, from.clone(), Vec::new())?;
		// A runtime without contracts measures a purse source, whose worst case clears a lock.
		Locked::<T>::insert(&from, LockInfo { retries: u8::MAX, until: u64::MAX });

		#[extrinsic_call]
		_(RawOrigin::Signed(from.clone()), instance, to.clone());

		assert_eq!(assert_held::<T>(&to, instance).state_nonce, 1);
		assert!(held::<T>(&from, instance).is_none());
		Ok(())
	}

	#[benchmark]
	fn pledge() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = whitelisted_caller();
		let pledgee: T::AccountId = account("pledgee", 0, 0);
		let (collection, item) = create_definition::<T>(&owner)?;
		Pallet::<T>::do_mint(owner.clone(), collection, item, owner.clone(), Vec::new())?;
		let nft = NftsByOwner::<T>::take(&owner).expect("owner has the minted NFT");
		let until = longest_pledge::<T>();
		let origin: T::RuntimeOrigin = Origin::<T>::Nft { owner: owner.clone(), nft }.into();

		#[extrinsic_call]
		_(origin, pledgee.clone(), until);

		assert_eq!(
			NftsByOwner::<T>::get(&owner).and_then(|nft| nft.pledge),
			Some(Pledge { pledgee, until })
		);
		Ok(())
	}

	/// Contract environments charge this weight for `do_seize`, which no extrinsic reaches.
	#[benchmark]
	fn seize() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = account("owner", 0, 0);
		let holder: T::AccountId = whitelisted_caller();
		let pledgee: T::AccountId = account("pledgee", 0, 0);
		let to: T::AccountId = account("to", 0, 0);
		NftsByOwner::<T>::remove(&to);
		let instance = mint_pledged::<T>(&owner, &holder, &pledgee)?;
		// A contract destination also writes `ContractNftCount`.
		T::ContractAccounts::set_contract(&to);
		// Worst case clears a lock on the source purse.
		Locked::<T>::insert(&holder, LockInfo { retries: u8::MAX, until: u64::MAX });

		#[block]
		{
			Pallet::<T>::do_seize(&pledgee, instance, to.clone())?;
		}

		assert_eq!(assert_held::<T>(&to, instance).pledge, None);
		assert!(held::<T>(&holder, instance).is_none());
		assert!(!Locked::<T>::contains_key(&holder));
		Ok(())
	}

	/// Contract environments charge this weight for `do_release`, which no extrinsic reaches.
	#[benchmark]
	fn release() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = account("owner", 0, 0);
		let holder: T::AccountId = whitelisted_caller();
		let pledgee: T::AccountId = account("pledgee", 0, 0);
		let instance = mint_pledged::<T>(&owner, &holder, &pledgee)?;

		#[block]
		{
			Pallet::<T>::do_release(&pledgee, instance)?;
		}

		let nft = NftsByOwner::<T>::get(&holder).expect("the holder keeps the NFT");
		assert_eq!(nft.instance, instance);
		assert_eq!(nft.pledge, None);
		Ok(())
	}

	#[benchmark]
	fn delete_item() -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		let (collection, item) = create_definition::<T>(&caller)?;

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), collection, item);

		assert!(!ItemDefs::<T>::contains_key(collection, item));
		assert_eq!(Collections::<T>::get(collection).map(|info| info.item_count), Some(0));
		Ok(())
	}

	#[benchmark]
	fn delete_collection() -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		fund::<T>(&caller);
		let collection = Pallet::<T>::do_create_collection(caller.clone())?;

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), collection);

		assert!(!Collections::<T>::contains_key(collection));
		Ok(())
	}

	#[benchmark]
	fn claim_collection_ownership() -> Result<(), BenchmarkError> {
		let owner: T::AccountId = whitelisted_caller();
		let new_owner: T::AccountId = account("new_owner", 0, 0);
		fund::<T>(&owner);
		fund::<T>(&new_owner);
		let collection = Pallet::<T>::do_create_collection(owner.clone())?;
		Pallet::<T>::nominate_collection_owner(
			RawOrigin::Signed(owner.clone()).into(),
			collection,
			Some(new_owner.clone()),
		)?;

		#[extrinsic_call]
		_(RawOrigin::Signed(new_owner.clone()), collection);

		let info = Collections::<T>::get(collection).expect("collection remains after claim");
		assert_eq!(info.owner, new_owner);
		assert_eq!(info.pending_owner, None);
		Ok(())
	}

	/// Measured on a transfer. The transfer arm of `validate` reads everything the pledge and
	/// burn arms read and the destination key on top, so this weight bounds all three.
	#[benchmark]
	fn as_scarcity_pipeline() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = whitelisted_caller();
		let destination: T::AccountId = account("destination", 0, 0);
		NftsByOwner::<T>::remove(&destination);
		let (collection, item) = create_definition::<T>(&owner)?;
		Pallet::<T>::do_mint(owner.clone(), collection, item, owner.clone(), Vec::new())?;
		Locked::<T>::insert(&owner, LockInfo { retries: u8::MAX, until: 0 });
		let nft = NftsByOwner::<T>::get(&owner).expect("owner has the minted NFT");

		let call: T::RuntimeCall = Call::<T>::transfer { to: destination }.into();
		let info = call.get_dispatch_info();
		let extension = AsScarcity::<T>::new(Some(AsScarcityInfo::AsNft {
			instance: nft.instance,
			state_nonce: nft.state_nonce,
		}));
		let origin: T::RuntimeOrigin = RawOrigin::Signed(owner.clone()).into();
		let failed_dispatch = Err(DispatchError::Other("benchmark failure"));

		#[block]
		{
			let (_, val, origin) = extension
				.validate(
					origin,
					&call,
					&info,
					0,
					(),
					&TxBaseImplication(()),
					TransactionSource::External,
				)
				.expect("worst-case scarcity transfer validates");
			let pre = extension
				.prepare(val, &origin, &call, &info, 0)
				.expect("validated NFT is prepared");
			AsScarcity::<T>::post_dispatch_details(
				pre,
				&info,
				&Default::default(),
				0,
				&failed_dispatch,
			)
			.expect("failed dispatch is restored and locked");
		}

		assert!(NftsByOwner::<T>::contains_key(&owner));
		assert_eq!(Locked::<T>::get(&owner).map(|lock| lock.retries), Some(u8::MAX));
		Ok(())
	}

	/// The step that rewrites a valid entry: it reads the entry and its purse and writes the entry.
	#[benchmark]
	fn migrate_location() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = whitelisted_caller();
		let holder: T::AccountId = account("holder", 0, 0);
		let (collection, item) = create_definition::<T>(&owner)?;
		Pallet::<T>::do_mint(owner, collection, item, holder.clone(), Vec::new())?;
		let instance = NftsByOwner::<T>::get(&holder).expect("holder has the minted NFT").instance;
		old::Instances::<T>::insert(instance, &holder);
		StorageVersion::new(2).put::<Pallet<T>>();

		#[block]
		{
			MigrateToLocations::<T>::translate_next(None);
		}

		assert_eq!(Instances::<T>::get(instance), Some(Location::Purse(holder)));
		Ok(())
	}

	/// The step that finds no purse key after the cursor and translates the first contract NFT.
	#[benchmark]
	fn migrate_pledge() -> Result<(), BenchmarkError> {
		T::BenchmarkHelper::set_unix_time(1);
		let owner: T::AccountId = whitelisted_caller();
		let purse: T::AccountId = account("purse", 0, 0);
		let contract: T::AccountId = account("contract", 0, 0);
		let (collection, item) = create_definition::<T>(&owner)?;
		Pallet::<T>::do_mint(owner.clone(), collection, item, purse.clone(), Vec::new())?;
		T::ContractAccounts::set_contract(&contract);
		let instance = Pallet::<T>::do_mint(owner, collection, item, contract.clone(), Vec::new())?;
		let nft = assert_held::<T>(&contract, instance);
		ensure!(nft.pledge.is_none(), BenchmarkError::Stop("the NFT is pledged"));
		let mut old = nft.encode();
		// The trailing byte is the `None` pledge, which an NFT stored before version 4 lacks.
		old.pop();
		let key = ContractNfts::<T>::hashed_key_for((&contract, collection, instance));
		unhashed::put_raw(&key, &old);
		StorageVersion::new(3).put::<Pallet<T>>();

		#[block]
		{
			MigrateToPledges::<T>::translate_next(Some(Cursor::Purse(purse)));
		}

		assert_eq!(assert_held::<T>(&contract, instance).pledge, None);
		Ok(())
	}

	impl_benchmark_test_suite!(Pallet, crate::mock::new_test_ext(), crate::mock::Test);
}
