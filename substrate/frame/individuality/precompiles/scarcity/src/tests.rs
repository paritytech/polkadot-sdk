// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Individuality.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use super::*;
use crate::mock::*;

use frame_support::{assert_ok, traits::Currency};
use indiv_pallet_scarcity::{ContractNftCount, Instances, Location};
use pallet_revive::{
	precompiles::alloy::{
		primitives::Bytes,
		sol_types::{Revert, SolCall, SolError, SolInterface},
	},
	sp_runtime::Weight,
	ExecConfig, TransactionLimits,
};
use sp_runtime::AccountId32;
use IScarcityCollection::IScarcityCollectionCalls;
use IScarcityFactory::IScarcityFactoryCalls;

fn key(bytes: &[u8]) -> MetadataKeyOf<Test> {
	bytes.to_vec().try_into().unwrap()
}

fn value(bytes: &[u8]) -> MetadataValueOf<Test> {
	bytes.to_vec().try_into().unwrap()
}

/// Call `target` with `input` and return the full result including consumed weight.
fn call_full(
	caller: &AccountId32,
	target: H160,
	input: Vec<u8>,
) -> pallet_revive::ContractResult<pallet_revive::ExecReturnValue, u64> {
	pallet_revive::Pallet::<Test>::bare_call(
		RuntimeOrigin::signed(caller.clone()),
		target,
		0u32.into(),
		TransactionLimits::WeightAndDeposit { weight_limit: Weight::MAX, deposit_limit: u64::MAX },
		input,
		&ExecConfig::new_substrate_tx(),
	)
}

/// Call `target` with `input` and return the raw execution result.
fn call_precompile(
	caller: &AccountId32,
	target: H160,
	input: Vec<u8>,
) -> pallet_revive::ExecReturnValue {
	call_full(caller, target, input).result.expect("precompile call should execute")
}

/// Call `target` with `input`, attaching `value`, and return the raw execution result.
fn call_with_value(
	caller: &AccountId32,
	target: H160,
	input: Vec<u8>,
	value: u64,
) -> pallet_revive::ExecReturnValue {
	pallet_revive::Pallet::<Test>::bare_call(
		RuntimeOrigin::signed(caller.clone()),
		target,
		value.into(),
		TransactionLimits::WeightAndDeposit { weight_limit: Weight::MAX, deposit_limit: u64::MAX },
		input,
		&ExecConfig::new_substrate_tx(),
	)
	.result
	.expect("precompile call should execute")
}

/// The account a precompile address maps to, where stray value would land.
fn precompile_account(address: H160) -> AccountId32 {
	<Test as pallet_revive::Config>::AddressMapper::to_fallback_account_id(&address)
}

/// Call `target` with `input`, expecting success, and return the output data.
fn call_ok(caller: &AccountId32, target: H160, input: Vec<u8>) -> Vec<u8> {
	let output = call_precompile(caller, target, input);
	assert!(!output.did_revert(), "expected success, got revert: {output:?}");
	output.data
}

/// Call `target` with `input`, expecting a revert whose reason contains `reason`.
fn call_reverted_with(caller: &AccountId32, target: H160, input: Vec<u8>, reason: &str) {
	let output = call_precompile(caller, target, input);
	assert!(output.did_revert(), "expected revert, got success: {output:?}");
	let decoded = Revert::abi_decode(&output.data).expect("revert data decodes as Error(string)");
	assert!(
		decoded.reason.contains(reason),
		"revert reason {:?} does not contain {reason:?}",
		decoded.reason
	);
}

fn assert_contract_event(contract: H160, event: impl IntoLogData) {
	let (topics, data) = event.into_log_data().split();
	let topics = topics.into_iter().map(|topic| H256(topic.0)).collect::<Vec<_>>();
	System::assert_has_event(RuntimeEvent::Revive(pallet_revive::Event::ContractEmitted {
		contract,
		data: data.to_vec(),
		topics,
	}));
}

/// How many EVM logs were produced, whatever their shape.
fn contract_event_count() -> usize {
	System::events()
		.into_iter()
		.filter(|record| {
			matches!(
				record.event,
				RuntimeEvent::Revive(pallet_revive::Event::ContractEmitted { .. })
			)
		})
		.count()
}

/// Assert no EVM log was produced at all, whatever its shape.
fn assert_no_contract_event() {
	let emitted = contract_event_count();
	assert_eq!(emitted, 0, "expected no EVM log, found {emitted}");
}

/// Assert exactly one EVM log was produced, and that it is `event` from `contract`.
fn assert_only_contract_event(contract: H160, event: impl IntoLogData) {
	let emitted = contract_event_count();
	assert_eq!(emitted, 1, "expected exactly one EVM log, found {emitted}");
	assert_contract_event(contract, event);
}

/// An eth-derived purse key: the fallback account of an H160 round-trips to the same H160,
/// so ERC-721 answers can be compared against the address directly.
fn purse(byte: u8) -> (H160, AccountId32) {
	let address = H160([byte; 20]);
	let account = <Test as pallet_revive::Config>::AddressMapper::to_account_id(&address);
	(address, account)
}

fn setup_collection(owner: &AccountId32) -> CollectionId {
	map_account(owner);
	indiv_pallet_scarcity::Pallet::<Test>::do_create_collection(owner.clone()).unwrap()
}

fn setup_item(owner: &AccountId32, collection: CollectionId) -> indiv_pallet_scarcity::ItemIndex {
	setup_item_as(owner, collection, Transferability::Transferable)
}

fn setup_item_as(
	owner: &AccountId32,
	collection: CollectionId,
	transferability: Transferability,
) -> indiv_pallet_scarcity::ItemIndex {
	indiv_pallet_scarcity::Pallet::<Test>::do_define_item(
		owner.clone(),
		collection,
		transferability,
		alloc::vec![],
	)
	.unwrap()
}

#[test]
fn factory_creates_collection() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		map_account(&alice);

		let data = call_ok(
			&alice,
			factory_address(),
			IScarcityFactory::createCollectionCall {}.abi_encode(),
		);
		let collection = IScarcityFactory::createCollectionCall::abi_decode_returns(&data).unwrap();

		assert_eq!(collection, 0);
		assert_eq!(Collections::<Test>::get(0).unwrap().owner, alice);
		assert_contract_event(
			factory_address(),
			IScarcityFactory::CollectionCreated {
				collection: 0,
				owner: address_of::<Test>(&alice),
			},
		);
	});
}

#[test]
fn erc721_reads_work() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		assert_ok!(Scarcity::set_collection_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			key(NAME_KEY),
			Some(value(b"Duckies"))
		));
		assert_ok!(Scarcity::set_collection_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			key(SYMBOL_KEY),
			Some(value(b"DUCK"))
		));
		let (holder_address, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();

		let target = collection_address(collection);
		let token = pallet_revive::precompiles::alloy::primitives::U256::from(instance);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::ownerOfCall { tokenId: token }.abi_encode(),
		);
		let owner = IScarcityCollection::ownerOfCall::abi_decode_returns(&data).unwrap();
		assert_eq!(owner.into_array(), holder_address.0);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::balanceOfCall { owner: holder_address.0.into() }.abi_encode(),
		);
		let balance = IScarcityCollection::balanceOfCall::abi_decode_returns(&data).unwrap();
		assert_eq!(balance, pallet_revive::precompiles::alloy::primitives::U256::ONE);

		let data = call_ok(&alice, target, IScarcityCollection::nameCall {}.abi_encode());
		let name = IScarcityCollection::nameCall::abi_decode_returns(&data).unwrap();
		assert_eq!(name, "Duckies");

		let data = call_ok(&alice, target, IScarcityCollection::symbolCall {}.abi_encode());
		let symbol = IScarcityCollection::symbolCall::abi_decode_returns(&data).unwrap();
		assert_eq!(symbol, "DUCK");

		let data =
			call_ok(&alice, target, IScarcityCollection::itemSupplyCall { item }.abi_encode());
		let supply = IScarcityCollection::itemSupplyCall::abi_decode_returns(&data).unwrap();
		assert_eq!(supply.supply, 1);
		assert_eq!(supply.liveSupply, 1);

		let data =
			call_ok(&alice, target, IScarcityCollection::collectionOwnerCall {}.abi_encode());
		let owner = IScarcityCollection::collectionOwnerCall::abi_decode_returns(&data).unwrap();
		assert_eq!(owner, address_of::<Test>(&alice));

		for (id, expected) in [
			(ERC165_INTERFACE_ID, true),
			(ERC721_INTERFACE_ID, true),
			(ERC721_METADATA_INTERFACE_ID, true),
			(ERC5192_INTERFACE_ID, true),
			(ERC2981_INTERFACE_ID, true),
			(ERC4906_INTERFACE_ID, true),
			// ERC-721 Enumerable, which `tokenOfOwnerByIndex` alone does not earn: the id also
			// covers `totalSupply` and `tokenByIndex`, and claiming it would promise both.
			([0x78, 0x0e, 0x9d, 0x63], false),
			([0xff, 0xff, 0xff, 0xff], false),
		] {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::supportsInterfaceCall { interfaceId: id.into() }.abi_encode(),
			);
			let supported =
				IScarcityCollection::supportsInterfaceCall::abi_decode_returns(&data).unwrap();
			assert_eq!(supported, expected, "interface id {id:?}");
		}
	});
}

#[test]
fn token_uri_resolves_scopes() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		assert_ok!(Scarcity::set_collection_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			key(TOKEN_URI_KEY),
			Some(value(b"ipfs://collection-default"))
		));
		let (_, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();

		let target = collection_address(collection);
		let token = pallet_revive::precompiles::alloy::primitives::U256::from(instance);
		let uri_call = IScarcityCollection::tokenURICall { tokenId: token }.abi_encode();
		// The raw reader resolves the same three tiers as `tokenURI`, so both are asserted
		// at every tier.
		let raw_call = IScarcityCollection::instanceMetadataCall {
			tokenId: token,
			key: Bytes::from(TOKEN_URI_KEY.to_vec()),
		}
		.abi_encode();
		let resolved =
			|data: &[u8]| IScarcityCollection::tokenURICall::abi_decode_returns(data).unwrap();
		let resolved_raw = |data: &[u8]| {
			IScarcityCollection::instanceMetadataCall::abi_decode_returns(data).unwrap()
		};

		let data = call_ok(&alice, target, uri_call.clone());
		assert_eq!(resolved(&data), "ipfs://collection-default");
		let data = call_ok(&alice, target, raw_call.clone());
		assert_eq!(resolved_raw(&data).as_ref(), b"ipfs://collection-default");

		// The item tier: this is the only tier whose arguments the precompile chooses
		// (`nft.collection`/`nft.item`), and `item_metadata_of` falls back to collection
		// scope, so without this step a wrong item argument would still read as correct.
		assert_ok!(Scarcity::set_item_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			item,
			key(TOKEN_URI_KEY),
			Some(value(b"ipfs://item-default"))
		));
		let data = call_ok(&alice, target, uri_call.clone());
		assert_eq!(resolved(&data), "ipfs://item-default");
		let data = call_ok(&alice, target, raw_call.clone());
		assert_eq!(resolved_raw(&data).as_ref(), b"ipfs://item-default");

		assert_ok!(Scarcity::set_instance_metadata(
			RuntimeOrigin::signed(alice.clone()),
			instance,
			key(TOKEN_URI_KEY),
			Some(value(b"ipfs://instance-override"))
		));
		let data = call_ok(&alice, target, uri_call);
		assert_eq!(resolved(&data), "ipfs://instance-override");
		let data = call_ok(&alice, target, raw_call);
		assert_eq!(resolved_raw(&data).as_ref(), b"ipfs://instance-override");
	});
}

#[test]
fn item_metadata_is_read_from_the_instance_own_item() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item_a = setup_item(&alice, collection);
		let item_b = setup_item(&alice, collection);
		// Distinct values per item, no collection default: reading the wrong item cannot be
		// masked by a fallback.
		for (item, uri) in [(item_a, b"ipfs://a".to_vec()), (item_b, b"ipfs://b".to_vec())] {
			assert_ok!(Scarcity::set_item_metadata(
				RuntimeOrigin::signed(alice.clone()),
				collection,
				item,
				key(TOKEN_URI_KEY),
				Some(value(&uri))
			));
		}
		let (_, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item_b,
			holder,
			alloc::vec![],
		)
		.unwrap();

		let data = call_ok(
			&alice,
			collection_address(collection),
			IScarcityCollection::tokenURICall { tokenId: U256::from(instance) }.abi_encode(),
		);
		let uri = IScarcityCollection::tokenURICall::abi_decode_returns(&data).unwrap();
		assert_eq!(uri, "ipfs://b");
	});
}

#[test]
fn collection_metadata_reads() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		assert_ok!(Scarcity::set_collection_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			key(b"website"),
			Some(value(b"https://example.test"))
		));
		let target = collection_address(collection);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::collectionMetadataCall { key: Bytes::from(b"website".to_vec()) }
				.abi_encode(),
		);
		let website =
			IScarcityCollection::collectionMetadataCall::abi_decode_returns(&data).unwrap();
		assert_eq!(website.as_ref(), b"https://example.test");

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::collectionMetadataCall { key: Bytes::from(b"absent".to_vec()) }
				.abi_encode(),
		);
		let absent =
			IScarcityCollection::collectionMetadataCall::abi_decode_returns(&data).unwrap();
		assert!(absent.is_empty(), "an unset key reads as empty bytes, got {absent:?}");
	});
}

/// Write a royalty pair at collection scope: 20 raw address bytes and SCALE-encoded points.
fn set_collection_royalty(
	owner: &AccountId32,
	collection: CollectionId,
	receiver: H160,
	basis_points: u128,
) {
	assert_ok!(Scarcity::set_collection_metadata(
		RuntimeOrigin::signed(owner.clone()),
		collection,
		key(ROYALTY_RECEIVER_KEY),
		Some(value(&receiver.0))
	));
	assert_ok!(Scarcity::set_collection_metadata(
		RuntimeOrigin::signed(owner.clone()),
		collection,
		key(ROYALTY_BASIS_POINTS_KEY),
		Some(value(&codec::Encode::encode(&basis_points)))
	));
}

fn royalty_of(
	caller: &AccountId32,
	target: H160,
	token: U256,
	sale_price: u128,
) -> IScarcityCollection::royaltyInfoReturn {
	let data = call_ok(
		caller,
		target,
		IScarcityCollection::royaltyInfoCall { tokenId: token, salePrice: U256::from(sale_price) }
			.abi_encode(),
	);
	IScarcityCollection::royaltyInfoCall::abi_decode_returns(&data).unwrap()
}

/// Write one royalty key at item scope. `None` clears it, falling back to collection scope.
fn set_item_royalty_key(
	owner: &AccountId32,
	collection: CollectionId,
	item: indiv_pallet_scarcity::ItemIndex,
	metadata_key: &[u8],
	metadata_value: Option<&[u8]>,
) {
	assert_ok!(Scarcity::set_item_metadata(
		RuntimeOrigin::signed(owner.clone()),
		collection,
		item,
		key(metadata_key),
		metadata_value.map(value)
	));
}

/// ERC-2981 fixes the arithmetic but leaves the boundary cases to the implementation. These
/// follow the reference implementation's shape: floor division, and a zero on either side of
/// the product still naming the receiver.
#[test]
fn royalty_amount_floors_and_survives_zero_on_either_side() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (receiver_address, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);

		// A share that does not divide evenly truncates rather than rounding up, so a
		// marketplace never owes more than the exact fraction.
		set_collection_royalty(&alice, collection, receiver_address, 250);
		// 2.5% of 100 is 2.5, which floors to 2; below 40 the whole share rounds away.
		for (sale_price, expected) in [(1_000u128, 25u128), (100, 2), (10, 0), (0, 0)] {
			let quoted = royalty_of(&alice, target, token, sale_price);
			assert_eq!(quoted.royaltyAmount, U256::from(expected), "250 bps of {sale_price}");
			assert_eq!(
				quoted.receiver,
				Address::from(receiver_address.0),
				"a zero amount still names the receiver, at {sale_price}"
			);
		}

		// Zero basis points is a configured royalty of nothing, which is not the same as
		// having configured none: the receiver is still reported.
		set_collection_royalty(&alice, collection, receiver_address, 0);
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::from(receiver_address.0));
		assert_eq!(quoted.royaltyAmount, U256::ZERO);

		// One basis point is the smallest configurable share and still floors.
		set_collection_royalty(&alice, collection, receiver_address, 1);
		assert_eq!(royalty_of(&alice, target, token, 10_000).royaltyAmount, U256::from(1u8));
		assert_eq!(royalty_of(&alice, target, token, 9_999).royaltyAmount, U256::ZERO);
	});
}

/// The reference implementation stores a receiver and a fraction together, so a token-level
/// override replaces both at once. Metadata keys resolve one at a time, so each key falls back
/// to the collection independently. That difference is deliberate and pinned here.
#[test]
fn royalty_item_scope_overrides_each_key_independently() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (collection_receiver, holder) = purse(0xBB);
		let (item_receiver, _) = purse(0xCC);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);
		set_collection_royalty(&alice, collection, collection_receiver, 250);

		// Overriding only the receiver keeps the collection's share.
		set_item_royalty_key(
			&alice,
			collection,
			item,
			ROYALTY_RECEIVER_KEY,
			Some(&item_receiver.0),
		);
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::from(item_receiver.0));
		assert_eq!(quoted.royaltyAmount, U256::from(25u8));

		// Overriding only the share keeps the collection's receiver.
		set_item_royalty_key(&alice, collection, item, ROYALTY_RECEIVER_KEY, None);
		set_item_royalty_key(
			&alice,
			collection,
			item,
			ROYALTY_BASIS_POINTS_KEY,
			Some(&codec::Encode::encode(&1_000u128)),
		);
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::from(collection_receiver.0));
		assert_eq!(quoted.royaltyAmount, U256::from(100u8));

		// An item-scope value that is unusable falls through to no royalty rather than to the
		// collection default, because resolution picks the value before judging it.
		set_item_royalty_key(&alice, collection, item, ROYALTY_BASIS_POINTS_KEY, Some(b"nope"));
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::ZERO);
		assert_eq!(quoted.royaltyAmount, U256::ZERO);

		// Clearing the override restores the collection default.
		set_item_royalty_key(&alice, collection, item, ROYALTY_BASIS_POINTS_KEY, None);
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::from(collection_receiver.0));
		assert_eq!(quoted.royaltyAmount, U256::from(25u8));

		// A zero receiver written at item scope means "no royalty", not "use the collection
		// default". Implementations that store the pair together read a zero token receiver as
		// the fallback sentinel, so this is the one place the two models mean opposite things:
		// here the collection's own receiver and share are both discarded.
		set_item_royalty_key(&alice, collection, item, ROYALTY_RECEIVER_KEY, Some(&[0u8; 20]));
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::ZERO);
		assert_eq!(quoted.royaltyAmount, U256::ZERO);

		// Clearing it is what reaches the collection default, and separates that from the
		// zero-receiver case above.
		set_item_royalty_key(&alice, collection, item, ROYALTY_RECEIVER_KEY, None);
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::from(collection_receiver.0));
		assert_eq!(quoted.royaltyAmount, U256::from(25u8));
	});
}

#[test]
fn royalty_info_resolves_item_over_collection_scope() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let other_item = setup_item(&alice, collection);
		let (holder_address, holder) = purse(0xBB);
		let (override_address, _) = purse(0xCC);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder.clone(),
			alloc::vec![],
		)
		.unwrap();
		let other_instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			other_item,
			purse(0xDD).1,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);

		// Neither key set: no royalty, and no revert.
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::ZERO);
		assert_eq!(quoted.royaltyAmount, U256::ZERO);

		set_collection_royalty(&alice, collection, holder_address, 250);
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::from(holder_address.0));
		assert_eq!(quoted.royaltyAmount, U256::from(25u8), "250 bps of 1000");

		// An item-scope entry wins over the collection default for that item only.
		assert_ok!(Scarcity::set_item_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			item,
			key(ROYALTY_RECEIVER_KEY),
			Some(value(&override_address.0))
		));
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::from(override_address.0));
		assert_eq!(quoted.royaltyAmount, U256::from(25u8), "points still come from collection");

		let quoted = royalty_of(&alice, target, U256::from(other_instance), 1_000);
		assert_eq!(quoted.receiver, Address::from(holder_address.0), "sibling item unaffected");
	});
}

#[test]
fn royalty_info_tolerates_bad_terms_but_not_unknown_tokens() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (receiver_address, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);

		// A token that does not exist has no sale to price, and every other read on this
		// address answers unknown for it too.
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::royaltyInfoCall {
				tokenId: U256::from(instance + 1),
				salePrice: U256::from(1_000u16),
			}
			.abi_encode(),
			"unknown token",
		);

		// Exactly 100% is a valid fraction, and anchors the boundary the cases below cross.
		set_collection_royalty(&alice, collection, receiver_address, 10_000);
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::from(receiver_address.0));
		assert_eq!(quoted.royaltyAmount, U256::from(1_000u16));

		// Every way a collection can misconfigure the keys answers "no royalty" rather than
		// reverting, so a marketplace settling the sale is never blocked by this call.
		for (name, receiver, basis_points) in [
			("receiver too short", value(b"short"), value(&codec::Encode::encode(&250u128))),
			("receiver too long", value(&[0x11; 21]), value(&codec::Encode::encode(&250u128))),
			("zero receiver", value(&[0u8; 20]), value(&codec::Encode::encode(&250u128))),
			("points not SCALE u128", value(&receiver_address.0), value(b"250")),
			(
				"points above 100%",
				value(&receiver_address.0),
				value(&codec::Encode::encode(&10_001u128)),
			),
		] {
			assert_ok!(Scarcity::set_collection_metadata(
				RuntimeOrigin::signed(alice.clone()),
				collection,
				key(ROYALTY_RECEIVER_KEY),
				Some(receiver)
			));
			assert_ok!(Scarcity::set_collection_metadata(
				RuntimeOrigin::signed(alice.clone()),
				collection,
				key(ROYALTY_BASIS_POINTS_KEY),
				Some(basis_points)
			));
			let quoted = royalty_of(&alice, target, token, 1_000);
			assert_eq!(quoted.receiver, Address::ZERO, "{name}");
			assert_eq!(quoted.royaltyAmount, U256::ZERO, "{name}");
		}

		// One key set and the other absent is the same answer.
		set_collection_royalty(&alice, collection, receiver_address, 250);
		assert_ok!(Scarcity::set_collection_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			key(ROYALTY_RECEIVER_KEY),
			None
		));
		let quoted = royalty_of(&alice, target, token, 1_000);
		assert_eq!(quoted.receiver, Address::ZERO);
		assert_eq!(quoted.royaltyAmount, U256::ZERO);

		// Scaling before dividing keeps precision but can leave the range. This one still
		// reverts: a wrapped amount would quote a royalty unrelated to the sale.
		set_collection_royalty(&alice, collection, receiver_address, 10_000);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::royaltyInfoCall { tokenId: token, salePrice: U256::MAX }
				.abi_encode(),
			"royalty exceeds the representable range",
		);

		// Burning is the other way a token stops being live, and settlement that quotes a
		// royalty after the fact hits it. The collection royalty is still configured, so this
		// asserts liveness rather than the terms.
		call_ok(&alice, target, IScarcityCollection::forceBurnCall { tokenId: token }.abi_encode());
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::royaltyInfoCall {
				tokenId: token,
				salePrice: U256::from(1_000u16),
			}
			.abi_encode(),
			"unknown token",
		);
	});
}

#[test]
fn contract_uri_reads_its_reserved_collection_key() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let sibling =
			indiv_pallet_scarcity::Pallet::<Test>::do_create_collection(alice.clone()).unwrap();
		let target = collection_address(collection);

		// A collection that has published nothing answers empty rather than reverting, so a
		// marketplace reader does not have to special-case it.
		let data = call_ok(&alice, target, IScarcityCollection::contractURICall {}.abi_encode());
		let unset = IScarcityCollection::contractURICall::abi_decode_returns(&data).unwrap();
		assert!(unset.is_empty(), "an unpublished contractURI reads as empty, got {unset:?}");

		assert_ok!(Scarcity::set_collection_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			key(CONTRACT_URI_KEY),
			Some(value(b"ipfs://collection.json"))
		));

		let data = call_ok(&alice, target, IScarcityCollection::contractURICall {}.abi_encode());
		let uri = IScarcityCollection::contractURICall::abi_decode_returns(&data).unwrap();
		assert_eq!(uri, "ipfs://collection.json");

		// The key is collection-scoped, so a sibling under the same prefix is unaffected.
		let data = call_ok(
			&alice,
			collection_address(sibling),
			IScarcityCollection::contractURICall {}.abi_encode(),
		);
		let sibling_uri = IScarcityCollection::contractURICall::abi_decode_returns(&data).unwrap();
		assert!(
			sibling_uri.is_empty(),
			"sibling collection reads its own key, got {sibling_uri:?}"
		);
	});
}

#[test]
fn cross_collection_lookups_answer_unknown() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection_a = setup_collection(&alice);
		let collection_b =
			indiv_pallet_scarcity::Pallet::<Test>::do_create_collection(alice.clone()).unwrap();
		let item = setup_item(&alice, collection_b);
		let (holder_address, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection_b,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();

		let token = pallet_revive::precompiles::alloy::primitives::U256::from(instance);

		// The instance lives in collection B, so collection A's address must not answer
		// for it.
		call_reverted_with(
			&alice,
			collection_address(collection_a),
			IScarcityCollection::ownerOfCall { tokenId: token }.abi_encode(),
			"unknown token",
		);
		let data = call_ok(
			&alice,
			collection_address(collection_a),
			IScarcityCollection::balanceOfCall { owner: holder_address.0.into() }.abi_encode(),
		);
		let balance = IScarcityCollection::balanceOfCall::abi_decode_returns(&data).unwrap();
		assert_eq!(balance, pallet_revive::precompiles::alloy::primitives::U256::ZERO);
	});
}

#[test]
fn mint_via_precompile_works() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder) = purse(0xCC);
		let target = collection_address(collection);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::mintCall {
				item,
				to: holder_address.0.into(),
				keys: alloc::vec![Bytes::from(TOKEN_URI_KEY.to_vec())],
				values: alloc::vec![Bytes::from(b"ipfs://duck-1".to_vec())],
			}
			.abi_encode(),
		);
		let token = IScarcityCollection::mintCall::abi_decode_returns(&data).unwrap();

		let nft = NftsByOwner::<Test>::get(&holder).unwrap();
		assert_eq!(U256::from(nft.instance), token);
		assert_eq!(nft.collection, collection);
		assert_contract_event(
			target,
			IScarcityCollection::Transfer {
				from: Address::ZERO,
				to: holder_address.0.into(),
				tokenId: token,
			},
		);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::instanceMetadataCall {
				tokenId: token,
				key: Bytes::from(TOKEN_URI_KEY.to_vec()),
			}
			.abi_encode(),
		);
		let uri = IScarcityCollection::instanceMetadataCall::abi_decode_returns(&data).unwrap();
		assert_eq!(uri.as_ref(), b"ipfs://duck-1");
	});
}

#[test]
fn mint_requires_collection_owner() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		map_account(&bob);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, _) = purse(0xCC);

		call_reverted_with(
			&bob,
			collection_address(collection),
			IScarcityCollection::mintCall {
				item,
				to: holder_address.0.into(),
				keys: alloc::vec![],
				values: alloc::vec![],
			}
			.abi_encode(),
			"caller is not the collection owner",
		);
	});
}

#[test]
fn force_transfer_and_burn_work() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (from_address, from) = purse(0xBB);
		let (to_address, to) = purse(0xCC);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			from,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);

		call_ok(
			&alice,
			target,
			IScarcityCollection::forceTransferCall { tokenId: token, to: to_address.0.into() }
				.abi_encode(),
		);
		assert_eq!(NftsByOwner::<Test>::get(&to).unwrap().instance, instance);
		assert_contract_event(
			target,
			IScarcityCollection::Transfer {
				from: from_address.0.into(),
				to: to_address.0.into(),
				tokenId: token,
			},
		);

		call_ok(&alice, target, IScarcityCollection::forceBurnCall { tokenId: token }.abi_encode());
		assert!(Instances::<Test>::get(instance).is_none());
		assert!(NftsByOwner::<Test>::get(&to).is_none());
		assert_contract_event(
			target,
			IScarcityCollection::Transfer {
				from: to_address.0.into(),
				to: Address::ZERO,
				tokenId: token,
			},
		);

		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::ownerOfCall { tokenId: token }.abi_encode(),
			"unknown token",
		);
	});
}

/// `forceTransfer` refuses the address `ownerOf` reports for the instance's own holder.
///
/// Occupying a key registers it, so the only holder left whose address does not resolve back is
/// one whose account was reaped afterwards. That address is a truncated hash resolving to the
/// fallback account, so the pallet compares two different accounts and its own self-transfer
/// check passes. Only the precompile can reject this.
#[test]
fn force_transfer_refuses_the_holders_own_address() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let target = collection_address(collection);

		// The mint registers the key, then funding and emptying it reaps the account and takes
		// that registration with it.
		let holder = id_to_account(9);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder.clone(),
			alloc::vec![],
		)
		.unwrap();
		assert!(<Test as pallet_revive::Config>::AddressMapper::is_mapped(&holder));
		Balances::make_free_balance_be(&holder, 1_000_000);
		Balances::make_free_balance_be(&holder, 0);
		assert!(!<Test as pallet_revive::Config>::AddressMapper::is_mapped(&holder));
		assert!(NftsByOwner::<Test>::contains_key(&holder));

		let token = U256::from(instance);
		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::ownerOfCall { tokenId: token }.abi_encode(),
		);
		let reported = IScarcityCollection::ownerOfCall::abi_decode_returns(&data).unwrap();
		assert_eq!(reported, address_of::<Test>(&holder));
		// The address does not resolve back to the holder, which is what makes the pallet's own
		// check miss it.
		assert_ne!(account_of::<Test>(&reported), holder);

		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::forceTransferCall { tokenId: token, to: reported }.abi_encode(),
			"destination already holds this instance",
		);
		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, instance);
	});
}

/// `mint` accepts the address `ownerOf` reports for a reaped holder and lands the instance on
/// the fallback account that address resolves to, not on the purse key.
///
/// A bare address carries nothing that tells a truncated purse key from an ordinary account no
/// one has mapped, so `mint` has no guard to apply and the interface documents the outcome
/// instead. This pins the blast radius: the purse key keeps what it holds, one address now
/// answers for two holders, and the collection owner moves the new instance back out.
#[test]
fn minting_to_a_reaped_holders_address_lands_on_the_fallback_account() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let target = collection_address(collection);

		// A mint destination is a key frame-system never created, so the hook is what registers
		// it. Funding that key and emptying it again is what drops the hook's own entry.
		let holder = id_to_account(9);
		assert!(!frame_system::Account::<Test>::contains_key(&holder));
		let held = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder.clone(),
			alloc::vec![],
		)
		.unwrap();
		assert!(<Test as pallet_revive::Config>::AddressMapper::is_mapped(&holder));
		Balances::make_free_balance_be(&holder, 1_000_000);
		Balances::make_free_balance_be(&holder, 0);
		assert!(!<Test as pallet_revive::Config>::AddressMapper::is_mapped(&holder));

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::ownerOfCall { tokenId: U256::from(held) }.abi_encode(),
		);
		let reported = IScarcityCollection::ownerOfCall::abi_decode_returns(&data).unwrap();
		let fallback = account_of::<Test>(&reported);
		assert_ne!(fallback, holder);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::mintCall {
				item,
				to: reported,
				keys: alloc::vec![],
				values: alloc::vec![],
			}
			.abi_encode(),
		);
		let stranded = IScarcityCollection::mintCall::abi_decode_returns(&data).unwrap();

		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, held);
		assert_eq!(U256::from(NftsByOwner::<Test>::get(&fallback).unwrap().instance), stranded);

		// The fallback account is eth-derived, so `to_address` maps it back to the same address
		// the purse key reports. Both instances then name one address, and `balanceOf` sees only
		// the fallback.
		let owner_of = |token: U256| {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::ownerOfCall { tokenId: token }.abi_encode(),
			);
			IScarcityCollection::ownerOfCall::abi_decode_returns(&data).unwrap()
		};
		assert_eq!(owner_of(U256::from(held)), reported);
		assert_eq!(owner_of(stranded), reported);
		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::balanceOfCall { owner: reported }.abi_encode(),
		);
		assert_eq!(
			IScarcityCollection::balanceOfCall::abi_decode_returns(&data).unwrap(),
			U256::ONE
		);

		// No key signs for the fallback account, but the collection owner keeps force authority
		// over the instance, so the stranding is recoverable without destroying it.
		let (rescue_address, rescue) = purse(0xDD);
		call_ok(
			&alice,
			target,
			IScarcityCollection::forceTransferCall {
				tokenId: stranded,
				to: rescue_address.0.into(),
			}
			.abi_encode(),
		);
		assert!(!NftsByOwner::<Test>::contains_key(&fallback));
		assert_eq!(U256::from(NftsByOwner::<Test>::get(&rescue).unwrap().instance), stranded);
		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, held);
	});
}

#[test]
fn approval_stubs_behave() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder) = purse(0xBB);
		let (other_address, _) = purse(0xCC);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder.clone(),
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);

		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::approveCall { to: other_address.0.into(), tokenId: token }
				.abi_encode(),
			"approvals are not supported yet",
		);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::setApprovalForAllCall {
				operator: other_address.0.into(),
				approved: true,
			}
			.abi_encode(),
			"approvals are not supported yet",
		);

		// The two argument shapes the ecosystem treats as safe no-ops revert like the rest.
		// Succeeding would owe an `Approval` or `ApprovalForAll` log for a mechanism that does not
		// exist, and inventing one is worse than refusing.
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::approveCall { to: Address::ZERO, tokenId: token }.abi_encode(),
			"approvals are not supported yet",
		);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::setApprovalForAllCall {
				operator: other_address.0.into(),
				approved: false,
			}
			.abi_encode(),
			"approvals are not supported yet",
		);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::getApprovedCall { tokenId: token }.abi_encode(),
		);
		let approved = IScarcityCollection::getApprovedCall::abi_decode_returns(&data).unwrap();
		assert_eq!(approved, Address::ZERO);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::isApprovedForAllCall {
				owner: holder_address.0.into(),
				operator: other_address.0.into(),
			}
			.abi_encode(),
		);
		let is_operator =
			IScarcityCollection::isApprovedForAllCall::abi_decode_returns(&data).unwrap();
		assert!(!is_operator);

		// The instance is untouched by any of the above.
		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, instance);
	});
}

/// Mint one instance to an eth-derived purse and fund it so it can pay for its own EVM calls.
fn mint_to_funded_purse(
	owner: &AccountId32,
	collection: CollectionId,
	item: indiv_pallet_scarcity::ItemIndex,
	byte: u8,
) -> (H160, AccountId32, InstanceId) {
	let (address, account) = purse(byte);
	let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
		owner.clone(),
		collection,
		item,
		account.clone(),
		alloc::vec![],
	)
	.unwrap();
	Balances::make_free_balance_be(&account, u64::MAX / 2);
	(address, account, instance)
}

#[test]
fn holder_transfer_moves_the_token() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder, instance) =
			mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (to_address, to) = purse(0xCC);
		let target = collection_address(collection);
		let token = U256::from(instance);
		let nonce_before = NftsByOwner::<Test>::get(&holder).unwrap().state_nonce;

		call_ok(
			&holder,
			target,
			IScarcityCollection::transferFromCall {
				from: holder_address.0.into(),
				to: to_address.0.into(),
				tokenId: token,
			}
			.abi_encode(),
		);

		assert!(NftsByOwner::<Test>::get(&holder).is_none());
		let moved = NftsByOwner::<Test>::get(&to).expect("destination holds the token");
		assert_eq!(moved.instance, instance);
		assert_eq!(moved.collection, collection);
		// Any outstanding native authorization is invalidated by the move.
		assert_eq!(moved.state_nonce, nonce_before + 1);
		assert_eq!(
			Instances::<Test>::get(instance).map(|location| location.holder().clone()),
			Some(to)
		);
		assert_contract_event(
			target,
			IScarcityCollection::Transfer {
				from: holder_address.0.into(),
				to: to_address.0.into(),
				tokenId: token,
			},
		);
	});
}

#[test]
fn holder_transfer_rejects_callers_that_are_not_the_holder() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder, instance) =
			mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (to_address, _) = purse(0xCC);
		let target = collection_address(collection);
		let token = U256::from(instance);
		let transfer = IScarcityCollection::transferFromCall {
			from: holder_address.0.into(),
			to: to_address.0.into(),
			tokenId: token,
		}
		.abi_encode();

		// The collection owner has `forceTransfer`, not the holder's authority, and no
		// approval mechanism exists to delegate that authority either.
		call_reverted_with(&alice, target, transfer.clone(), "caller does not hold this token");

		// A `from` that is not the current holder fails before authority is even considered.
		call_reverted_with(
			&holder,
			target,
			IScarcityCollection::transferFromCall {
				from: to_address.0.into(),
				to: holder_address.0.into(),
				tokenId: token,
			}
			.abi_encode(),
			"transfer from the wrong holder",
		);

		call_reverted_with(
			&holder,
			target,
			IScarcityCollection::transferFromCall {
				from: holder_address.0.into(),
				to: Address::ZERO,
				tokenId: token,
			}
			.abi_encode(),
			"destination is the zero address",
		);

		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, instance);
	});
}

#[test]
fn safe_transfer_reaches_purses_but_not_code() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder, instance) =
			mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (to_address, to) = purse(0xCC);
		let target = collection_address(collection);
		let token = U256::from(instance);

		// A precompile address carries code, so it stands in for any contract destination: the
		// acknowledgement cannot be asked for, so the move is undone rather than left to stand
		// unacknowledged. The holder assertion below covers that rollback.
		let with_code = Address::from(factory_address().0);
		call_reverted_with(
			&holder,
			target,
			IScarcityCollection::safeTransferFrom_1Call {
				from: holder_address.0.into(),
				to: with_code,
				tokenId: token,
			}
			.abi_encode(),
			"safe transfer to a contract is not supported yet",
		);
		call_reverted_with(
			&holder,
			target,
			IScarcityCollection::safeTransferFrom_0Call {
				from: holder_address.0.into(),
				to: with_code,
				tokenId: token,
				data: Bytes::from_static(b"payload"),
			}
			.abi_encode(),
			"safe transfer to a contract is not supported yet",
		);
		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, instance);

		// `transferFrom` makes no receiver guarantee, so the same destination is accepted
		// there. Moved straight back so the safe-path assertions below start from the holder.
		call_ok(
			&holder,
			target,
			IScarcityCollection::transferFromCall {
				from: holder_address.0.into(),
				to: with_code,
				tokenId: token,
			}
			.abi_encode(),
		);
		let code_purse = <Test as pallet_revive::Config>::AddressMapper::to_account_id(&H160(
			with_code.into_array(),
		));
		assert_eq!(NftsByOwner::<Test>::get(&code_purse).unwrap().instance, instance);
		assert_ok!(indiv_pallet_scarcity::Pallet::<Test>::do_transfer_by_holder(
			&code_purse,
			instance,
			holder.clone()
		));

		// A destination without code needs no callback, so it transfers like `transferFrom`.
		call_ok(
			&holder,
			target,
			IScarcityCollection::safeTransferFrom_0Call {
				from: holder_address.0.into(),
				to: to_address.0.into(),
				tokenId: token,
				data: Bytes::from_static(b"payload"),
			}
			.abi_encode(),
		);
		assert_eq!(NftsByOwner::<Test>::get(&to).unwrap().instance, instance);
		assert_contract_event(
			target,
			IScarcityCollection::Transfer {
				from: holder_address.0.into(),
				to: to_address.0.into(),
				tokenId: token,
			},
		);
	});
}

#[test]
fn holder_transfer_rejects_occupied_and_self_destinations() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder, instance) =
			mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (occupied_address, _, _) = mint_to_funded_purse(&alice, collection, item, 0xCC);
		let target = collection_address(collection);
		let token = U256::from(instance);

		call_reverted_with(
			&holder,
			target,
			IScarcityCollection::transferFromCall {
				from: holder_address.0.into(),
				to: occupied_address.0.into(),
				tokenId: token,
			}
			.abi_encode(),
			"destination purse already holds an instance",
		);
		call_reverted_with(
			&holder,
			target,
			IScarcityCollection::transferFromCall {
				from: holder_address.0.into(),
				to: holder_address.0.into(),
				tokenId: token,
			}
			.abi_encode(),
			"destination already holds this instance",
		);

		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, instance);
	});
}

/// A mint announces its token's ERC-5192 status, which is the only point it ever can.
///
/// Transferability is fixed when the item is defined, so neither event has a later emit site and
/// a consumer that misses this one never learns the status from a log.
#[test]
fn mint_announces_the_soulbound_status() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let bound_item = setup_item_as(&alice, collection, Transferability::Soulbound);
		let free_item = setup_item(&alice, collection);
		let target = collection_address(collection);

		let mint = |item, byte| {
			let (address, _) = purse(byte);
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::mintCall {
					item,
					to: address.0.into(),
					keys: alloc::vec![],
					values: alloc::vec![],
				}
				.abi_encode(),
			);
			IScarcityCollection::mintCall::abi_decode_returns(&data).unwrap()
		};

		let bound = mint(bound_item, 0xBB);
		assert_contract_event(target, IScarcityCollection::Locked { tokenId: bound });
		// The status rides alongside the mint's `Transfer` and nothing else.
		assert_eq!(contract_event_count(), 2);

		System::reset_events();
		let free = mint(free_item, 0xCC);
		assert_contract_event(target, IScarcityCollection::Unlocked { tokenId: free });
		assert_eq!(contract_event_count(), 2);
	});
}

#[test]
fn soulbound_items_report_locked_and_refuse_holder_transfers() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let bound_item = setup_item_as(&alice, collection, Transferability::Soulbound);
		let free_item = setup_item(&alice, collection);
		let (holder_address, holder, bound) =
			mint_to_funded_purse(&alice, collection, bound_item, 0xBB);
		let (_, _, free) = mint_to_funded_purse(&alice, collection, free_item, 0xDD);
		let (to_address, to) = purse(0xCC);
		let target = collection_address(collection);
		let bound_token = U256::from(bound);

		// Same collection, same address: the flag follows the item definition.
		for (token, expected) in [(bound, true), (free, false)] {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::lockedCall { tokenId: U256::from(token) }.abi_encode(),
			);
			let locked = IScarcityCollection::lockedCall::abi_decode_returns(&data).unwrap();
			assert_eq!(locked, expected, "token {token}");
		}

		call_reverted_with(
			&holder,
			target,
			IScarcityCollection::transferFromCall {
				from: holder_address.0.into(),
				to: to_address.0.into(),
				tokenId: bound_token,
			}
			.abi_encode(),
			"token is soulbound to its purse key",
		);
		call_reverted_with(
			&holder,
			target,
			IScarcityCollection::safeTransferFrom_1Call {
				from: holder_address.0.into(),
				to: to_address.0.into(),
				tokenId: bound_token,
			}
			.abi_encode(),
			"token is soulbound to its purse key",
		);
		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, bound);
		assert!(NftsByOwner::<Test>::get(&to).is_none());

		// The collection owner keeps a remedy for a misdirected soulbound mint.
		call_ok(
			&alice,
			target,
			IScarcityCollection::forceTransferCall {
				tokenId: bound_token,
				to: to_address.0.into(),
			}
			.abi_encode(),
		);
		assert_eq!(NftsByOwner::<Test>::get(&to).unwrap().instance, bound);
	});
}

#[test]
fn holder_transfer_does_not_cross_collections() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let other_collection = setup_collection(&alice);
		let (holder_address, holder, instance) =
			mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (to_address, _) = purse(0xCC);
		let token = U256::from(instance);

		// `InstanceId`s are global, so the sibling collection's address must not move a token
		// that does not belong to it.
		call_reverted_with(
			&holder,
			collection_address(other_collection),
			IScarcityCollection::transferFromCall {
				from: holder_address.0.into(),
				to: to_address.0.into(),
				tokenId: token,
			}
			.abi_encode(),
			"unknown token",
		);

		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, instance);
	});
}

/// An `Instances` entry whose holder does not hold the instance answers as an unknown token.
#[test]
fn a_location_without_its_instance_is_an_unknown_token() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder, instance) = mint_to_funded_purse(&alice, collection, item, 0xBD);

		NftsByOwner::<Test>::remove(&holder);

		call_reverted_with(
			&alice,
			collection_address(collection),
			IScarcityCollection::ownerOfCall { tokenId: U256::from(instance) }.abi_encode(),
			ERR_UNKNOWN_TOKEN,
		);
	});
}

/// `owner()` answers as `collectionOwner()`, without claiming ERC-173.
///
/// The id covers `transferOwnership`, which cannot exist while a handover carries a deposit the
/// successor has to fund, so serving the read alone is the honest half.
#[test]
fn owner_answers_without_claiming_erc173() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let target = collection_address(collection);

		let owner = call_ok(&alice, target, IScarcityCollection::ownerCall {}.abi_encode());
		let collection_owner =
			call_ok(&alice, target, IScarcityCollection::collectionOwnerCall {}.abi_encode());
		assert_eq!(owner, collection_owner, "the two names must not drift apart");

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::supportsInterfaceCall {
				interfaceId: [0x7f, 0x58, 0x28, 0xd0].into(),
			}
			.abi_encode(),
		);
		assert!(
			!IScarcityCollection::supportsInterfaceCall::abi_decode_returns(&data).unwrap(),
			"ERC-173 must not be claimed while `transferOwnership` is absent"
		);
	});
}

/// The ABI flag reaches the pallet, in both positions.
///
/// The rest of the soulbound coverage defines its items through the pallet, so nothing else
/// fails if this mapping is inverted.
#[test]
fn define_item_maps_the_soulbound_flag() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let target = collection_address(collection);

		for (soulbound, expected) in
			[(false, Transferability::Transferable), (true, Transferability::Soulbound)]
		{
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::defineItemCall {
					soulbound,
					keys: alloc::vec![],
					values: alloc::vec![],
				}
				.abi_encode(),
			);
			let item = IScarcityCollection::defineItemCall::abi_decode_returns(&data).unwrap();
			let definition = indiv_pallet_scarcity::ItemDefs::<Test>::get(collection, item)
				.expect("the call defined the item");
			assert_eq!(definition.transferability, expected, "soulbound: {soulbound}");
		}
	});
}

#[test]
fn define_item_via_precompile_works() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let target = collection_address(collection);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::defineItemCall {
				soulbound: false,
				keys: alloc::vec![Bytes::from(b"rarity".to_vec())],
				values: alloc::vec![Bytes::from(b"legendary".to_vec())],
			}
			.abi_encode(),
		);
		let item = IScarcityCollection::defineItemCall::abi_decode_returns(&data).unwrap();
		assert_eq!(item, 0);
		assert!(indiv_pallet_scarcity::ItemDefs::<Test>::get(collection, item).is_some());

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::itemMetadataCall { item, key: Bytes::from(b"rarity".to_vec()) }
				.abi_encode(),
		);
		let rarity = IScarcityCollection::itemMetadataCall::abi_decode_returns(&data).unwrap();
		assert_eq!(rarity.as_ref(), b"legendary");

		let data =
			call_ok(&alice, target, IScarcityCollection::itemSupplyCall { item }.abi_encode());
		let supply = IScarcityCollection::itemSupplyCall::abi_decode_returns(&data).unwrap();
		assert_eq!(supply.supply, 0);
		assert_eq!(supply.liveSupply, 0);
	});
}

#[test]
fn define_item_requires_collection_owner() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		map_account(&bob);
		let collection = setup_collection(&alice);

		call_reverted_with(
			&bob,
			collection_address(collection),
			IScarcityCollection::defineItemCall {
				soulbound: false,
				keys: alloc::vec![],
				values: alloc::vec![],
			}
			.abi_encode(),
			"caller is not the collection owner",
		);
	});
}

#[test]
fn force_ops_require_collection_owner() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		map_account(&bob);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (other_address, _) = purse(0xCC);
		let (_, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);

		call_reverted_with(
			&bob,
			target,
			IScarcityCollection::forceTransferCall { tokenId: token, to: other_address.0.into() }
				.abi_encode(),
			"caller is not the collection owner",
		);
		call_reverted_with(
			&bob,
			target,
			IScarcityCollection::forceBurnCall { tokenId: token }.abi_encode(),
			"caller is not the collection owner",
		);
	});
}

#[test]
fn zero_destination_reverts() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);

		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::mintCall {
				item,
				to: Address::ZERO,
				keys: alloc::vec![],
				values: alloc::vec![],
			}
			.abi_encode(),
			"destination is the zero address",
		);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::forceTransferCall {
				tokenId: U256::from(instance),
				to: Address::ZERO,
			}
			.abi_encode(),
			"destination is the zero address",
		);
	});
}

#[test]
fn mint_to_occupied_purse_reverts() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder) = purse(0xBB);
		indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();

		call_reverted_with(
			&alice,
			collection_address(collection),
			IScarcityCollection::mintCall {
				item,
				to: holder_address.0.into(),
				keys: alloc::vec![],
				values: alloc::vec![],
			}
			.abi_encode(),
			"destination purse already holds an instance",
		);
	});
}

#[test]
fn oversized_token_id_answers_unknown() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		map_account(&alice);

		call_reverted_with(
			&alice,
			collection_address(collection),
			IScarcityCollection::ownerOfCall { tokenId: U256::MAX }.abi_encode(),
			"unknown token",
		);
	});
}

/// `tokenURI` rejects a token that names no live instance, rather than resolving the metadata
/// scopes and answering the empty string an instance with no URI set receives.
///
/// The id is in range and unallocated, so this reaches the liveness check rather than the
/// conversion `oversized_token_id_answers_unknown` stops at.
#[test]
fn token_uri_rejects_an_unknown_token() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);

		call_reverted_with(
			&alice,
			collection_address(collection),
			IScarcityCollection::tokenURICall { tokenId: U256::from(1u64) }.abi_encode(),
			"unknown token",
		);
	});
}

#[test]
fn balance_of_zero_address_reverts() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);

		call_reverted_with(
			&alice,
			collection_address(collection),
			IScarcityCollection::balanceOfCall { owner: Address::ZERO.0.into() }.abi_encode(),
			"balance query for the zero address",
		);
	});
}

#[test]
fn metadata_argument_validation_reverts() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, _) = purse(0xBB);
		let target = collection_address(collection);
		let mint = |keys: Vec<Bytes>, values: Vec<Bytes>| {
			IScarcityCollection::mintCall { item, to: holder_address.0.into(), keys, values }
				.abi_encode()
		};

		call_reverted_with(
			&alice,
			target,
			mint(alloc::vec![Bytes::from(b"a".to_vec())], alloc::vec![]),
			"metadata keys and values differ in length",
		);
		// The mock bounds keys at 32 bytes and values at 256 bytes.
		call_reverted_with(
			&alice,
			target,
			mint(
				alloc::vec![Bytes::from(alloc::vec![0u8; 33])],
				alloc::vec![Bytes::from(b"v".to_vec())],
			),
			"metadata key too long",
		);
		call_reverted_with(
			&alice,
			target,
			mint(
				alloc::vec![Bytes::from(b"k".to_vec())],
				alloc::vec![Bytes::from(alloc::vec![0u8; 257])],
			),
			"metadata value too long",
		);
	});
}

#[test]
fn instance_info_reports_nft_fields() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder) = purse(0xBB);
		let (_, later_holder) = purse(0xCC);
		let (_, last_holder) = purse(0xDD);
		let minted_at = MockNow::get();
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder.clone(),
			alloc::vec![],
		)
		.unwrap();
		let info_of = || {
			let data = call_ok(
				&alice,
				collection_address(collection),
				IScarcityCollection::instanceInfoCall { tokenId: U256::from(instance) }
					.abi_encode(),
			);
			IScarcityCollection::instanceInfoCall::abi_decode_returns(&data).unwrap()
		};
		let maximum_moves: u16 = <Test as indiv_pallet_scarcity::Config>::MaximumMoves::get();

		let info = info_of();
		assert_eq!(info.item, item);
		assert_eq!(info.mintedAt, minted_at);
		assert_eq!(info.lastMoved, minted_at);
		assert_eq!(info.stateNonce, 0);
		assert_eq!(info.feelessMovesLeft, maximum_moves);

		// `AsScarcity` takes the NFT out of the purse before it dispatches a feeless move.
		let nft = NftsByOwner::<Test>::take(&holder).unwrap();
		let origin =
			RuntimeOrigin::from(indiv_pallet_scarcity::Origin::<Test>::Nft { owner: holder, nft });
		assert_ok!(Scarcity::transfer(origin, later_holder.clone()));

		let info = info_of();
		assert_eq!(info.stateNonce, 1);
		assert_eq!(info.feelessMovesLeft, maximum_moves - 1);

		let moved_at = minted_at + 777;
		MockNow::set(moved_at);
		assert_ok!(Scarcity::force_transfer(
			RuntimeOrigin::signed(alice.clone()),
			instance,
			last_holder
		));

		let info = info_of();
		assert_eq!(info.mintedAt, minted_at);
		assert_eq!(info.lastMoved, moved_at);
		assert_eq!(info.stateNonce, 2);
		assert_eq!(info.feelessMovesLeft, maximum_moves);
	});
}

#[test]
fn force_burn_refunds_unused_weight() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, heavy_holder) = purse(0xBB);
		let (_, light_holder) = purse(0xCC);
		// The mock allows at most 3 instance metadata entries; the heavy instance carries
		// the worst case, the light one none, so a refunded burn must consume less.
		let heavy = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			heavy_holder,
			alloc::vec![
				(key(b"a"), value(b"1")),
				(key(b"b"), value(b"2")),
				(key(b"c"), value(b"3"))
			],
		)
		.unwrap();
		let light = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			light_holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);

		let heavy_result = call_full(
			&alice,
			target,
			IScarcityCollection::forceBurnCall { tokenId: U256::from(heavy) }.abi_encode(),
		);
		assert!(!heavy_result.result.expect("burn succeeds").did_revert());
		let light_result = call_full(
			&alice,
			target,
			IScarcityCollection::forceBurnCall { tokenId: U256::from(light) }.abi_encode(),
		);
		assert!(!light_result.result.expect("burn succeeds").did_revert());

		assert!(
			light_result.weight_consumed.ref_time() < heavy_result.weight_consumed.ref_time(),
			"burning without metadata must be refunded below the worst case: light {:?}, heavy {:?}",
			light_result.weight_consumed,
			heavy_result.weight_consumed
		);

		// A burn that never reaches dispatch pays for its lookups, not for the worst-case
		// mutation: the worst case is charged only after the lookups succeed.
		let unknown = call_full(
			&alice,
			target,
			IScarcityCollection::forceBurnCall { tokenId: U256::from(u64::MAX) }.abi_encode(),
		);
		assert!(unknown.result.expect("burn executes").did_revert());
		assert!(
			unknown.weight_consumed.ref_time() < light_result.weight_consumed.ref_time(),
			"a reverting burn must not keep the worst-case charge: revert {:?}, burn {:?}",
			unknown.weight_consumed,
			light_result.weight_consumed
		);
	});
}

#[test]
fn unallocated_collection_and_item_revert() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, _) = purse(0xBB);
		// The prefix matcher answers for every collection id, so "no such collection" is the
		// default state of the address space and the first thing a mistyped id reaches.
		let unallocated = collection_address(collection + 1);
		let mint_at = |item| {
			IScarcityCollection::mintCall {
				item,
				to: holder_address.0.into(),
				keys: alloc::vec![],
				values: alloc::vec![],
			}
			.abi_encode()
		};

		for input in [
			IScarcityCollection::collectionOwnerCall {}.abi_encode(),
			IScarcityCollection::defineItemCall {
				soulbound: false,
				keys: alloc::vec![],
				values: alloc::vec![],
			}
			.abi_encode(),
			mint_at(0),
			// The reads that answer without touching collection state must revert too, or the
			// address reads as a live empty contract that `supportsInterface` vouches for.
			IScarcityCollection::supportsInterfaceCall { interfaceId: ERC721_INTERFACE_ID.into() }
				.abi_encode(),
			IScarcityCollection::balanceOfCall { owner: holder_address.0.into() }.abi_encode(),
			IScarcityCollection::nameCall {}.abi_encode(),
		] {
			call_reverted_with(&alice, unallocated, input, "unknown collection");
		}

		let target = collection_address(collection);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::itemSupplyCall { item: item + 1 }.abi_encode(),
			"unknown item",
		);
		call_reverted_with(&alice, target, mint_at(item + 1), "unknown item");
	});
}

#[test]
fn self_transfer_and_metadata_bound_revert() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);

		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::forceTransferCall {
				tokenId: U256::from(instance),
				to: holder_address.0.into(),
			}
			.abi_encode(),
			"destination already holds this instance",
		);

		// The mock caps instance metadata at three entries.
		let (fresh_address, _) = purse(0xCC);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::mintCall {
				item,
				to: fresh_address.0.into(),
				keys: (0..4u8).map(|i| Bytes::from(alloc::vec![i])).collect(),
				values: (0..4u8).map(|i| Bytes::from(alloc::vec![i])).collect(),
			}
			.abi_encode(),
			"too many instance metadata entries",
		);
	});
}

#[test]
fn unpayable_storage_deposit_reverts() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, _) = purse(0xDD);
		// Instance deposits are charged to the collection owner, so an owner that cannot
		// fund them fails the mint rather than trapping.
		Balances::make_free_balance_be(&alice, 1);

		call_reverted_with(
			&alice,
			collection_address(collection),
			IScarcityCollection::mintCall {
				item,
				to: holder_address.0.into(),
				keys: alloc::vec![],
				values: alloc::vec![],
			}
			.abi_encode(),
			"collection owner cannot pay the storage deposit",
		);
	});
}

/// Occupying a purse key registers it, so `balanceOf` answers for a zero-balance holder that
/// frame-system never created an account for, whether it was minted to or moved to.
///
/// Also pins the one state the hook does not reach, so it does not read as a fresh defect: a key
/// whose account is reaped afterwards keeps the instance but loses the registration.
#[test]
fn occupying_a_purse_key_makes_a_zero_balance_holder_addressable() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let target = collection_address(collection);

		let read = |holder: &AccountId32| {
			let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
				alice.clone(),
				collection,
				item,
				holder.clone(),
				alloc::vec![],
			)
			.unwrap();
			let token = U256::from(instance);
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::ownerOfCall { tokenId: token }.abi_encode(),
			);
			let reported = IScarcityCollection::ownerOfCall::abi_decode_returns(&data).unwrap();
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::balanceOfCall { owner: reported }.abi_encode(),
			);
			let balance = IScarcityCollection::balanceOfCall::abi_decode_returns(&data).unwrap();
			(reported, balance)
		};

		let balance_of = |holder: &AccountId32| {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::balanceOfCall { owner: address_of::<Test>(holder) }
					.abi_encode(),
			);
			IScarcityCollection::balanceOfCall::abi_decode_returns(&data).unwrap()
		};

		// A zero-balance purse has no `system::Account`, so nothing else would register it, and
		// asserting that before the mint is what makes the mint the cause of the registration.
		let bare = id_to_account(9);
		assert!(!frame_system::Account::<Test>::contains_key(&bare));
		assert!(!<Test as pallet_revive::Config>::AddressMapper::is_mapped(&bare));
		let (_, bare_balance) = read(&bare);
		assert!(<Test as pallet_revive::Config>::AddressMapper::is_mapped(&bare));
		assert_eq!(bare_balance, U256::ONE);

		// A move registers its destination too, so a holder that never saw a mint still resolves.
		let moved_to = id_to_account(11);
		let instance = NftsByOwner::<Test>::get(&bare).unwrap().instance;
		assert_ok!(Scarcity::force_transfer(
			RuntimeOrigin::signed(alice.clone()),
			instance,
			moved_to.clone()
		));
		assert!(<Test as pallet_revive::Config>::AddressMapper::is_mapped(&moved_to));
		assert_eq!(balance_of(&moved_to), U256::ONE);

		// Not reached: reaping unmaps a key that still holds an instance. The mint here precedes
		// the funding, so the entry reaping removes is the one this hook wrote.
		let reaped = id_to_account(10);
		let (_, reaped_balance) = read(&reaped);
		assert_eq!(reaped_balance, U256::ONE);
		Balances::make_free_balance_be(&reaped, 1_000_000);
		Balances::make_free_balance_be(&reaped, 0);
		assert!(!<Test as pallet_revive::Config>::AddressMapper::is_mapped(&reaped));
		assert!(NftsByOwner::<Test>::contains_key(&reaped));
		assert_eq!(balance_of(&reaped), U256::ZERO);
	});
}

/// Assert that calling `address` with `input` and value attached is rejected and costs nothing.
fn assert_rejects_value(caller: &AccountId32, address: H160, input: Vec<u8>, method: &str) {
	let before = Balances::free_balance(caller);
	let output = call_with_value(caller, address, input, 1_000);
	assert!(output.did_revert(), "{method}: expected revert, got success: {output:?}");
	let decoded = Revert::abi_decode(&output.data).expect("revert data decodes as Error(string)");
	assert!(
		decoded.reason.contains("this precompile does not accept value"),
		"{method}: revert reason {:?}",
		decoded.reason
	);
	// The frame unwinds the transfer with the rest of its state changes.
	assert_eq!(Balances::free_balance(caller), before, "{method}: caller was charged");
	assert_eq!(
		Balances::free_balance(precompile_account(address)),
		0,
		"{method}: value stranded at the precompile"
	);
}

/// Every generated selector of the collection interface, once each.
///
/// Asserts its own exhaustiveness against the generated selector set, so a method added to
/// `IScarcityCollection.sol` fails every caller of this until it is listed here. Callers that need
/// a call to reach its real path pass arguments that would otherwise succeed; callers testing a
/// guard that short-circuits before argument handling can pass anything.
fn all_collection_calls(
	token: U256,
	item: indiv_pallet_scarcity::ItemIndex,
	held: Address,
	empty: Address,
) -> Vec<IScarcityCollectionCalls> {
	let calls = alloc::vec![
		IScarcityCollectionCalls::supportsInterface(IScarcityCollection::supportsInterfaceCall {
			interfaceId: ERC721_INTERFACE_ID.into()
		}),
		IScarcityCollectionCalls::balanceOf(IScarcityCollection::balanceOfCall { owner: held }),
		IScarcityCollectionCalls::ownerOf(IScarcityCollection::ownerOfCall { tokenId: token }),
		IScarcityCollectionCalls::tokenOfOwnerByIndex(
			IScarcityCollection::tokenOfOwnerByIndexCall { owner: held, index: U256::ZERO }
		),
		IScarcityCollectionCalls::safeTransferFrom_0(IScarcityCollection::safeTransferFrom_0Call {
			from: held,
			to: empty,
			tokenId: token,
			data: Bytes::new(),
		}),
		IScarcityCollectionCalls::safeTransferFrom_1(IScarcityCollection::safeTransferFrom_1Call {
			from: held,
			to: empty,
			tokenId: token,
		}),
		IScarcityCollectionCalls::transferFrom(IScarcityCollection::transferFromCall {
			from: held,
			to: empty,
			tokenId: token,
		}),
		IScarcityCollectionCalls::approve(IScarcityCollection::approveCall {
			to: empty,
			tokenId: token,
		}),
		IScarcityCollectionCalls::setApprovalForAll(IScarcityCollection::setApprovalForAllCall {
			operator: empty,
			approved: true
		}),
		IScarcityCollectionCalls::getApproved(IScarcityCollection::getApprovedCall {
			tokenId: token,
		}),
		IScarcityCollectionCalls::isApprovedForAll(IScarcityCollection::isApprovedForAllCall {
			owner: held,
			operator: empty
		}),
		IScarcityCollectionCalls::name(IScarcityCollection::nameCall {}),
		IScarcityCollectionCalls::symbol(IScarcityCollection::symbolCall {}),
		IScarcityCollectionCalls::tokenURI(IScarcityCollection::tokenURICall { tokenId: token }),
		IScarcityCollectionCalls::royaltyInfo(IScarcityCollection::royaltyInfoCall {
			tokenId: token,
			salePrice: U256::from(10_000u64),
		}),
		IScarcityCollectionCalls::contractURI(IScarcityCollection::contractURICall {}),
		IScarcityCollectionCalls::locked(IScarcityCollection::lockedCall { tokenId: token }),
		IScarcityCollectionCalls::pledgeOf(IScarcityCollection::pledgeOfCall { tokenId: token }),
		IScarcityCollectionCalls::pledge(IScarcityCollection::pledgeCall {
			tokenId: token,
			pledgee: empty,
			until: 100,
		}),
		IScarcityCollectionCalls::seize(IScarcityCollection::seizeCall {
			tokenId: token,
			to: empty
		}),
		IScarcityCollectionCalls::release(IScarcityCollection::releaseCall { tokenId: token }),
		IScarcityCollectionCalls::defineItem(IScarcityCollection::defineItemCall {
			soulbound: false,
			keys: alloc::vec![],
			values: alloc::vec![],
		}),
		IScarcityCollectionCalls::mint(IScarcityCollection::mintCall {
			item,
			to: empty,
			keys: alloc::vec![],
			values: alloc::vec![],
		}),
		IScarcityCollectionCalls::forceTransfer(IScarcityCollection::forceTransferCall {
			tokenId: token,
			to: empty,
		}),
		IScarcityCollectionCalls::forceBurn(IScarcityCollection::forceBurnCall { tokenId: token }),
		IScarcityCollectionCalls::collectionOwner(IScarcityCollection::collectionOwnerCall {}),
		IScarcityCollectionCalls::owner(IScarcityCollection::ownerCall {}),
		IScarcityCollectionCalls::itemSupply(IScarcityCollection::itemSupplyCall { item }),
		IScarcityCollectionCalls::instanceInfo(IScarcityCollection::instanceInfoCall {
			tokenId: token,
		}),
		IScarcityCollectionCalls::collectionMetadata(IScarcityCollection::collectionMetadataCall {
			key: Bytes::from_static(NAME_KEY)
		}),
		IScarcityCollectionCalls::itemMetadata(IScarcityCollection::itemMetadataCall {
			item,
			key: Bytes::from_static(NAME_KEY),
		}),
		IScarcityCollectionCalls::instanceMetadata(IScarcityCollection::instanceMetadataCall {
			tokenId: token,
			key: Bytes::from_static(NAME_KEY),
		}),
		IScarcityCollectionCalls::setCollectionMetadata(
			IScarcityCollection::setCollectionMetadataCall {
				key: Bytes::from_static(NAME_KEY),
				value: Bytes::from_static(b"v"),
			}
		),
		IScarcityCollectionCalls::removeCollectionMetadata(
			IScarcityCollection::removeCollectionMetadataCall { key: Bytes::from_static(NAME_KEY) }
		),
		IScarcityCollectionCalls::setItemMetadata(IScarcityCollection::setItemMetadataCall {
			item,
			key: Bytes::from_static(NAME_KEY),
			value: Bytes::from_static(b"v"),
		}),
		IScarcityCollectionCalls::removeItemMetadata(IScarcityCollection::removeItemMetadataCall {
			item,
			key: Bytes::from_static(NAME_KEY),
		}),
		IScarcityCollectionCalls::setInstanceMetadata(
			IScarcityCollection::setInstanceMetadataCall {
				tokenId: token,
				key: Bytes::from_static(NAME_KEY),
				value: Bytes::from_static(b"v"),
			}
		),
		IScarcityCollectionCalls::removeInstanceMetadata(
			IScarcityCollection::removeInstanceMetadataCall {
				tokenId: token,
				key: Bytes::from_static(NAME_KEY),
			}
		),
		IScarcityCollectionCalls::nominateCollectionOwner(
			IScarcityCollection::nominateCollectionOwnerCall { successor: empty }
		),
		IScarcityCollectionCalls::clearCollectionOwnerNomination(
			IScarcityCollection::clearCollectionOwnerNominationCall {}
		),
		IScarcityCollectionCalls::claimCollectionOwnership(
			IScarcityCollection::claimCollectionOwnershipCall {}
		),
		IScarcityCollectionCalls::deleteItem(IScarcityCollection::deleteItemCall { item }),
		IScarcityCollectionCalls::deleteCollection(IScarcityCollection::deleteCollectionCall {}),
		IScarcityCollectionCalls::pendingCollectionOwner(
			IScarcityCollection::pendingCollectionOwnerCall {}
		),
		IScarcityCollectionCalls::collectionOwnerDeposit(
			IScarcityCollection::collectionOwnerDepositCall {}
		),
		IScarcityCollectionCalls::hasCollectionMetadata(
			IScarcityCollection::hasCollectionMetadataCall { key: Bytes::from_static(NAME_KEY) }
		),
		IScarcityCollectionCalls::hasItemMetadata(IScarcityCollection::hasItemMetadataCall {
			item,
			key: Bytes::from_static(NAME_KEY),
		}),
		IScarcityCollectionCalls::hasInstanceMetadata(
			IScarcityCollection::hasInstanceMetadataCall {
				tokenId: token,
				key: Bytes::from_static(NAME_KEY),
			}
		),
	];

	let covered = calls.iter().map(|call| call.selector()).collect::<Vec<_>>();
	for selector in IScarcityCollectionCalls::selectors() {
		assert!(covered.contains(&selector), "no case for selector {selector:?}");
	}
	assert_eq!(covered.len(), IScarcityCollectionCalls::COUNT);
	calls
}

/// No function of either interface is payable, so every one of them must reject attached value.
///
/// Arguments are the ones that would otherwise succeed, which is what makes each case prove the
/// rejection wins over the real path rather than over some other revert.
#[test]
fn every_method_rejects_attached_value() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder) = purse(0xDD);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder.clone(),
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);
		let held: Address = holder_address.0.into();
		let (empty_address, _) = purse(0xEE);
		let empty: Address = empty_address.0.into();

		let calls = all_collection_calls(token, item, held, empty);

		for call in &calls {
			let method = alloc::format!("selector {:02x?}", call.selector());
			assert_rejects_value(&alice, target, call.abi_encode(), &method);
		}

		let factory =
			IScarcityFactoryCalls::createCollection(IScarcityFactory::createCollectionCall {});
		assert_eq!(IScarcityFactoryCalls::COUNT, 1);
		assert_rejects_value(&alice, factory_address(), factory.abi_encode(), "createCollection");

		// None of the mutators above took effect.
		assert_eq!(NftsByOwner::<Test>::get(&holder).unwrap().instance, instance);
		assert!(NftsByOwner::<Test>::get(account_of::<Test>(&empty)).is_none());
		assert_eq!(Collections::<Test>::get(collection).unwrap().next_item_index, 1);
		assert!(Collections::<Test>::get(collection + 1).is_none());
	});
}

/// The keys the ERC-721 surface reads as strings only take UTF-8 through this precompile,
/// at every scope the read resolves. Other keys keep taking arbitrary bytes.
#[test]
fn reserved_metadata_values_must_be_utf8() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder) = purse(0xCC);
		let target = collection_address(collection);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			vec![],
		)
		.unwrap();
		let bad = Bytes::from(alloc::vec![0xffu8, 0xfe]);
		const REASON: &str = "reserved metadata value is not valid UTF-8";

		// `name`, `symbol` and `contractURI` resolve at collection scope only; `tokenURI`
		// resolves at all three, so each of its scopes guards it.
		for reserved in [NAME_KEY, SYMBOL_KEY, TOKEN_URI_KEY, CONTRACT_URI_KEY] {
			call_reverted_with(
				&alice,
				target,
				IScarcityCollection::setCollectionMetadataCall {
					key: Bytes::from(reserved.to_vec()),
					value: bad.clone(),
				}
				.abi_encode(),
				REASON,
			);
		}
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::setItemMetadataCall {
				item,
				key: Bytes::from(TOKEN_URI_KEY.to_vec()),
				value: bad.clone(),
			}
			.abi_encode(),
			REASON,
		);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::setInstanceMetadataCall {
				tokenId: U256::from(instance),
				key: Bytes::from(TOKEN_URI_KEY.to_vec()),
				value: bad.clone(),
			}
			.abi_encode(),
			REASON,
		);

		// `defineItem` and `mint` carry metadata too, so the same key is reachable without
		// touching a setter.
		let reserved_pair =
			|value: Bytes| (alloc::vec![Bytes::from(TOKEN_URI_KEY.to_vec())], alloc::vec![value]);
		let (keys, values) = reserved_pair(bad.clone());
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::defineItemCall { soulbound: false, keys, values }.abi_encode(),
			REASON,
		);
		let (keys, values) = reserved_pair(bad.clone());
		let (empty_address, _) = purse(0xDD);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::mintCall { item, to: empty_address.0.into(), keys, values }
				.abi_encode(),
			REASON,
		);

		// The guard keys on the reserved names, not on the bytes: the same value goes through
		// under any other key.
		call_ok(
			&alice,
			target,
			IScarcityCollection::setCollectionMetadataCall {
				key: Bytes::from(b"policy".to_vec()),
				value: bad,
			}
			.abi_encode(),
		);
		assert!(CollectionMetadata::<Test>::contains_key(collection, key(b"policy")));
	});
}

/// The policy is per-runtime, so the reads must not depend on it: a chain wiring
/// `MetadataPolicy = ()` stores whatever it is given, and entries written before a policy was
/// wired keep whatever they hold. Decoding lossily keeps such a collection readable instead of
/// failing every ERC-721 consumer that asks.
///
/// Written straight to storage because this mock mirrors the runtime and its policy refuses these
/// values, which is what `reserved_metadata_values_must_be_utf8` covers.
#[test]
fn a_reserved_value_written_natively_reads_lossily() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder) = purse(0xCC);
		let target = collection_address(collection);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			vec![],
		)
		.unwrap();

		for reserved in [NAME_KEY, SYMBOL_KEY, TOKEN_URI_KEY] {
			CollectionMetadata::<Test>::insert(
				collection,
				key(reserved),
				indiv_pallet_scarcity::MetadataEntry { value: value(&[0xff]), deposit: 0u64 },
			);
		}

		let data = call_ok(&alice, target, IScarcityCollection::nameCall {}.abi_encode());
		assert_eq!(IScarcityCollection::nameCall::abi_decode_returns(&data).unwrap(), "\u{fffd}");
		let data = call_ok(&alice, target, IScarcityCollection::symbolCall {}.abi_encode());
		assert_eq!(IScarcityCollection::symbolCall::abi_decode_returns(&data).unwrap(), "\u{fffd}");
		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::tokenURICall { tokenId: U256::from(instance) }.abi_encode(),
		);
		assert_eq!(
			IScarcityCollection::tokenURICall::abi_decode_returns(&data).unwrap(),
			"\u{fffd}"
		);
	});
}

#[test]
fn collection_metadata_set_and_remove_via_precompile() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let target = collection_address(collection);
		let k = Bytes::from(b"policy".to_vec());
		let read_value = |caller: &AccountId32| {
			let data = call_ok(
				caller,
				target,
				IScarcityCollection::collectionMetadataCall { key: k.clone() }.abi_encode(),
			);
			IScarcityCollection::collectionMetadataCall::abi_decode_returns(&data).unwrap()
		};
		let read_present = |caller: &AccountId32| {
			let data = call_ok(
				caller,
				target,
				IScarcityCollection::hasCollectionMetadataCall { key: k.clone() }.abi_encode(),
			);
			IScarcityCollection::hasCollectionMetadataCall::abi_decode_returns(&data).unwrap()
		};

		assert!(!read_present(&alice));
		call_ok(
			&alice,
			target,
			IScarcityCollection::setCollectionMetadataCall {
				key: k.clone(),
				value: Bytes::from(b"open".to_vec()),
			}
			.abi_encode(),
		);
		assert_eq!(read_value(&alice).as_ref(), b"open");
		assert!(read_present(&alice));

		// An empty value is a real entry: the raw getter cannot distinguish it from an
		// unset key, which is exactly what the presence getter is for.
		call_ok(
			&alice,
			target,
			IScarcityCollection::setCollectionMetadataCall { key: k.clone(), value: Bytes::new() }
				.abi_encode(),
		);
		assert!(read_value(&alice).is_empty());
		assert!(read_present(&alice));

		call_ok(
			&alice,
			target,
			IScarcityCollection::removeCollectionMetadataCall { key: k.clone() }.abi_encode(),
		);
		assert!(read_value(&alice).is_empty());
		assert!(!read_present(&alice));

		// Removing an absent key succeeds as a no-op, mirroring the pallet call.
		call_ok(
			&alice,
			target,
			IScarcityCollection::removeCollectionMetadataCall { key: k }.abi_encode(),
		);
	});
}

#[test]
fn item_metadata_set_and_remove_via_precompile() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let target = collection_address(collection);
		let k = Bytes::from(b"rarity".to_vec());
		let read_value = || {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::itemMetadataCall { item, key: k.clone() }.abi_encode(),
			);
			IScarcityCollection::itemMetadataCall::abi_decode_returns(&data).unwrap()
		};
		let read_present = || {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::hasItemMetadataCall { item, key: k.clone() }.abi_encode(),
			);
			IScarcityCollection::hasItemMetadataCall::abi_decode_returns(&data).unwrap()
		};

		call_ok(
			&alice,
			target,
			IScarcityCollection::setItemMetadataCall {
				item,
				key: k.clone(),
				value: Bytes::from(b"rare".to_vec()),
			}
			.abi_encode(),
		);
		assert_eq!(read_value().as_ref(), b"rare");
		assert!(read_present());

		call_ok(
			&alice,
			target,
			IScarcityCollection::removeItemMetadataCall { item, key: k.clone() }.abi_encode(),
		);
		assert!(read_value().is_empty());
		assert!(!read_present());

		// A collection default resolves through the raw getter but is not item-scope
		// presence, so a write-once policy at the item scope stays enforceable.
		call_ok(
			&alice,
			target,
			IScarcityCollection::setCollectionMetadataCall {
				key: k.clone(),
				value: Bytes::from(b"common".to_vec()),
			}
			.abi_encode(),
		);
		assert_eq!(read_value().as_ref(), b"common");
		assert!(!read_present());
	});
}

#[test]
fn instance_metadata_set_and_remove_via_precompile() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);
		let k = Bytes::from(b"level".to_vec());
		let read_value = || {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::instanceMetadataCall { tokenId: token, key: k.clone() }
					.abi_encode(),
			);
			IScarcityCollection::instanceMetadataCall::abi_decode_returns(&data).unwrap()
		};
		let read_present = || {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::hasInstanceMetadataCall { tokenId: token, key: k.clone() }
					.abi_encode(),
			);
			IScarcityCollection::hasInstanceMetadataCall::abi_decode_returns(&data).unwrap()
		};

		call_ok(
			&alice,
			target,
			IScarcityCollection::setInstanceMetadataCall {
				tokenId: token,
				key: k.clone(),
				value: Bytes::from(b"7".to_vec()),
			}
			.abi_encode(),
		);
		assert_eq!(read_value().as_ref(), b"7");
		assert!(read_present());

		call_ok(
			&alice,
			target,
			IScarcityCollection::removeInstanceMetadataCall { tokenId: token, key: k.clone() }
				.abi_encode(),
		);
		assert!(read_value().is_empty());
		assert!(!read_present());

		// An item default resolves through the raw getter but is not instance-scope
		// presence.
		call_ok(
			&alice,
			target,
			IScarcityCollection::setItemMetadataCall {
				item,
				key: k.clone(),
				value: Bytes::from(b"1".to_vec()),
			}
			.abi_encode(),
		);
		assert_eq!(read_value().as_ref(), b"1");
		assert!(!read_present());

		// An instance of another collection must not be mutable through this address.
		let other =
			indiv_pallet_scarcity::Pallet::<Test>::do_create_collection(alice.clone()).unwrap();
		let other_item = setup_item(&alice, other);
		let (_, other_holder) = purse(0xCC);
		let foreign = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			other,
			other_item,
			other_holder,
			alloc::vec![],
		)
		.unwrap();
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::setInstanceMetadataCall {
				tokenId: U256::from(foreign),
				key: k,
				value: Bytes::from(b"9".to_vec()),
			}
			.abi_encode(),
			"unknown token",
		);
	});
}

#[test]
fn metadata_mutators_require_collection_owner() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		map_account(&bob);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let token = U256::from(instance);
		let k = Bytes::from(b"k".to_vec());
		let v = Bytes::from(b"v".to_vec());

		for input in [
			IScarcityCollection::setCollectionMetadataCall { key: k.clone(), value: v.clone() }
				.abi_encode(),
			IScarcityCollection::removeCollectionMetadataCall { key: k.clone() }.abi_encode(),
			IScarcityCollection::setItemMetadataCall { item, key: k.clone(), value: v.clone() }
				.abi_encode(),
			IScarcityCollection::removeItemMetadataCall { item, key: k.clone() }.abi_encode(),
			IScarcityCollection::setInstanceMetadataCall {
				tokenId: token,
				key: k.clone(),
				value: v,
			}
			.abi_encode(),
			IScarcityCollection::removeInstanceMetadataCall { tokenId: token, key: k }.abi_encode(),
		] {
			call_reverted_with(&bob, target, input, "caller is not the collection owner");
		}
	});
}

#[test]
fn ownership_handover_via_precompile() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		map_account(&bob);
		let collection = setup_collection(&alice);
		let target = collection_address(collection);
		let bob_address = address_of::<Test>(&bob);
		let pending = |caller: &AccountId32| {
			let data = call_ok(
				caller,
				target,
				IScarcityCollection::pendingCollectionOwnerCall {}.abi_encode(),
			);
			IScarcityCollection::pendingCollectionOwnerCall::abi_decode_returns(&data).unwrap()
		};

		assert_eq!(pending(&alice), Address::ZERO);
		call_ok(
			&alice,
			target,
			IScarcityCollection::nominateCollectionOwnerCall { successor: bob_address }
				.abi_encode(),
		);
		assert_eq!(pending(&alice), bob_address);
		// Nomination alone moves no authority.
		assert_eq!(Collections::<Test>::get(collection).unwrap().owner, alice);

		call_ok(&bob, target, IScarcityCollection::claimCollectionOwnershipCall {}.abi_encode());
		let data =
			call_ok(&alice, target, IScarcityCollection::collectionOwnerCall {}.abi_encode());
		let owner = IScarcityCollection::collectionOwnerCall::abi_decode_returns(&data).unwrap();
		assert_eq!(owner, bob_address);
		assert_eq!(pending(&alice), Address::ZERO);

		// Authority moved with the claim: the former owner is locked out, the new owner
		// controls the collection.
		let define = IScarcityCollection::defineItemCall {
			soulbound: false,
			keys: alloc::vec![],
			values: alloc::vec![],
		}
		.abi_encode();
		call_reverted_with(&alice, target, define.clone(), "caller is not the collection owner");
		call_ok(&bob, target, define);
	});
}

#[test]
fn nomination_clears_via_precompile() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		map_account(&bob);
		let collection = setup_collection(&alice);
		let target = collection_address(collection);

		call_ok(
			&alice,
			target,
			IScarcityCollection::nominateCollectionOwnerCall {
				successor: address_of::<Test>(&bob),
			}
			.abi_encode(),
		);
		call_ok(
			&alice,
			target,
			IScarcityCollection::clearCollectionOwnerNominationCall {}.abi_encode(),
		);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::pendingCollectionOwnerCall {}.abi_encode(),
		);
		let pending =
			IScarcityCollection::pendingCollectionOwnerCall::abi_decode_returns(&data).unwrap();
		assert_eq!(pending, Address::ZERO);
		call_reverted_with(
			&bob,
			target,
			IScarcityCollection::claimCollectionOwnershipCall {}.abi_encode(),
			"caller is not the nominated successor",
		);
	});
}

#[test]
fn ownership_handover_negative_cases() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		let carol = id_to_account(3);
		map_account(&bob);
		map_account(&carol);
		let collection = setup_collection(&alice);
		let target = collection_address(collection);
		let nominate =
			|successor| IScarcityCollection::nominateCollectionOwnerCall { successor }.abi_encode();

		call_reverted_with(
			&bob,
			target,
			nominate(address_of::<Test>(&bob)),
			"caller is not the collection owner",
		);
		call_reverted_with(
			&bob,
			target,
			IScarcityCollection::clearCollectionOwnerNominationCall {}.abi_encode(),
			"caller is not the collection owner",
		);
		call_reverted_with(
			&alice,
			target,
			nominate(Address::ZERO),
			"successor is the zero address",
		);
		call_reverted_with(
			&alice,
			target,
			nominate(address_of::<Test>(&alice)),
			"successor is already the collection owner",
		);

		// A nomination for carol does not let bob claim.
		call_ok(&alice, target, nominate(address_of::<Test>(&carol)));
		call_reverted_with(
			&bob,
			target,
			IScarcityCollection::claimCollectionOwnershipCall {}.abi_encode(),
			"caller is not the nominated successor",
		);
		assert_eq!(Collections::<Test>::get(collection).unwrap().owner, alice);
	});
}

#[test]
fn delete_item_and_collection_via_precompile() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder) = purse(0xBB);
		let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			alice.clone(),
			collection,
			item,
			holder,
			alloc::vec![],
		)
		.unwrap();
		let target = collection_address(collection);
		let k = Bytes::from(b"k".to_vec());
		call_ok(
			&alice,
			target,
			IScarcityCollection::setCollectionMetadataCall {
				key: k.clone(),
				value: Bytes::from(b"v".to_vec()),
			}
			.abi_encode(),
		);
		call_ok(
			&alice,
			target,
			IScarcityCollection::setItemMetadataCall {
				item,
				key: k.clone(),
				value: Bytes::from(b"v".to_vec()),
			}
			.abi_encode(),
		);
		let delete_item = IScarcityCollection::deleteItemCall { item }.abi_encode();
		let delete_collection = IScarcityCollection::deleteCollectionCall {}.abi_encode();

		// Cleanup runs leaves to roots: each precondition blocks until the previous step,
		// and the metadata-remove functions make each step reachable from the EVM.
		call_reverted_with(&alice, target, delete_item.clone(), "item still has live instances");
		call_ok(
			&alice,
			target,
			IScarcityCollection::forceBurnCall { tokenId: U256::from(instance) }.abi_encode(),
		);
		call_reverted_with(
			&alice,
			target,
			delete_item.clone(),
			"item metadata must be removed first",
		);
		call_ok(
			&alice,
			target,
			IScarcityCollection::removeItemMetadataCall { item, key: k.clone() }.abi_encode(),
		);
		call_reverted_with(
			&alice,
			target,
			delete_collection.clone(),
			"item definitions must be deleted first",
		);
		call_ok(&alice, target, delete_item);
		assert!(indiv_pallet_scarcity::ItemDefs::<Test>::get(collection, item).is_none());

		call_reverted_with(
			&alice,
			target,
			delete_collection.clone(),
			"collection metadata must be removed first",
		);
		call_ok(
			&alice,
			target,
			IScarcityCollection::removeCollectionMetadataCall { key: k }.abi_encode(),
		);
		call_ok(&alice, target, delete_collection);
		assert!(Collections::<Test>::get(collection).is_none());

		// The deleted collection's address stops answering.
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::collectionOwnerCall {}.abi_encode(),
			"unknown collection",
		);
	});
}

#[test]
fn delete_ops_require_collection_owner() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		map_account(&bob);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let target = collection_address(collection);

		call_reverted_with(
			&bob,
			target,
			IScarcityCollection::deleteItemCall { item }.abi_encode(),
			"caller is not the collection owner",
		);
		call_reverted_with(
			&bob,
			target,
			IScarcityCollection::deleteCollectionCall {}.abi_encode(),
			"caller is not the collection owner",
		);
		assert!(Collections::<Test>::get(collection).is_some());
	});
}

#[test]
fn collection_owner_deposit_reports_aggregate() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let target = collection_address(collection);
		let read_deposit = || {
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::collectionOwnerDepositCall {}.abi_encode(),
			);
			IScarcityCollection::collectionOwnerDepositCall::abi_decode_returns(&data).unwrap()
		};

		let base = read_deposit();
		assert_eq!(base, U256::from(Collections::<Test>::get(collection).unwrap().owner_deposit));
		assert!(base > U256::ZERO, "the collection record itself carries a deposit");

		call_ok(
			&alice,
			target,
			IScarcityCollection::setCollectionMetadataCall {
				key: Bytes::from(b"k".to_vec()),
				value: Bytes::from(b"v".to_vec()),
			}
			.abi_encode(),
		);
		let grown = read_deposit();
		assert_eq!(grown, U256::from(Collections::<Test>::get(collection).unwrap().owner_deposit));
		assert!(grown > base, "a metadata entry grows the aggregate deposit");

		call_ok(
			&alice,
			target,
			IScarcityCollection::removeCollectionMetadataCall { key: Bytes::from(b"k".to_vec()) }
				.abi_encode(),
		);
		assert_eq!(read_deposit(), base, "removal releases the entry's exact deposit");
	});
}

/// Every pallet error variant the precompile can reach must map to a catchable revert.
///
/// The mapping in `revert_scarcity` is a runtime list, so the compiler cannot flag a variant
/// added to `indiv-pallet-scarcity` later. This test walks the variants from the error type's own
/// metadata and fails on any that starts trapping instead of reverting.
#[test]
fn mapped_scarcity_errors_are_exhaustive() {
	// The ABI covers the pallet's whole owner, holder and pledgee surface, so every error variant
	// is reachable.
	const UNREACHABLE: [&str; 0] = [];

	let pallet_index = match DispatchError::from(indiv_pallet_scarcity::Error::<Test>::NoPermission)
	{
		DispatchError::Module(module) => module.index,
		other => panic!("pallet errors are module errors, got {other:?}"),
	};
	let variants =
		match <indiv_pallet_scarcity::Error<Test> as scale_info::TypeInfo>::type_info().type_def {
			scale_info::TypeDef::Variant(def) => def.variants,
			other => panic!("pallet errors are a variant type, got {other:?}"),
		};
	assert!(!variants.is_empty(), "error metadata carries no variants");

	for variant in &variants {
		let error = DispatchError::Module(sp_runtime::ModuleError {
			index: pallet_index,
			error: [variant.index, 0, 0, 0],
			message: None,
		});
		let reverts = matches!(revert_scarcity::<Test>(error), Error::Revert(_));
		let reachable = !UNREACHABLE.contains(&variant.name);
		assert_eq!(
			reverts,
			reachable,
			"{}: reverts={reverts}, but it is {} through this precompile. Map it in \
			 `revert_scarcity`, or add it to UNREACHABLE if the ABI cannot reach it.",
			variant.name,
			if reachable { "reachable" } else { "unreachable" }
		);
	}

	for name in UNREACHABLE {
		assert!(
			variants.iter().any(|variant| variant.name == name),
			"UNREACHABLE lists {name}, which no longer exists in the pallet"
		);
	}
}

/// An invalid token is reported before the receiver limitation, not after.
///
/// The two failures compete only on `safeTransferFrom` to a destination carrying code. EIP-721
/// orders "not a valid NFT" first, and the acknowledgement belongs after a completed transfer, so
/// the token lookup has to win.
#[test]
fn safe_transfer_reports_an_unknown_token_before_the_receiver_limit() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder, _) = mint_to_funded_purse(&alice, collection, item, 0xBB);
		let target = collection_address(collection);
		// A precompile address carries code, as in `safe_transfer_reaches_purses_but_not_code`.
		let with_code = Address::from(factory_address().0);

		for input in [
			IScarcityCollection::safeTransferFrom_1Call {
				from: holder_address.0.into(),
				to: with_code,
				tokenId: U256::from(u64::MAX),
			}
			.abi_encode(),
			IScarcityCollection::safeTransferFrom_0Call {
				from: holder_address.0.into(),
				to: with_code,
				tokenId: U256::from(u64::MAX),
				data: Bytes::from_static(b"payload"),
			}
			.abi_encode(),
		] {
			call_reverted_with(&holder, target, input, "unknown token");
		}
	});
}

/// A caller that is neither the holder nor `from` is told about `from` first.
///
/// Each half is covered alone elsewhere; this pins which wins when both are wrong, so the
/// precedence cannot be swapped silently.
#[test]
fn holder_transfer_reports_the_wrong_holder_before_the_wrong_caller() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, _, instance) = mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (stranger_address, stranger) = purse(0xCC);
		let (empty_address, _) = purse(0xEE);
		let target = collection_address(collection);

		// `from` names a purse that does not hold the token, and the caller is a third party.
		call_reverted_with(
			&stranger,
			target,
			IScarcityCollection::transferFromCall {
				from: stranger_address.0.into(),
				to: empty_address.0.into(),
				tokenId: U256::from(instance),
			}
			.abi_encode(),
			"transfer from the wrong holder",
		);
	});
}

#[test]
fn balance_of_a_purse_that_never_held_anything_is_zero() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let (never_used, _) = purse(0xAF);
		let target = collection_address(collection);

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::balanceOfCall { owner: never_used.0.into() }.abi_encode(),
		);
		let balance = IScarcityCollection::balanceOfCall::abi_decode_returns(&data).unwrap();
		assert_eq!(balance, U256::ZERO);
	});
}

#[test]
fn token_of_owner_by_index_serves_index_zero_only() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, _, instance) = mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (empty_address, _) = purse(0xEE);
		let target = collection_address(collection);
		let held: Address = holder_address.0.into();

		let data = call_ok(
			&alice,
			target,
			IScarcityCollection::tokenOfOwnerByIndexCall { owner: held, index: U256::ZERO }
				.abi_encode(),
		);
		let token =
			IScarcityCollection::tokenOfOwnerByIndexCall::abi_decode_returns(&data).unwrap();
		assert_eq!(token, U256::from(instance));

		// A purse holds at most one instance, so its balance is 1 and index 1 is out of range.
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::tokenOfOwnerByIndexCall { owner: held, index: U256::from(1u64) }
				.abi_encode(),
			"token index out of range",
		);
		// An owner holding nothing has balance 0, so even index 0 is out of range.
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::tokenOfOwnerByIndexCall {
				owner: empty_address.0.into(),
				index: U256::ZERO,
			}
			.abi_encode(),
			"token index out of range",
		);
		call_reverted_with(
			&alice,
			target,
			IScarcityCollection::tokenOfOwnerByIndexCall {
				owner: Address::ZERO,
				index: U256::ZERO,
			}
			.abi_encode(),
			"balance query for the zero address",
		);

		// A holder of another collection is not this collection's holder.
		let other = setup_collection(&alice);
		call_reverted_with(
			&alice,
			collection_address(other),
			IScarcityCollection::tokenOfOwnerByIndexCall { owner: held, index: U256::ZERO }
				.abi_encode(),
			"token index out of range",
		);
	});
}

/// Native operations produce no EVM log, which consumers would expect for every move under
/// ERC-721 and for every `tokenURI` change under ERC-4906, both of which this address claims.
///
/// Pins the gap deliberately rather than describing it: the planned reconstruction of these logs
/// inside `pallet-revive` will make this test fail, which is the point at which it should be
/// replaced by an assertion on the reconstructed log.
#[test]
fn native_operations_emit_no_evm_log() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, holder, instance) = mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (_, to) = purse(0xCC);

		// The mint above went through the pallet, not the precompile.
		assert_no_contract_event();

		assert_ok!(Scarcity::force_transfer(
			RuntimeOrigin::signed(alice.clone()),
			instance,
			to.clone()
		));
		assert_no_contract_event();

		assert_ok!(indiv_pallet_scarcity::Pallet::<Test>::do_transfer_by_holder(
			&to,
			instance,
			holder.clone()
		));
		assert_no_contract_event();

		// The same `tokenURI` writes the precompile announces under ERC-4906, taken natively.
		assert_ok!(Scarcity::set_collection_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			key(TOKEN_URI_KEY),
			Some(value(b"collection"))
		));
		assert_ok!(Scarcity::set_item_metadata(
			RuntimeOrigin::signed(alice.clone()),
			collection,
			item,
			key(TOKEN_URI_KEY),
			Some(value(b"item"))
		));
		assert_ok!(Scarcity::set_instance_metadata(
			RuntimeOrigin::signed(alice),
			instance,
			key(TOKEN_URI_KEY),
			Some(value(b"instance"))
		));
		assert_no_contract_event();
	});
}

#[test]
fn metadata_writes_announce_only_standard_reads() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, _, instance) = mint_to_funded_purse(&alice, collection, item, 0xBB);
		let target = collection_address(collection);
		let token = U256::from(instance);
		let every_token = IScarcityCollection::BatchMetadataUpdate {
			fromTokenId: U256::ZERO,
			toTokenId: U256::MAX,
		};

		// Instance scope names the one token it changed.
		System::reset_events();
		call_ok(
			&alice,
			target,
			IScarcityCollection::setInstanceMetadataCall {
				tokenId: token,
				key: Bytes::from_static(TOKEN_URI_KEY),
				value: Bytes::from_static(b"ipfs://one"),
			}
			.abi_encode(),
		);
		assert_only_contract_event(target, IScarcityCollection::MetadataUpdate { tokenId: token });

		// Item and collection scope reach an unbounded set, so they announce every id.
		System::reset_events();
		call_ok(
			&alice,
			target,
			IScarcityCollection::setItemMetadataCall {
				item,
				key: Bytes::from_static(TOKEN_URI_KEY),
				value: Bytes::from_static(b"ipfs://item"),
			}
			.abi_encode(),
		);
		assert_only_contract_event(target, every_token.clone());

		System::reset_events();
		call_ok(
			&alice,
			target,
			IScarcityCollection::removeCollectionMetadataCall {
				key: Bytes::from_static(TOKEN_URI_KEY),
			}
			.abi_encode(),
		);
		assert_only_contract_event(target, every_token);

		// `contractURI` is ERC-7572's, and only at collection scope.
		System::reset_events();
		call_ok(
			&alice,
			target,
			IScarcityCollection::setCollectionMetadataCall {
				key: Bytes::from_static(CONTRACT_URI_KEY),
				value: Bytes::from_static(b"ipfs://collection"),
			}
			.abi_encode(),
		);
		assert_only_contract_event(target, IScarcityCollection::ContractURIUpdated {});

		System::reset_events();
		call_ok(
			&alice,
			target,
			IScarcityCollection::setItemMetadataCall {
				item,
				key: Bytes::from_static(CONTRACT_URI_KEY),
				value: Bytes::from_static(b"ignored"),
			}
			.abi_encode(),
		);
		assert_no_contract_event();

		// No standard read reflects these, so announcing them would have consumers refetch a
		// document that did not move.
		for (key, value) in [
			(NAME_KEY, b"Ducks".as_slice()),
			(SYMBOL_KEY, b"DUCK".as_slice()),
			(b"rarity".as_slice(), b"legendary".as_slice()),
		] {
			System::reset_events();
			call_ok(
				&alice,
				target,
				IScarcityCollection::setCollectionMetadataCall {
					key: Bytes::copy_from_slice(key),
					value: Bytes::copy_from_slice(value),
				}
				.abi_encode(),
			);
			assert_no_contract_event();
		}
	});
}

#[test]
fn handover_and_deletion_emit_events() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let bob = id_to_account(2);
		map_account(&bob);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let target = collection_address(collection);

		// Nomination moves no authority, so it announces nothing.
		System::reset_events();
		call_ok(
			&alice,
			target,
			IScarcityCollection::nominateCollectionOwnerCall {
				successor: address_of::<Test>(&bob),
			}
			.abi_encode(),
		);
		assert_no_contract_event();

		System::reset_events();
		call_ok(&bob, target, IScarcityCollection::claimCollectionOwnershipCall {}.abi_encode());
		assert_only_contract_event(
			target,
			IScarcityCollection::OwnershipTransferred {
				previousOwner: address_of::<Test>(&alice),
				newOwner: address_of::<Test>(&bob),
			},
		);

		System::reset_events();
		call_ok(&bob, target, IScarcityCollection::deleteItemCall { item }.abi_encode());
		assert_only_contract_event(target, IScarcityCollection::ItemDeleted { item });

		System::reset_events();
		call_ok(&bob, target, IScarcityCollection::deleteCollectionCall {}.abi_encode());
		assert_only_contract_event(target, IScarcityCollection::CollectionDeleted {});
	});
}

/// A basis-points value that is not exactly a `u128` is refused, not read from its prefix.
///
/// `Decode` would take the first 16 bytes of a longer value and ignore the rest, so an
/// ABI-encoded `uint256` written here would quote whatever its low half happened to say. Both
/// orderings are covered because the mistake is plausible in either: a little-endian value pads on
/// the right, an ABI word on the left.
#[test]
fn royalty_basis_points_reject_a_value_that_is_not_exactly_u128() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (_, _, instance) = mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (receiver, _) = purse(0xCC);
		let target = collection_address(collection);
		let token = U256::from(instance);

		set_collection_royalty(&alice, collection, receiver, 250);
		let quoted = royalty_of(&alice, target, token, 10_000);
		assert_eq!(quoted.royaltyAmount, U256::from(250u64), "the well-formed pair must quote");

		// A 32-byte ABI word holding the same share, as an ABI encoder writes it: big-endian,
		// so its leading bytes are the zeros a `u128` decode would read instead.
		let mut abi_word = [0u8; 32];
		abi_word[16..].copy_from_slice(&250u128.to_be_bytes());
		// The same share with trailing padding, which `Decode` would also have accepted.
		let mut padded = codec::Encode::encode(&250u128);
		padded.extend_from_slice(&[0u8; 4]);

		for encoded in [abi_word.to_vec(), padded] {
			assert_ok!(Scarcity::set_collection_metadata(
				RuntimeOrigin::signed(alice.clone()),
				collection,
				key(ROYALTY_BASIS_POINTS_KEY),
				Some(value(&encoded))
			));
			let quoted = royalty_of(&alice, target, token, 10_000);
			assert_eq!(quoted.receiver, Address::ZERO, "over-long value must not quote");
			assert_eq!(quoted.royaltyAmount, U256::ZERO);
		}
	});
}

/// One collection whose instance sits at a funded eth-derived purse, with a funded pledgee.
struct PledgeWorld {
	alice: AccountId32,
	collection: CollectionId,
	target: H160,
	holder_address: Address,
	holder: AccountId32,
	instance: InstanceId,
	token: U256,
	pledgee_address: Address,
	pledgee: AccountId32,
}

/// The pallet clock when a pledge world starts.
const PLEDGE_NOW: u64 = 1_000;
/// When the pledges these tests make stop having effect.
const PLEDGE_UNTIL: u64 = 1_100;

impl PledgeWorld {
	fn new() -> Self {
		MockNow::set(PLEDGE_NOW);
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let (holder_address, holder, instance) =
			mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (pledgee_address, pledgee) = purse(0xAA);
		Balances::make_free_balance_be(&pledgee, u64::MAX / 4);
		Self {
			alice,
			collection,
			target: collection_address(collection),
			holder_address: holder_address.0.into(),
			holder,
			instance,
			token: U256::from(instance),
			pledgee_address: pledgee_address.0.into(),
			pledgee,
		}
	}

	/// Pledge the instance to the pledgee natively, as `AsScarcity` dispatches it: the record
	/// leaves the purse before the call and the call writes it back with one more move spent.
	fn pledge_natively(&self) {
		let nft = NftsByOwner::<Test>::take(&self.holder).unwrap();
		let origin = RuntimeOrigin::from(indiv_pallet_scarcity::Origin::<Test>::Nft {
			owner: self.holder.clone(),
			nft,
		});
		assert_ok!(Scarcity::pledge(origin, self.pledgee.clone(), PLEDGE_UNTIL));
	}

	fn pledge_of(&self) -> (Address, u64) {
		let data = call_ok(
			&self.alice,
			self.target,
			IScarcityCollection::pledgeOfCall { tokenId: self.token }.abi_encode(),
		);
		let answer = IScarcityCollection::pledgeOfCall::abi_decode_returns(&data).unwrap();
		(answer.pledgee, answer.until)
	}

	fn locked(&self) -> bool {
		let data = call_ok(
			&self.alice,
			self.target,
			IScarcityCollection::lockedCall { tokenId: self.token }.abi_encode(),
		);
		IScarcityCollection::lockedCall::abi_decode_returns(&data).unwrap()
	}

	fn seize(&self, to: Address) -> Vec<u8> {
		IScarcityCollection::seizeCall { tokenId: self.token, to }.abi_encode()
	}

	fn transfer_from(&self, to: Address) -> Vec<u8> {
		IScarcityCollection::transferFromCall { from: self.holder_address, to, tokenId: self.token }
			.abi_encode()
	}
}

#[test]
fn pledge_of_reports_only_a_pledge_with_effect() {
	new_test_ext().execute_with(|| {
		let world = PledgeWorld::new();
		assert_eq!(world.pledge_of(), (Address::ZERO, 0));
		assert!(!world.locked());

		world.pledge_natively();
		assert_eq!(world.pledge_of(), (world.pledgee_address, PLEDGE_UNTIL));
		assert!(world.locked(), "a pledged token is locked to its holder");

		MockNow::set(PLEDGE_UNTIL);
		assert_eq!(world.pledge_of(), (Address::ZERO, 0), "an expired pledge reads as none");
		assert!(!world.locked());
	});
}

/// A pledge is not an approval, so the ERC-721 approval reads stay empty and `approve` keeps
/// reverting while one stands.
#[test]
fn a_pledge_is_not_an_approval() {
	new_test_ext().execute_with(|| {
		let world = PledgeWorld::new();
		world.pledge_natively();

		let data = call_ok(
			&world.alice,
			world.target,
			IScarcityCollection::getApprovedCall { tokenId: world.token }.abi_encode(),
		);
		assert_eq!(
			IScarcityCollection::getApprovedCall::abi_decode_returns(&data).unwrap(),
			Address::ZERO
		);
		let data = call_ok(
			&world.alice,
			world.target,
			IScarcityCollection::isApprovedForAllCall {
				owner: world.holder_address,
				operator: world.pledgee_address,
			}
			.abi_encode(),
		);
		assert!(!IScarcityCollection::isApprovedForAllCall::abi_decode_returns(&data).unwrap());
		call_reverted_with(
			&world.holder,
			world.target,
			IScarcityCollection::approveCall { to: Address::ZERO, tokenId: world.token }
				.abi_encode(),
			ERR_APPROVALS_UNSUPPORTED,
		);
		assert_eq!(world.pledge_of(), (world.pledgee_address, PLEDGE_UNTIL));
	});
}

#[test]
fn the_holder_pledges_through_the_precompile() {
	new_test_ext().execute_with(|| {
		let world = PledgeWorld::new();
		let before = NftsByOwner::<Test>::get(&world.holder).unwrap();
		let pledge = |pledgee: Address, until: u64| {
			IScarcityCollection::pledgeCall { tokenId: world.token, pledgee, until }.abi_encode()
		};

		call_reverted_with(
			&world.alice,
			world.target,
			pledge(world.pledgee_address, PLEDGE_UNTIL),
			"caller does not hold this token",
		);
		call_reverted_with(
			&world.holder,
			world.target,
			pledge(Address::ZERO, PLEDGE_UNTIL),
			ERR_ZERO_PLEDGEE,
		);
		call_reverted_with(
			&world.holder,
			world.target,
			pledge(world.holder_address, PLEDGE_UNTIL),
			"token cannot be pledged to its holder",
		);
		for until in [PLEDGE_NOW, PLEDGE_NOW + 3_600 + 1] {
			call_reverted_with(
				&world.holder,
				world.target,
				pledge(world.pledgee_address, until),
				"pledge must end in the future and within the maximum duration",
			);
		}
		assert_no_contract_event();

		call_ok(&world.holder, world.target, pledge(world.pledgee_address, PLEDGE_UNTIL));

		assert_only_contract_event(
			world.target,
			IScarcityCollection::Locked { tokenId: world.token },
		);
		let after = NftsByOwner::<Test>::get(&world.holder).unwrap();
		assert_eq!(
			after.pledge,
			Some(indiv_pallet_scarcity::Pledge {
				pledgee: world.pledgee.clone(),
				until: PLEDGE_UNTIL
			})
		);
		assert_eq!(after.moves, before.moves, "a paid pledge spends no feeless move");
		call_reverted_with(
			&world.holder,
			world.target,
			pledge(address_of::<Test>(&world.alice), PLEDGE_UNTIL),
			"token already carries a pledge",
		);
	});
}

#[test]
fn a_soulbound_token_cannot_be_pledged() {
	new_test_ext().execute_with(|| {
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item_as(&alice, collection, Transferability::Soulbound);
		let (_, holder, instance) = mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (pledgee, _) = purse(0xAA);

		call_reverted_with(
			&holder,
			collection_address(collection),
			IScarcityCollection::pledgeCall {
				tokenId: U256::from(instance),
				pledgee: pledgee.0.into(),
				until: 100,
			}
			.abi_encode(),
			"token is soulbound to its purse key",
		);
	});
}

#[test]
fn the_pledgee_seizes_into_an_empty_key() {
	new_test_ext().execute_with(|| {
		let world = PledgeWorld::new();
		world.pledge_natively();
		let (to_address, to) = purse(0xCC);
		let to_address: Address = to_address.0.into();
		let before = NftsByOwner::<Test>::get(&world.holder).unwrap();
		assert_eq!(before.moves, 1, "the native pledge spent a feeless move");

		call_ok(&world.pledgee, world.target, world.seize(to_address));

		assert!(NftsByOwner::<Test>::get(&world.holder).is_none());
		let moved = NftsByOwner::<Test>::get(&to).expect("the destination holds the token");
		assert_eq!(moved.instance, world.instance);
		assert_eq!(moved.pledge, None);
		assert_eq!(moved.moves, 0, "a seize is a paid move and refills the budget");
		assert_eq!(moved.state_nonce, before.state_nonce + 1);
		assert_eq!(
			Instances::<Test>::get(world.instance),
			Some(indiv_pallet_scarcity::Location::Purse(to))
		);
		assert_contract_event(world.target, IScarcityCollection::Unlocked { tokenId: world.token });
		assert_contract_event(
			world.target,
			IScarcityCollection::Transfer {
				from: world.holder_address,
				to: to_address,
				tokenId: world.token,
			},
		);
		assert_eq!(contract_event_count(), 2);
		assert_eq!(world.pledge_of(), (Address::ZERO, 0));
		assert!(!world.locked());
	});
}

#[test]
fn only_the_pledgee_seizes_and_only_into_an_empty_key_while_the_pledge_lasts() {
	new_test_ext().execute_with(|| {
		let world = PledgeWorld::new();
		world.pledge_natively();
		let (empty, _) = purse(0xCC);
		let empty: Address = empty.0.into();
		let item = setup_item(&world.alice, world.collection);
		let (occupied, _, _) = mint_to_funded_purse(&world.alice, world.collection, item, 0xDD);

		let cases: [(&AccountId32, Address, &str); 5] = [
			(&world.alice, empty, ERR_NOT_PLEDGEE),
			(&world.holder, empty, ERR_NOT_PLEDGEE),
			(&world.pledgee, Address::ZERO, ERR_ZERO_DESTINATION),
			(&world.pledgee, occupied.0.into(), "destination purse already holds an instance"),
			(&world.pledgee, world.holder_address, ERR_SELF_TRANSFER),
		];
		for (caller, to, reason) in cases {
			call_reverted_with(caller, world.target, world.seize(to), reason);
		}

		MockNow::set(PLEDGE_UNTIL);
		call_reverted_with(&world.pledgee, world.target, world.seize(empty), ERR_NOT_PLEDGEE);

		assert_eq!(
			Instances::<Test>::get(world.instance),
			Some(indiv_pallet_scarcity::Location::Purse(world.holder.clone()))
		);
		assert_no_contract_event();
	});
}

#[test]
fn the_pledgee_releases_and_the_token_stays() {
	new_test_ext().execute_with(|| {
		let world = PledgeWorld::new();
		world.pledge_natively();
		let release = IScarcityCollection::releaseCall { tokenId: world.token }.abi_encode();

		call_reverted_with(&world.alice, world.target, release.clone(), ERR_NOT_PLEDGEE);
		call_reverted_with(&world.holder, world.target, release.clone(), ERR_NOT_PLEDGEE);
		call_ok(&world.pledgee, world.target, release.clone());

		assert_only_contract_event(
			world.target,
			IScarcityCollection::Unlocked { tokenId: world.token },
		);
		assert_eq!(NftsByOwner::<Test>::get(&world.holder).unwrap().pledge, None);
		assert_eq!(world.pledge_of(), (Address::ZERO, 0));
		call_reverted_with(&world.pledgee, world.target, release, ERR_NOT_PLEDGEE);

		let (empty, _) = purse(0xCC);
		call_ok(&world.holder, world.target, world.transfer_from(empty.0.into()));
	});
}

/// No ERC-721 transfer function moves a pledged token: the holder, the pledgee and every other
/// caller are refused, each with its own reason, and `seize` is the pledgee's move.
#[test]
fn transfer_from_refuses_every_caller_while_a_pledge_has_effect() {
	new_test_ext().execute_with(|| {
		let world = PledgeWorld::new();
		world.pledge_natively();
		let before = NftsByOwner::<Test>::get(&world.holder).unwrap();
		let (to_address, to) = purse(0xCC);
		let to_address: Address = to_address.0.into();
		let safe_transfers = [
			IScarcityCollection::safeTransferFrom_1Call {
				from: world.holder_address,
				to: to_address,
				tokenId: world.token,
			}
			.abi_encode(),
			IScarcityCollection::safeTransferFrom_0Call {
				from: world.holder_address,
				to: to_address,
				tokenId: world.token,
				data: Bytes::from_static(b"payload"),
			}
			.abi_encode(),
		];

		call_reverted_with(
			&world.holder,
			world.target,
			world.transfer_from(to_address),
			ERR_PLEDGED,
		);
		call_reverted_with(
			&world.alice,
			world.target,
			world.transfer_from(to_address),
			"caller does not hold this token",
		);
		call_reverted_with(
			&world.pledgee,
			world.target,
			world.transfer_from(to_address),
			ERR_PLEDGEE_TRANSFER,
		);
		for input in safe_transfers {
			call_reverted_with(&world.pledgee, world.target, input, ERR_PLEDGEE_TRANSFER);
		}
		assert_eq!(NftsByOwner::<Test>::get(&world.holder).unwrap(), before);
		assert!(world.locked());
		assert_no_contract_event();

		call_ok(&world.pledgee, world.target, world.seize(to_address));

		let moved = NftsByOwner::<Test>::get(&to).expect("the destination holds the token");
		assert_eq!((moved.instance, moved.pledge), (world.instance, None));
	});
}

#[test]
fn an_expired_pledge_hands_transfers_back_to_the_holder() {
	new_test_ext().execute_with(|| {
		let world = PledgeWorld::new();
		world.pledge_natively();
		MockNow::set(PLEDGE_UNTIL);
		let (to_address, to) = purse(0xCC);
		let to_address: Address = to_address.0.into();

		call_reverted_with(
			&world.pledgee,
			world.target,
			world.transfer_from(to_address),
			"caller does not hold this token",
		);
		call_ok(&world.holder, world.target, world.transfer_from(to_address));

		assert_eq!(NftsByOwner::<Test>::get(&to).unwrap().pledge, None, "the move clears it");
	});
}

/// `seize` charges its reads ahead of its refusals, and the move and the destination's
/// registration only once they pass.
///
/// Three calls by the same caller. A zero destination is refused ahead of every charge. A token
/// pledged to someone else is refused right after the reads. A seize of a token pledged to the
/// caller pays everything. The mock prices reads and the registration only in proof size, so a
/// charge moved ahead of the refusal or dropped from the move fails one of the bounds.
#[test]
fn seize_charges_the_move_only_past_its_refusals() {
	new_test_ext().execute_with(|| {
		MockNow::set(PLEDGE_NOW);
		let alice = id_to_account(1);
		let collection = setup_collection(&alice);
		let item = setup_item(&alice, collection);
		let target = collection_address(collection);
		let (_, mine_holder, mine) = mint_to_funded_purse(&alice, collection, item, 0xBB);
		let (_, theirs_holder, theirs) = mint_to_funded_purse(&alice, collection, item, 0xCC);
		let (other, _) = purse(0xAA);
		let pledge = |holder: &AccountId32, instance, pledgee: AccountId32| {
			indiv_pallet_scarcity::Pallet::<Test>::do_pledge_by_holder(
				holder,
				instance,
				pledgee,
				PLEDGE_UNTIL,
			)
			.unwrap()
		};
		pledge(&mine_holder, mine, alice.clone());
		pledge(&theirs_holder, theirs, account_of::<Test>(&other.0.into()));
		let (empty, _) = purse(0xDD);
		let seize = |instance: InstanceId, to: Address| {
			IScarcityCollection::seizeCall { tokenId: U256::from(instance), to }.abi_encode()
		};
		let weigh = |input: Vec<u8>, reverts: bool| {
			let result = call_full(&alice, target, input);
			assert_eq!(result.result.expect("call executes").did_revert(), reverts);
			result.weight_consumed
		};

		let uncharged = weigh(seize(mine, Address::ZERO), true);
		let refused = weigh(seize(theirs, empty.0.into()), true);
		let moved = weigh(seize(mine, empty.0.into()), false);

		let reads = 4 * PROOF_SIZE_PER_READ;
		let seize_weight = <() as indiv_pallet_scarcity::weights::WeightInfo>::seize();
		let registration = <MapPurseKey<Test> as indiv_pallet_scarcity::OnPurseOccupied<
			AccountId32,
		>>::on_purse_occupied_weight();
		assert!(registration.proof_size() > 0, "the mock must price the registration");
		assert!(
			refused.proof_size() >= uncharged.proof_size() + reads,
			"the reads come ahead of the refusal: refused {refused:?}, uncharged {uncharged:?}"
		);
		assert!(
			refused.proof_size() < uncharged.proof_size() + reads + registration.proof_size(),
			"a refused seize pays neither the move nor the registration: refused {refused:?}"
		);
		assert!(
			moved.proof_size() >=
				refused.proof_size() + seize_weight.proof_size() + registration.proof_size(),
			"a seize pays the move and the registration: moved {moved:?}, refused {refused:?}"
		);
	});
}

/// How a pledgee ends a pledge.
enum PledgeEnd {
	Seize,
	Release,
}

/// A pledge to the address of an unmapped account stores the fallback account. The owner then
/// maps its account and resolves to the original account. That account still acts as the
/// pledgee, because both accounts have the same address.
#[test]
fn a_pledgee_that_maps_its_account_after_the_pledge_keeps_it() {
	for end in [PledgeEnd::Seize, PledgeEnd::Release] {
		new_test_ext().execute_with(|| {
			let world = PledgeWorld::new();
			let late = id_to_account(7);
			let late_address = address_of::<Test>(&late);
			call_ok(
				&world.holder,
				world.target,
				IScarcityCollection::pledgeCall {
					tokenId: world.token,
					pledgee: late_address,
					until: PLEDGE_UNTIL,
				}
				.abi_encode(),
			);
			let stored = NftsByOwner::<Test>::get(&world.holder).unwrap().pledge.unwrap();
			assert_ne!(stored.pledgee, late, "the pledge names the fallback account");

			map_account(&late);
			assert_eq!(world.pledge_of(), (late_address, PLEDGE_UNTIL));
			let (to_address, to) = purse(0xCC);
			let to_address: Address = to_address.0.into();
			call_reverted_with(
				&late,
				world.target,
				world.transfer_from(to_address),
				ERR_PLEDGEE_TRANSFER,
			);
			match end {
				PledgeEnd::Seize => {
					call_ok(&late, world.target, world.seize(to_address));
					assert_eq!(NftsByOwner::<Test>::get(&to).unwrap().instance, world.instance);
				},
				PledgeEnd::Release => {
					call_ok(
						&late,
						world.target,
						IScarcityCollection::releaseCall { tokenId: world.token }.abi_encode(),
					);
					assert_eq!(NftsByOwner::<Test>::get(&world.holder).unwrap().pledge, None);
				},
			}
		});
	}
}

/// A holder cannot pledge to its own address through the precompile. A native pledge to the
/// fallback account of that address passes the pallet's check, and the holder still cannot seize
/// or release it through the precompile.
#[test]
fn a_holder_cannot_act_as_the_pledgee_of_its_own_address() {
	for end in [PledgeEnd::Seize, PledgeEnd::Release] {
		new_test_ext().execute_with(|| {
			let world = PledgeWorld::new();
			let holder = id_to_account(7);
			map_account(&holder);
			let item = setup_item(&world.alice, world.collection);
			let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
				world.alice.clone(),
				world.collection,
				item,
				holder.clone(),
				alloc::vec![],
			)
			.unwrap();
			let fallback = <Test as pallet_revive::Config>::AddressMapper::to_fallback_account_id(
				&H160(address_of::<Test>(&holder).into_array()),
			);
			assert_ne!(fallback, holder);
			let token = U256::from(instance);
			call_reverted_with(
				&holder,
				world.target,
				IScarcityCollection::pledgeCall {
					tokenId: token,
					pledgee: address_of::<Test>(&holder),
					until: PLEDGE_UNTIL,
				}
				.abi_encode(),
				"token cannot be pledged to its holder",
			);
			let nft = NftsByOwner::<Test>::take(&holder).unwrap();
			let origin = RuntimeOrigin::from(indiv_pallet_scarcity::Origin::<Test>::Nft {
				owner: holder.clone(),
				nft,
			});
			assert_ok!(Scarcity::pledge(origin, fallback, PLEDGE_UNTIL));
			let data = call_ok(
				&world.alice,
				world.target,
				IScarcityCollection::pledgeOfCall { tokenId: token }.abi_encode(),
			);
			let pledge = IScarcityCollection::pledgeOfCall::abi_decode_returns(&data).unwrap();
			assert_eq!(
				(pledge.pledgee, pledge.until),
				(address_of::<Test>(&holder), PLEDGE_UNTIL),
				"pledgeOf reports the holder's own address"
			);
			let (to_address, _) = purse(0xCC);
			let input = match end {
				PledgeEnd::Seize =>
					IScarcityCollection::seizeCall { tokenId: token, to: to_address.0.into() }
						.abi_encode(),
				PledgeEnd::Release =>
					IScarcityCollection::releaseCall { tokenId: token }.abi_encode(),
			};

			call_reverted_with(&holder, world.target, input, ERR_NOT_PLEDGEE);

			assert!(NftsByOwner::<Test>::get(&holder).unwrap().pledge.is_some());
		});
	}
}

/// `forceTransfer` announces `Unlocked` when it clears a pledge with effect, and only then.
#[test]
fn force_transfer_unlocks_a_token_whose_pledge_has_effect() {
	for (now, unlocks) in [(PLEDGE_NOW, true), (PLEDGE_UNTIL, false)] {
		new_test_ext().execute_with(|| {
			let world = PledgeWorld::new();
			world.pledge_natively();
			MockNow::set(now);
			let (to, _) = purse(0xCC);
			let to: Address = to.0.into();

			call_ok(
				&world.alice,
				world.target,
				IScarcityCollection::forceTransferCall { tokenId: world.token, to }.abi_encode(),
			);

			assert_contract_event(
				world.target,
				IScarcityCollection::Transfer {
					from: world.holder_address,
					to,
					tokenId: world.token,
				},
			);
			if unlocks {
				assert_contract_event(
					world.target,
					IScarcityCollection::Unlocked { tokenId: world.token },
				);
			}
			assert_eq!(contract_event_count(), 1 + usize::from(unlocks));
			assert!(!world.locked());
		});
	}
}

/// Frame-flag guards, driven through `pallet_revive::precompiles::run`, which executes a
/// precompile inside a frame with controlled read-only and delegate-call flags.
///
/// `pallet-revive` exports that harness only under `runtime-benchmarks`, and enabling the
/// feature unconditionally would grow the benchmark-only methods of the FRAME traits without
/// enabling the feature on the pallets that implement them, breaking any workspace-wide
/// build. The gate keeps it to feature-enabled runs, which is where CI exercises it.
#[cfg(feature = "runtime-benchmarks")]
mod guards {
	use super::*;
	use pallet_revive::precompiles::run::{
		precompile as run_precompile, CallSetup, VmBinaryModule,
	};
	use IScarcityCollection::IScarcityCollectionCalls;
	use IScarcityFactory::IScarcityFactoryCalls;

	fn collection_owner_call() -> IScarcityCollectionCalls {
		IScarcityCollectionCalls::collectionOwner(IScarcityCollection::collectionOwnerCall {})
	}

	/// Every selector, with arguments that need not resolve: both frame guards run ahead of the
	/// collection lookup, so a denial does not depend on the call describing anything live.
	fn every_call() -> Vec<IScarcityCollectionCalls> {
		let (held, _) = purse(0xDD);
		let (empty, _) = purse(0xEE);
		all_collection_calls(U256::from(1u64), 0, held.0.into(), empty.0.into())
	}

	fn assert_denied_with(result: Result<Vec<u8>, Error>, expected: pallet_revive::Error<Test>) {
		let expected: DispatchError = expected.into();
		match result {
			Err(Error::Error(e)) => assert_eq!(e.error, expected),
			other => panic!("expected {expected:?}, got {other:?}"),
		}
	}

	/// Whether a result is the frame-guard denial rather than any other outcome.
	fn is_denied_with(
		result: &Result<Vec<u8>, Error>,
		expected: pallet_revive::Error<Test>,
	) -> bool {
		let expected: DispatchError = expected.into();
		matches!(result, Err(Error::Error(e)) if e.error == expected)
	}

	/// The revert message `Error::try_to_revert` produces for a delegate call.
	const DELEGATE_DENIED_REVERT: &str = "illegal to call this pre-compile via delegate call";

	/// Whether a result is the delegate-call revert rather than any other outcome.
	fn is_delegate_denied(result: &Result<Vec<u8>, Error>) -> bool {
		matches!(result, Err(Error::Revert(r)) if r.reason == DELEGATE_DENIED_REVERT)
	}

	#[test]
	fn delegate_call_is_denied() {
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);

			let mut setup = CallSetup::<Test>::new(VmBinaryModule::dummy());
			setup.set_delegate_call(true);
			let (mut ext, _) = setup.ext();

			// Reads and mutations alike, over the whole interface: a delegate call executes with
			// the delegator's address, so the collection id in the address is not the callee's and
			// no selector may be served. The rejection reverts rather than traps, so a mistaken
			// caller keeps its forwarded gas.
			for call in every_call() {
				let result = run_precompile::<ScarcityCollection<Test, COLLECTION_PREFIX>, _>(
					&mut ext,
					&collection_address(collection).0,
					&call,
				);
				assert!(
					is_delegate_denied(&result),
					"selector {:02x?} was served in a delegate call: {result:?}",
					call.selector()
				);
			}

			let factory = run_precompile::<ScarcityFactory<Test, FACTORY_INDEX>, _>(
				&mut ext,
				&factory_address().0,
				&IScarcityFactoryCalls::createCollection(IScarcityFactory::createCollectionCall {}),
			);
			assert!(is_delegate_denied(&factory), "factory served a delegate call: {factory:?}");
		});
	}

	/// Every mutating selector must be refused in a read-only frame, and no read may be.
	///
	/// Driven over the whole interface rather than a sample, because `is_mutating` is the only
	/// thing standing between a `STATICCALL` and a pallet write: the precompile calls
	/// `Scarcity::<T>::do_*` directly, so `pallet-revive` never sees the writes and cannot refuse
	/// them itself. A single arm classified as a read would fail open silently, which one sampled
	/// selector would not catch.
	#[test]
	fn read_only_frame_denies_every_mutation_and_serves_every_read() {
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);

			let mut setup = CallSetup::<Test>::new(VmBinaryModule::dummy());
			setup.set_read_only(true);
			let (mut ext, _) = setup.ext();

			let mut mutating = 0;
			for call in every_call() {
				let result = run_precompile::<ScarcityCollection<Test, COLLECTION_PREFIX>, _>(
					&mut ext,
					&collection_address(collection).0,
					&call,
				);
				let denied =
					is_denied_with(&result, pallet_revive::Error::<Test>::StateChangeDenied);
				let selector = call.selector();
				if crate::collection::is_mutating(&call) {
					mutating += 1;
					assert!(denied, "selector {selector:02x?} mutates but was served: {result:?}");
				} else {
					// A read may still revert on these arguments; what it must not do is trip the
					// state-change guard.
					assert!(
						!denied,
						"selector {selector:02x?} reads but was refused as a mutation"
					);
				}
			}
			// A tripwire, not a safety net: `all_collection_calls` already pins that every selector
			// is driven, and a new mutator classified as a read leaves this count untouched. That
			// one is caught by review or not at all.
			assert_eq!(mutating, 23, "mutating arm count changed; update this test deliberately");

			let factory = run_precompile::<ScarcityFactory<Test, FACTORY_INDEX>, _>(
				&mut ext,
				&factory_address().0,
				&IScarcityFactoryCalls::createCollection(IScarcityFactory::createCollectionCall {}),
			);
			assert_denied_with(factory, pallet_revive::Error::<Test>::StateChangeDenied);

			// Views keep answering inside a STATICCALL frame, with a real value.
			let read = run_precompile::<ScarcityCollection<Test, COLLECTION_PREFIX>, _>(
				&mut ext,
				&collection_address(collection).0,
				&collection_owner_call(),
			)
			.expect("reads must succeed in a read-only frame");
			let owner =
				IScarcityCollection::collectionOwnerCall::abi_decode_returns(&read).unwrap();
			assert_eq!(owner, address_of::<Test>(&alice));
		});
	}
}

/// End-to-end tests that drive the precompile from a real compiled EVM contract, checking that the
/// call, delegate-call and value paths behave as a Solidity caller observes them, not only as the
/// precompile's `call` returns. Unlike the `guards` module these run in the default test suite;
/// each contract is compiled on demand by the `indiv-precompile-fixtures` crate, which panics if
/// `solc` or `resolc` is missing, so a passing run always exercised real bytecode.
mod evm_fixture {
	use super::*;
	use indiv_pallet_scarcity::OnPurseOccupied;
	use indiv_precompile_fixtures::{fixture_code, resolc_code};
	use indiv_precompile_support::test_helpers::alloy_address;
	use pallet_revive::{precompiles::alloy::primitives::U256, Code};

	alloy::sol! {
		interface IScarcityCaller {
			function readOwner(address collection) external view returns (address owner);
			function delegateReadOwner(address collection)
				external
				returns (bool ok, bytes returnData);
			function valueReadOwner(address collection)
				external
				payable
				returns (bool ok, bytes returnData);
		}

		interface ICollectionManager {
			function bootstrap(address factory, uint16 prefix) external returns (uint32 collection);
			function mintTo(address to) external returns (uint256 tokenId);
		}

		interface IERC721Reader {
			function ownerIfErc721(address collection, uint256 tokenId)
				external
				view
				returns (address owner);
			function ownerAndBalance(address collection, uint256 tokenId)
				external
				view
				returns (address owner, uint256 ownerBalance);
			function collectionName(address collection) external view returns (string memory name);
		}

		interface ICollectionOwnerLogic {
			function bootstrap(address factory, uint16 prefix) external returns (uint32 collection);
		}

		interface IInterfaceIds {
			function erc165InterfaceId() external pure returns (bytes4);
			function erc721InterfaceId() external pure returns (bytes4);
			function erc721MetadataInterfaceId() external pure returns (bytes4);
		}
	}

	/// Assert a low-level sub-call captured a revert rather than a trap: it failed, and its
	/// returndata decodes as `Error(string)` whose reason contains `expected`. A trap returns
	/// empty returndata, so decoding the reason distinguishes a revert from a trap.
	fn assert_captured_revert(ok: bool, return_data: &[u8], expected: &str) {
		assert!(!ok, "sub-call must fail");
		let revert = Revert::abi_decode(return_data).expect("revert decodes as Error(string)");
		assert!(revert.reason.contains(expected), "unexpected revert reason: {:?}", revert.reason);
	}

	fn deploy(owner: &AccountId32, code: Vec<u8>) -> H160 {
		deploy_with_args(owner, code, Vec::new())
	}

	fn deploy_with_args(owner: &AccountId32, mut code: Vec<u8>, args: Vec<u8>) -> H160 {
		// An EVM constructor reads its arguments appended to the init code. A PolkaVM blob, which
		// starts with its magic bytes, would no longer parse with them appended, and its
		// constructor reads them from the call data instead.
		let data = if code.starts_with(b"PVM\0") {
			args
		} else {
			code.extend_from_slice(&args);
			Vec::new()
		};
		pallet_revive::Pallet::<Test>::bare_instantiate(
			RuntimeOrigin::signed(owner.clone()),
			0u32.into(),
			TransactionLimits::WeightAndDeposit {
				weight_limit: Weight::MAX,
				deposit_limit: 1u64 << 50,
			},
			Code::Upload(code),
			data,
			// A fixed salt derives the address from the code, so deploying two different contracts
			// in one test yields two different addresses.
			Some([0u8; 32]),
			&ExecConfig::new_substrate_tx(),
		)
		.result
		.expect("contract instantiates")
		.addr
	}

	fn assert_reads_collection_owner(code: Vec<u8>) {
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let contract = deploy(&alice, code);

			let data = call_ok(
				&alice,
				contract,
				IScarcityCaller::readOwnerCall {
					collection: alloy_address(collection_address(collection)),
				}
				.abi_encode(),
			);
			let owner = IScarcityCaller::readOwnerCall::abi_decode_returns(&data).unwrap();
			assert_eq!(owner, address_of::<Test>(&alice));
		});
	}

	#[test]
	fn evm_contract_call_reads_collection_owner() {
		assert_reads_collection_owner(fixture_code("ScarcityCaller"));
	}

	#[test]
	fn polkavm_contract_call_reads_collection_owner() {
		assert_reads_collection_owner(resolc_code("ScarcityCaller"));
	}

	#[test]
	fn contract_delegate_call_is_reverted_not_trapped() {
		let code = fixture_code("ScarcityCaller");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let contract = deploy(&alice, code);

			// The outer call to the contract succeeds; the contract captures the delegate-call
			// failure and returns it, so we can inspect what the precompile handed back.
			let data = call_ok(
				&alice,
				contract,
				IScarcityCaller::delegateReadOwnerCall {
					collection: alloy_address(collection_address(collection)),
				}
				.abi_encode(),
			);
			let returned =
				IScarcityCaller::delegateReadOwnerCall::abi_decode_returns(&data).unwrap();

			assert_captured_revert(returned.ok, &returned.returnData, "delegate call");
		});
	}

	#[test]
	fn contract_value_call_is_reverted() {
		let code = fixture_code("ScarcityCaller");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let contract = deploy(&alice, code);

			// Send native value to the payable wrapper, which forwards it to the precompile; the
			// precompile is non-payable, so the forwarded sub-call reverts and is captured here.
			let result = pallet_revive::Pallet::<Test>::bare_call(
				RuntimeOrigin::signed(alice.clone()),
				contract,
				1u32.into(),
				TransactionLimits::WeightAndDeposit {
					weight_limit: Weight::MAX,
					deposit_limit: u64::MAX,
				},
				IScarcityCaller::valueReadOwnerCall {
					collection: alloy_address(collection_address(collection)),
				}
				.abi_encode(),
				&ExecConfig::new_substrate_tx(),
			)
			.result
			.expect("value call executes");
			assert!(!result.did_revert(), "outer call captures the sub-call failure");
			let returned =
				IScarcityCaller::valueReadOwnerCall::abi_decode_returns(&result.data).unwrap();

			assert_captured_revert(returned.ok, &returned.returnData, "does not accept value");
		});
	}

	#[test]
	fn contract_owns_and_gates_its_collection() {
		let code = fixture_code("CollectionManager");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			map_account(&alice);
			let manager = deploy(&alice, code);
			// The contract, not the caller, pays the collection and instance deposits it incurs.
			Balances::make_free_balance_be(
				&account_of::<Test>(&alloy_address(manager)),
				u64::MAX / 2,
			);

			// The contract creates a collection through the factory and defines an item.
			let bootstrapped = call_ok(
				&alice,
				manager,
				ICollectionManager::bootstrapCall {
					factory: alloy_address(factory_address()),
					prefix: COLLECTION_PREFIX,
				}
				.abi_encode(),
			);
			let collection =
				ICollectionManager::bootstrapCall::abi_decode_returns(&bootstrapped).unwrap();

			// The collection owner is the contract, not the account that drove it.
			let owner_data = call_ok(
				&alice,
				collection_address(collection),
				IScarcityCollection::collectionOwnerCall {}.abi_encode(),
			);
			let owner =
				IScarcityCollection::collectionOwnerCall::abi_decode_returns(&owner_data).unwrap();
			assert_eq!(owner, alloy_address(manager));

			// The contract mints, gated by its own access control, and the holder key owns it.
			let holder = H160::repeat_byte(0x42);
			let minted = call_ok(
				&alice,
				manager,
				ICollectionManager::mintToCall { to: alloy_address(holder) }.abi_encode(),
			);
			let token = ICollectionManager::mintToCall::abi_decode_returns(&minted).unwrap();
			let owner_of = call_ok(
				&alice,
				collection_address(collection),
				IScarcityCollection::ownerOfCall { tokenId: token }.abi_encode(),
			);
			let token_owner =
				IScarcityCollection::ownerOfCall::abi_decode_returns(&owner_of).unwrap();
			assert_eq!(token_owner, alloy_address(holder));
		});
	}

	#[test]
	fn contract_reads_erc721_after_interface_detection() {
		let code = fixture_code("ERC721Reader");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			assert_ok!(Scarcity::set_collection_metadata(
				RuntimeOrigin::signed(alice.clone()),
				collection,
				key(NAME_KEY),
				Some(value(b"Ducks"))
			));
			let item = setup_item(&alice, collection);
			let (holder_address, holder) = purse(0xCC);
			let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
				alice.clone(),
				collection,
				item,
				holder,
				alloc::vec![],
			)
			.unwrap();
			let reader = deploy(&alice, code);
			let target = alloy_address(collection_address(collection));

			// The reader confirms ERC-721 through ERC-165, then returns the token's owner.
			let owner_data = call_ok(
				&alice,
				reader,
				IERC721Reader::ownerIfErc721Call {
					collection: target,
					tokenId: U256::from(instance),
				}
				.abi_encode(),
			);
			let owner = IERC721Reader::ownerIfErc721Call::abi_decode_returns(&owner_data).unwrap();
			assert_eq!(owner, alloy_address(holder_address));

			// The reader decodes the collection's `string` name.
			let name_data = call_ok(
				&alice,
				reader,
				IERC721Reader::collectionNameCall { collection: target }.abi_encode(),
			);
			let name = IERC721Reader::collectionNameCall::abi_decode_returns(&name_data).unwrap();
			assert_eq!(name, "Ducks");
		});
	}

	#[test]
	fn native_transfer_keeps_owner_and_balance_consistent() {
		let code = fixture_code("ERC721Reader");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			// Minting registers the destination key with the address mapper, so ownerOf and
			// balanceOf agree about it.
			let holder = id_to_account(9);
			let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
				alice.clone(),
				collection,
				item,
				holder.clone(),
				alloc::vec![],
			)
			.unwrap();
			let token = U256::from(instance);
			let reader = deploy(&alice, code);
			let target = alloy_address(collection_address(collection));

			let data = call_ok(
				&alice,
				reader,
				IERC721Reader::ownerAndBalanceCall { collection: target, tokenId: token }
					.abi_encode(),
			);
			let consistent = IERC721Reader::ownerAndBalanceCall::abi_decode_returns(&data).unwrap();
			assert_eq!(consistent.owner, address_of::<Test>(&holder));
			assert_eq!(consistent.ownerBalance, U256::ONE);

			// A native force transfer registers its destination through the `OnPurseOccupied` hook,
			// so ownerOf and balanceOf agree about the new holder.
			let stranger = id_to_account(2);
			assert_ok!(Scarcity::force_transfer(
				RuntimeOrigin::signed(alice.clone()),
				instance,
				stranger.clone()
			));

			let data = call_ok(
				&alice,
				reader,
				IERC721Reader::ownerAndBalanceCall { collection: target, tokenId: token }
					.abi_encode(),
			);
			let after_transfer =
				IERC721Reader::ownerAndBalanceCall::abi_decode_returns(&data).unwrap();
			assert_eq!(after_transfer.owner, address_of::<Test>(&stranger));
			assert_eq!(after_transfer.ownerBalance, U256::ONE);
		});
	}

	#[test]
	fn native_transfer_emits_no_erc721_transfer_log() {
		let code = fixture_code("ERC721Reader");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			let holder = id_to_account(9);
			let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
				alice.clone(),
				collection,
				item,
				holder.clone(),
				alloc::vec![],
			)
			.unwrap();
			let reader = deploy(&alice, code);
			let target = alloy_address(collection_address(collection));
			let stranger = id_to_account(2);

			System::reset_events();
			assert_ok!(Scarcity::force_transfer(
				RuntimeOrigin::signed(alice.clone()),
				instance,
				stranger.clone()
			));

			System::assert_has_event(RuntimeEvent::Scarcity(
				indiv_pallet_scarcity::Event::ForceTransferred {
					instance,
					collection,
					from: holder,
					to: stranger.clone(),
				},
			));
			let emitted_evm_log = System::events().iter().any(|record| {
				matches!(
					record.event,
					RuntimeEvent::Revive(pallet_revive::Event::ContractEmitted { .. })
				)
			});
			assert!(
				!emitted_evm_log,
				"native force transfer must not emit an ERC-721 Transfer log"
			);

			// The EVM still sees the new owner even though no log was emitted.
			let data = call_ok(
				&alice,
				reader,
				IERC721Reader::ownerAndBalanceCall {
					collection: target,
					tokenId: U256::from(instance),
				}
				.abi_encode(),
			);
			let observed = IERC721Reader::ownerAndBalanceCall::abi_decode_returns(&data).unwrap();
			assert_eq!(observed.owner, address_of::<Test>(&stranger));
		});
	}

	#[test]
	fn native_burn_emits_no_erc721_transfer_log() {
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			let holder = id_to_account(9);
			let instance = indiv_pallet_scarcity::Pallet::<Test>::do_mint(
				alice.clone(),
				collection,
				item,
				holder,
				alloc::vec![],
			)
			.unwrap();

			System::reset_events();
			assert_ok!(Scarcity::force_burn(RuntimeOrigin::signed(alice.clone()), instance));

			assert!(Instances::<Test>::get(instance).is_none());
			let emitted_evm_log = System::events().iter().any(|record| {
				matches!(
					record.event,
					RuntimeEvent::Revive(pallet_revive::Event::ContractEmitted { .. })
				)
			});
			assert!(!emitted_evm_log, "native force burn must not emit an ERC-721 Transfer log");
		});
	}

	#[test]
	fn proxied_contract_owns_its_collection() {
		let logic_code = fixture_code("CollectionOwnerLogic");
		let proxy_code = fixture_code("OwnerProxy");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			map_account(&alice);
			// Deploy the implementation, then an OpenZeppelin-based proxy that delegate-calls it.
			let logic = deploy(&alice, logic_code);
			let proxy =
				deploy_with_args(&alice, proxy_code, alloy_address(logic).into_word().0.to_vec());
			// The proxy, not the caller, pays the collection and item deposits it incurs.
			Balances::make_free_balance_be(
				&account_of::<Test>(&alloy_address(proxy)),
				u64::MAX / 2,
			);

			// Bootstrap runs the logic under the proxy's address, so the factory sees the proxy as
			// caller and the owner-only defineItem the logic makes is allowed.
			let data = call_ok(
				&alice,
				proxy,
				ICollectionOwnerLogic::bootstrapCall {
					factory: alloy_address(factory_address()),
					prefix: COLLECTION_PREFIX,
				}
				.abi_encode(),
			);
			let collection =
				ICollectionOwnerLogic::bootstrapCall::abi_decode_returns(&data).unwrap();

			// The precompile reports the proxy address, not the account that drove it, as the
			// owner.
			let owner_data = call_ok(
				&alice,
				collection_address(collection),
				IScarcityCollection::collectionOwnerCall {}.abi_encode(),
			);
			let owner =
				IScarcityCollection::collectionOwnerCall::abi_decode_returns(&owner_data).unwrap();
			assert_eq!(owner, alloy_address(proxy));
		});
	}

	#[test]
	fn interface_ids_match_openzeppelin() {
		let code = fixture_code("InterfaceIds");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			map_account(&alice);
			let probe = deploy(&alice, code);

			// Each id is what the compiler derives from the OpenZeppelin standard interface, so the
			// crate's constants must match it.
			let erc165 =
				call_ok(&alice, probe, IInterfaceIds::erc165InterfaceIdCall {}.abi_encode());
			assert_eq!(
				IInterfaceIds::erc165InterfaceIdCall::abi_decode_returns(&erc165).unwrap().0,
				ERC165_INTERFACE_ID
			);

			let erc721 =
				call_ok(&alice, probe, IInterfaceIds::erc721InterfaceIdCall {}.abi_encode());
			assert_eq!(
				IInterfaceIds::erc721InterfaceIdCall::abi_decode_returns(&erc721).unwrap().0,
				ERC721_INTERFACE_ID
			);

			let metadata = call_ok(
				&alice,
				probe,
				IInterfaceIds::erc721MetadataInterfaceIdCall {}.abi_encode(),
			);
			assert_eq!(
				IInterfaceIds::erc721MetadataInterfaceIdCall::abi_decode_returns(&metadata)
					.unwrap()
					.0,
				ERC721_METADATA_INTERFACE_ID
			);
		});
	}

	alloy::sol! {
		interface IPledgeGame {
			function join(uint256 tokenId) external;
			function settle(uint256 winningToken) external;
			function claimPrize(uint256 tokenId, address to) external;
			function stakerOf(uint256 tokenId) external view returns (address staker);
			function stakeCount() external view returns (uint256 count);
			error NotPledgedHere();
			error PledgeTooShort();
			error AlreadyJoined();
			error Settled();
			error NotOperator();
			error PastDeadline();
			error StakeMoved();
			error NotWinner();
		}

		interface ITokenVault {
			function release(address collection, uint256 tokenId, address to) external;
			function held(address collection) external view returns (uint256 count);
		}

		interface ITerminableVault {
			function terminate(address beneficiary) external;
		}
	}

	/// The pallet clock when a round starts.
	const GAME_NOW: u64 = 1_000;
	/// The Unix second from which a round can no longer settle.
	const GAME_DEADLINE: u64 = 1_500;
	/// When the pledges the players make stop having effect, after the deadline.
	const GAME_PLEDGE_UNTIL: u64 = 2_000;

	fn pledge_game_codes() -> [(&'static str, Vec<u8>); 2] {
		[("solc", fixture_code("PledgeGame")), ("resolc", resolc_code("PledgeGame"))]
	}

	/// A player: an eth-derived purse holding one token of the round's collection.
	struct Player {
		address: H160,
		account: AccountId32,
		token: U256,
	}

	/// A `PledgeGame` deployed by `alice` over a collection she owns, with two players.
	struct Game {
		alice: AccountId32,
		game: H160,
		game_account: AccountId32,
		target: H160,
		players: [Player; 2],
	}

	impl Game {
		fn new(code: Vec<u8>) -> Self {
			MockNow::set(GAME_NOW);
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			let mut args = alloy_address(collection_address(collection)).into_word().0.to_vec();
			args.extend_from_slice(&U256::from(GAME_DEADLINE).to_be_bytes::<32>());
			let game = deploy_with_args(&alice, code, args);
			let players = [0xB1u8, 0xB2].map(|byte| {
				let (address, account, instance) =
					mint_to_funded_purse(&alice, collection, item, byte);
				Player { address, account, token: U256::from(instance) }
			});
			let game_account = account_of::<Test>(&alloy_address(game));
			Self { alice, game, game_account, target: collection_address(collection), players }
		}

		/// Pledge `player`'s token natively, as `AsScarcity` dispatches it: the record leaves the
		/// purse before the call and the call writes it back.
		fn pledge_natively(&self, player: &Player, pledgee: AccountId32, until: u64) {
			let nft = NftsByOwner::<Test>::take(&player.account).unwrap();
			let origin = RuntimeOrigin::from(indiv_pallet_scarcity::Origin::<Test>::Nft {
				owner: player.account.clone(),
				nft,
			});
			assert_ok!(Scarcity::pledge(origin, pledgee, until));
		}

		fn pledge_to_game(&self, player: &Player) {
			self.pledge_natively(player, self.game_account.clone(), GAME_PLEDGE_UNTIL);
		}

		fn join(&self, caller: &AccountId32, token: U256) -> pallet_revive::ExecReturnValue {
			call_precompile(
				caller,
				self.game,
				IPledgeGame::joinCall { tokenId: token }.abi_encode(),
			)
		}

		fn settle(&self, caller: &AccountId32, winner: U256) -> pallet_revive::ExecReturnValue {
			call_precompile(
				caller,
				self.game,
				IPledgeGame::settleCall { winningToken: winner }.abi_encode(),
			)
		}

		fn claim_prize(
			&self,
			caller: &AccountId32,
			token: U256,
			to: H160,
		) -> pallet_revive::ExecReturnValue {
			call_precompile(
				caller,
				self.game,
				IPledgeGame::claimPrizeCall { tokenId: token, to: alloy_address(to) }.abi_encode(),
			)
		}

		fn staker_of(&self, token: U256) -> Address {
			let data = call_ok(
				&self.alice,
				self.game,
				IPledgeGame::stakerOfCall { tokenId: token }.abi_encode(),
			);
			IPledgeGame::stakerOfCall::abi_decode_returns(&data).unwrap()
		}
	}

	/// Assert `output` reverted with the custom error whose selector is `selector`.
	fn assert_custom_error(output: &pallet_revive::ExecReturnValue, selector: [u8; 4], case: &str) {
		assert!(output.did_revert(), "{case}: expected a revert, got {output:?}");
		assert_eq!(output.data.get(..4), Some(&selector[..]), "{case}: wrong revert {output:?}");
	}

	/// Settling releases the winner's stake and seizes the loser's into the game contract, and
	/// only the winner moves it out.
	#[test]
	fn a_round_settles_into_the_game_contract() {
		for (compiler, code) in pledge_game_codes() {
			new_test_ext().execute_with(|| {
				let game = Game::new(code);
				let [winner, loser] = &game.players;
				for player in &game.players {
					game.pledge_to_game(player);
					assert!(!game.join(&game.alice, player.token).did_revert(), "{compiler}");
				}

				assert_custom_error(
					&game.settle(&winner.account, winner.token),
					IPledgeGame::NotOperator::SELECTOR,
					compiler,
				);
				let settled = game.settle(&game.alice, winner.token);
				assert!(!settled.did_revert(), "{compiler}: {settled:?}");
				assert_custom_error(
					&game.settle(&game.alice, winner.token),
					IPledgeGame::Settled::SELECTOR,
					compiler,
				);

				let loser_instance = u64::try_from(loser.token).unwrap();
				let (holder, moved, holding) =
					Scarcity::holding_of(loser_instance).expect("the loser's stake is live");
				assert_eq!(holder, game.game_account, "{compiler}");
				assert_eq!(holding, indiv_pallet_scarcity::Holding::Contract, "{compiler}");
				assert_eq!(moved.pledge, None, "{compiler}");
				assert!(NftsByOwner::<Test>::get(&loser.account).is_none(), "{compiler}");
				let kept = NftsByOwner::<Test>::get(&winner.account).expect("the winner keeps");
				assert_eq!(kept.pledge, None, "{compiler}: the winner's stake is released");

				let (prize_address, prize) = purse(0xC1);
				assert_custom_error(
					&game.claim_prize(&loser.account, loser.token, prize_address),
					IPledgeGame::NotWinner::SELECTOR,
					compiler,
				);
				let claimed = game.claim_prize(&winner.account, loser.token, prize_address);
				assert!(!claimed.did_revert(), "{compiler}: {claimed:?}");
				let prize_nft = NftsByOwner::<Test>::get(&prize).expect("the prize key holds it");
				assert_eq!(U256::from(prize_nft.instance), loser.token, "{compiler}");
			});
		}
	}

	/// From the deadline on, settling fails although every pledge still has effect. A later pledge
	/// could belong to a new holder, so the round acts only on the pledges `join` counted.
	#[test]
	fn a_round_does_not_settle_from_its_deadline_on() {
		for (compiler, code) in pledge_game_codes() {
			new_test_ext().execute_with(|| {
				let game = Game::new(code);
				let [winner, loser] = &game.players;
				for player in &game.players {
					game.pledge_to_game(player);
					assert!(!game.join(&game.alice, player.token).did_revert(), "{compiler}");
				}
				MockNow::set(GAME_DEADLINE);

				assert_custom_error(
					&game.settle(&game.alice, winner.token),
					IPledgeGame::PastDeadline::SELECTOR,
					compiler,
				);
				let kept = NftsByOwner::<Test>::get(&loser.account).expect("the loser keeps");
				assert_eq!(U256::from(kept.instance), loser.token, "{compiler}");
				assert!(
					Scarcity::live_pledge(&kept, MockNow::get()).is_some(),
					"{compiler}: the pledge still has effect"
				);
			});
		}
	}

	/// A `forceTransfer` moves a stake to a new holder, who pledges it to the round again. `settle`
	/// reverts with `StakeMoved`, whether the stake wins or loses, because the stake no longer has
	/// the holder `join` credited.
	#[test]
	fn a_round_does_not_settle_a_stake_that_a_force_move_moved_to_a_new_holder() {
		for (compiler, code) in pledge_game_codes() {
			for moved in [0, 1] {
				new_test_ext().execute_with(|| {
					let game = Game::new(code.clone());
					let winner = &game.players[0];
					let stake = game.players[moved].token;
					for player in &game.players {
						game.pledge_to_game(player);
						assert!(!game.join(&game.alice, player.token).did_revert(), "{compiler}");
					}
					let (address, account) = purse(0xC3);
					call_ok(
						&game.alice,
						game.target,
						IScarcityCollection::forceTransferCall {
							tokenId: stake,
							to: alloy_address(address),
						}
						.abi_encode(),
					);
					let new_holder = Player { address, account, token: stake };
					game.pledge_to_game(&new_holder);

					let case = alloc::format!("{compiler}: stake {moved} moved");
					assert_custom_error(
						&game.settle(&game.alice, winner.token),
						IPledgeGame::StakeMoved::SELECTOR,
						&case,
					);
					let kept = NftsByOwner::<Test>::get(&new_holder.account)
						.expect("the new holder keeps the stake");
					assert_eq!(U256::from(kept.instance), stake, "{case}");
				});
			}
		}
	}

	/// Anyone may report a pledge, and the stake is credited to the holder whoever reports it.
	#[test]
	fn a_front_run_join_credits_the_holder() {
		for (compiler, code) in pledge_game_codes() {
			new_test_ext().execute_with(|| {
				let game = Game::new(code);
				let [staker, intruder] = &game.players;
				game.pledge_to_game(staker);

				assert!(!game.join(&intruder.account, staker.token).did_revert(), "{compiler}");

				assert_eq!(
					game.staker_of(staker.token),
					alloy_address(staker.address),
					"{compiler}"
				);
				assert_custom_error(
					&game.join(&staker.account, staker.token),
					IPledgeGame::AlreadyJoined::SELECTOR,
					compiler,
				);
			});
		}
	}

	/// `join` counts only a pledge that names the round and outlives its deadline.
	#[test]
	fn join_refuses_a_pledge_that_does_not_bind_the_token_to_the_round() {
		for (compiler, code) in pledge_game_codes() {
			new_test_ext().execute_with(|| {
				let game = Game::new(code);
				let [first, second] = &game.players;

				assert_custom_error(
					&game.join(&game.alice, first.token),
					IPledgeGame::NotPledgedHere::SELECTOR,
					&alloc::format!("{compiler}: an unpledged token"),
				);
				game.pledge_natively(first, game.alice.clone(), GAME_PLEDGE_UNTIL);
				assert_custom_error(
					&game.join(&game.alice, first.token),
					IPledgeGame::NotPledgedHere::SELECTOR,
					&alloc::format!("{compiler}: a token pledged elsewhere"),
				);
				game.pledge_natively(second, game.game_account.clone(), GAME_DEADLINE);
				assert_custom_error(
					&game.join(&game.alice, second.token),
					IPledgeGame::PledgeTooShort::SELECTOR,
					&alloc::format!("{compiler}: a pledge that ends at the deadline"),
				);
			});
		}
	}

	/// A round that is never settled holds nothing: from the deadline on, settling fails and
	/// once the pledges expire each player moves its own stake again.
	#[test]
	fn an_unsettled_round_hands_the_stakes_back_at_expiry() {
		for (compiler, code) in pledge_game_codes() {
			new_test_ext().execute_with(|| {
				let game = Game::new(code);
				let [first, second] = &game.players;
				for player in &game.players {
					game.pledge_to_game(player);
					assert!(!game.join(&game.alice, player.token).did_revert(), "{compiler}");
				}
				MockNow::set(GAME_PLEDGE_UNTIL);

				assert_custom_error(
					&game.settle(&game.alice, first.token),
					IPledgeGame::PastDeadline::SELECTOR,
					compiler,
				);
				assert_eq!(
					NftsByOwner::<Test>::get(&second.account).map(|nft| U256::from(nft.instance)),
					Some(second.token),
					"{compiler}: the stake stays with its holder"
				);

				let (to_address, to) = purse(0xC2);
				call_ok(
					&second.account,
					game.target,
					IScarcityCollection::transferFromCall {
						from: alloy_address(second.address),
						to: alloy_address(to_address),
						tokenId: second.token,
					}
					.abi_encode(),
				);
				assert!(NftsByOwner::<Test>::contains_key(&to), "{compiler}");
			});
		}
	}

	/// The account of a deployed contract, which holds its tokens in `ContractNfts`.
	fn contract_account(contract: H160) -> AccountId32 {
		<Test as pallet_revive::Config>::AddressMapper::to_account_id(&contract)
	}

	fn mint_into(owner: &AccountId32, collection: CollectionId, holder: &AccountId32) -> u64 {
		let item = setup_item(owner, collection);
		indiv_pallet_scarcity::Pallet::<Test>::do_mint(
			owner.clone(),
			collection,
			item,
			holder.clone(),
			alloc::vec![],
		)
		.unwrap()
	}

	fn balance_of(collection: CollectionId, owner: H160) -> U256 {
		let data = call_ok(
			&id_to_account(1),
			collection_address(collection),
			IScarcityCollection::balanceOfCall { owner: alloy_address(owner) }.abi_encode(),
		);
		IScarcityCollection::balanceOfCall::abi_decode_returns(&data).unwrap()
	}

	fn owner_of(collection: CollectionId, token: u64) -> Address {
		let data = call_ok(
			&id_to_account(1),
			collection_address(collection),
			IScarcityCollection::ownerOfCall { tokenId: U256::from(token) }.abi_encode(),
		);
		IScarcityCollection::ownerOfCall::abi_decode_returns(&data).unwrap()
	}

	fn token_of_owner_by_index_input(owner: H160, index: u64) -> Vec<u8> {
		IScarcityCollection::tokenOfOwnerByIndexCall {
			owner: alloy_address(owner),
			index: U256::from(index),
		}
		.abi_encode()
	}

	fn token_of_owner_by_index(collection: CollectionId, owner: H160, index: u64) -> u64 {
		let data = call_ok(
			&id_to_account(1),
			collection_address(collection),
			token_of_owner_by_index_input(owner, index),
		);
		IScarcityCollection::tokenOfOwnerByIndexCall::abi_decode_returns(&data)
			.unwrap()
			.to::<u64>()
	}

	fn assert_vault_holds_and_releases(code: Vec<u8>) {
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let vault = deploy(&alice, code);
			let vault_account = contract_account(vault);
			let tokens = (0..3)
				.map(|_| mint_into(&alice, collection, &vault_account))
				.collect::<Vec<_>>();

			assert_eq!(ContractNfts::<Test>::iter_prefix((&vault_account,)).count(), 3);
			assert_eq!(owner_of(collection, tokens[1]).into_array(), vault.0);
			assert_eq!(balance_of(collection, vault), U256::from(3));
			let target = alloy_address(collection_address(collection));
			let data =
				call_ok(&alice, vault, ITokenVault::heldCall { collection: target }.abi_encode());
			assert_eq!(ITokenVault::heldCall::abi_decode_returns(&data).unwrap(), U256::from(3));

			let (bob_address, bob) = purse(0xB0);
			System::reset_events();
			call_ok(
				&alice,
				vault,
				ITokenVault::releaseCall {
					collection: target,
					tokenId: U256::from(tokens[1]),
					to: alloy_address(bob_address),
				}
				.abi_encode(),
			);

			assert_eq!(NftsByOwner::<Test>::get(&bob).map(|nft| nft.instance), Some(tokens[1]));
			assert_eq!(balance_of(collection, vault), U256::from(2));
			assert_contract_event(
				collection_address(collection),
				IScarcityCollection::Transfer {
					from: alloy_address(vault),
					to: alloy_address(bob_address),
					tokenId: U256::from(tokens[1]),
				},
			);
		});
	}

	#[test]
	fn evm_contract_holds_several_tokens_and_releases_them() {
		assert_vault_holds_and_releases(fixture_code("TokenVault"));
	}

	#[test]
	fn polkavm_contract_holds_several_tokens_and_releases_them() {
		assert_vault_holds_and_releases(resolc_code("TokenVault"));
	}

	/// A token that a contract holds carries no pledge, and the contract cannot pledge it.
	#[test]
	fn a_contract_held_token_reads_unpledged_and_cannot_be_pledged() {
		new_test_ext().execute_with(|| {
			MockNow::set(PLEDGE_NOW);
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let vault = deploy(&alice, fixture_code("TokenVault"));
			let vault_account = contract_account(vault);
			Balances::make_free_balance_be(&vault_account, u64::MAX / 4);
			let token = U256::from(mint_into(&alice, collection, &vault_account));
			let target = collection_address(collection);

			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::pledgeOfCall { tokenId: token }.abi_encode(),
			);
			let answer = IScarcityCollection::pledgeOfCall::abi_decode_returns(&data).unwrap();
			assert_eq!((answer.pledgee, answer.until), (Address::ZERO, 0));
			let data = call_ok(
				&alice,
				target,
				IScarcityCollection::lockedCall { tokenId: token }.abi_encode(),
			);
			assert!(!IScarcityCollection::lockedCall::abi_decode_returns(&data).unwrap());

			call_reverted_with(
				&vault_account,
				target,
				IScarcityCollection::pledgeCall {
					tokenId: token,
					pledgee: alloy_address(purse(0xAA).0),
					until: PLEDGE_UNTIL,
				}
				.abi_encode(),
				ERR_CONTRACT_HOLDING,
			);
		});
	}

	/// A pledgee seizes a pledged token into a contract, which holds it in `ContractNfts`.
	#[test]
	fn the_pledgee_seizes_into_a_contract() {
		new_test_ext().execute_with(|| {
			// Deployed first: the world funds its accounts close to the issuance limit.
			let deployer = id_to_account(1);
			map_account(&deployer);
			let vault = deploy(&deployer, fixture_code("TokenVault"));
			let vault_account = contract_account(vault);
			let world = PledgeWorld::new();
			world.pledge_natively();

			call_ok(&world.pledgee, world.target, world.seize(alloy_address(vault)));

			let (holder, nft, holding) = Scarcity::holding_of(world.instance).expect("live");
			assert_eq!(holder, vault_account);
			assert_eq!(holding, indiv_pallet_scarcity::Holding::Contract);
			assert_eq!(nft.pledge, None);
			assert!(NftsByOwner::<Test>::get(&world.holder).is_none());
			assert_eq!(owner_of(world.collection, world.instance).into_array(), vault.0);
			assert_eq!(balance_of(world.collection, vault), U256::from(1));
			assert_contract_event(
				world.target,
				IScarcityCollection::Transfer {
					from: world.holder_address,
					to: alloy_address(vault),
					tokenId: world.token,
				},
			);
		});
	}

	/// `terminate` in a later transaction leaves a vault's code in place, as on Ethereum since
	/// Cancun. The vault keeps its tokens, still receives more and moves them out.
	fn assert_a_later_terminate_keeps_the_vault(code: Vec<u8>) {
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let target = alloy_address(collection_address(collection));
			let vault = deploy(&alice, code);
			let vault_account = contract_account(vault);
			let held = (0..2)
				.map(|_| mint_into(&alice, collection, &vault_account))
				.collect::<Vec<_>>();

			call_ok(
				&alice,
				vault,
				ITerminableVault::terminateCall { beneficiary: alloy_address(purse(0xE0).0) }
					.abi_encode(),
			);

			assert!(ReviveContracts::<Test>::is_contract(&vault_account));
			let (sender_address, sender) = purse(0xE2);
			let pushed = mint_into(&alice, collection, &sender);
			call_ok(
				&sender,
				collection_address(collection),
				IScarcityCollection::transferFromCall {
					from: alloy_address(sender_address),
					to: alloy_address(vault),
					tokenId: U256::from(pushed),
				}
				.abi_encode(),
			);
			assert!(ContractNfts::<Test>::contains_key((&vault_account, collection, pushed)));
			assert_eq!(balance_of(collection, vault), U256::from(3));

			for (token, byte) in held.iter().zip([0xE3, 0xE4]) {
				call_ok(
					&alice,
					vault,
					ITokenVault::releaseCall {
						collection: target,
						tokenId: U256::from(*token),
						to: alloy_address(purse(byte).0),
					}
					.abi_encode(),
				);
			}
			assert_eq!(balance_of(collection, vault), U256::from(1));
		});
	}

	#[test]
	fn evm_a_later_terminate_keeps_the_vault_and_its_tokens() {
		assert_a_later_terminate_keeps_the_vault(fixture_code("TerminableVault"));
	}

	#[test]
	fn polkavm_a_later_terminate_keeps_the_vault_and_its_tokens() {
		assert_a_later_terminate_keeps_the_vault(resolc_code("TerminableVault"));
	}

	/// `safeTransferFrom` into a deployed contract reverts after the move wrote `ContractNfts`, so
	/// the frame rollback has to unwind the move and its count.
	#[test]
	fn safe_transfer_into_a_contract_moves_nothing() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			let vault = deploy(&alice, code);
			let vault_account = contract_account(vault);
			let (sender_address, sender, token) =
				mint_to_funded_purse(&alice, collection, item, 0xA2);
			let (from, to, token_id) =
				(alloy_address(sender_address), alloy_address(vault), U256::from(token));
			System::reset_events();

			for input in [
				IScarcityCollection::safeTransferFrom_0Call {
					from,
					to,
					tokenId: token_id,
					data: Bytes::new(),
				}
				.abi_encode(),
				IScarcityCollection::safeTransferFrom_1Call { from, to, tokenId: token_id }
					.abi_encode(),
			] {
				call_reverted_with(
					&sender,
					collection_address(collection),
					input,
					ERR_CONTRACT_RECEIVER,
				);
			}

			assert_eq!(NftsByOwner::<Test>::get(&sender).map(|nft| nft.instance), Some(token));
			assert_eq!(
				Instances::<Test>::get(token).map(|location| location.holder().clone()),
				Some(sender)
			);
			assert_eq!(ContractNfts::<Test>::iter_prefix((&vault_account,)).count(), 0);
			assert_eq!(ContractNftCount::<Test>::get(&vault_account, collection), 0);
			assert_no_contract_event();
		});
	}

	/// The collection owner mints into a contract, forces a token out of it and into it, and
	/// burns a token it holds. Each step logs `Transfer` with the contract's address and updates
	/// the contract's count.
	#[test]
	fn the_collection_owner_mints_moves_and_burns_at_a_contract() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			let vault = deploy(&alice, code);
			let vault_account = contract_account(vault);
			let target = collection_address(collection);
			let count = || ContractNftCount::<Test>::get(&vault_account, collection);
			let mint = || {
				System::reset_events();
				let data = call_ok(
					&alice,
					target,
					IScarcityCollection::mintCall {
						item,
						to: alloy_address(vault),
						keys: alloc::vec![],
						values: alloc::vec![],
					}
					.abi_encode(),
				);
				IScarcityCollection::mintCall::abi_decode_returns(&data).unwrap()
			};

			let first = mint();
			assert_contract_event(
				target,
				IScarcityCollection::Transfer {
					from: Address::ZERO,
					to: alloy_address(vault),
					tokenId: first,
				},
			);
			let second = mint();
			assert_eq!(count(), 2);
			assert_eq!(owner_of(collection, second.to::<u64>()).into_array(), vault.0);

			let (purse_address, purse_account) = purse(0xA3);
			System::reset_events();
			call_ok(
				&alice,
				target,
				IScarcityCollection::forceTransferCall {
					tokenId: first,
					to: alloy_address(purse_address),
				}
				.abi_encode(),
			);
			assert_only_contract_event(
				target,
				IScarcityCollection::Transfer {
					from: alloy_address(vault),
					to: alloy_address(purse_address),
					tokenId: first,
				},
			);
			assert_eq!(count(), 1);
			assert_eq!(
				NftsByOwner::<Test>::get(&purse_account).map(|nft| U256::from(nft.instance)),
				Some(first)
			);

			System::reset_events();
			call_ok(
				&alice,
				target,
				IScarcityCollection::forceTransferCall { tokenId: first, to: alloy_address(vault) }
					.abi_encode(),
			);
			assert_only_contract_event(
				target,
				IScarcityCollection::Transfer {
					from: alloy_address(purse_address),
					to: alloy_address(vault),
					tokenId: first,
				},
			);
			assert_eq!(count(), 2);

			System::reset_events();
			call_ok(
				&alice,
				target,
				IScarcityCollection::forceBurnCall { tokenId: second }.abi_encode(),
			);
			assert_only_contract_event(
				target,
				IScarcityCollection::Transfer {
					from: alloy_address(vault),
					to: Address::ZERO,
					tokenId: second,
				},
			);
			assert_eq!(count(), 1);
			assert_eq!(Instances::<Test>::get(second.to::<u64>()), None);
		});
	}

	/// Only the contract moves a token it holds. The sender that pushed the token and the
	/// collection owner both name the contract as `from` and both revert.
	#[test]
	fn only_the_contract_moves_a_token_it_holds() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			let vault = deploy(&alice, code);
			let (sender_address, sender, token) =
				mint_to_funded_purse(&alice, collection, item, 0xA1);
			call_ok(
				&sender,
				collection_address(collection),
				IScarcityCollection::transferFromCall {
					from: alloy_address(sender_address),
					to: alloy_address(vault),
					tokenId: U256::from(token),
				}
				.abi_encode(),
			);
			assert!(ContractNfts::<Test>::contains_key((
				contract_account(vault),
				collection,
				token
			)));

			for caller in [&sender, &alice] {
				call_reverted_with(
					caller,
					collection_address(collection),
					IScarcityCollection::transferFromCall {
						from: alloy_address(vault),
						to: alloy_address(sender_address),
						tokenId: U256::from(token),
					}
					.abi_encode(),
					ERR_NOT_HOLDER,
				);
			}

			assert_eq!(owner_of(collection, token).into_array(), vault.0);
			assert!(NftsByOwner::<Test>::get(&sender).is_none());
		});
	}

	#[test]
	fn an_unwanted_token_does_not_block_a_contract() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let vault = deploy(&alice, code);
			mint_into(&alice, collection, &contract_account(vault));
			let (sender_address, sender) = purse(0xC0);
			let token = mint_into(&alice, collection, &sender);

			call_ok(
				&sender,
				collection_address(collection),
				IScarcityCollection::transferFromCall {
					from: alloy_address(sender_address),
					to: alloy_address(vault),
					tokenId: U256::from(token),
				}
				.abi_encode(),
			);

			assert_eq!(owner_of(collection, token).into_array(), vault.0);
			assert_eq!(balance_of(collection, vault), U256::from(2));
		});
	}

	/// Each move into a contract costs exactly the purse hook less than the same move into a
	/// purse key, because the hook does not run for a contract.
	#[test]
	fn a_move_into_a_contract_refunds_the_purse_hook() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			let vault = deploy(&alice, code);
			let target = collection_address(collection);
			let hook =
				<MapPurseKey<Test> as OnPurseOccupied<AccountId32>>::on_purse_occupied_weight();
			assert!(hook.any_gt(Weight::zero()));
			let consumed = |caller: &AccountId32, input: Vec<u8>| {
				let result = call_full(caller, target, input);
				assert!(!result.result.expect("the call executes").did_revert());
				result.weight_consumed
			};
			let assert_refunded = |into_purse: Weight, into_contract: Weight| {
				assert_eq!(into_purse.saturating_sub(into_contract), hook);
			};

			let mint = |to: H160| {
				IScarcityCollection::mintCall {
					item,
					to: alloy_address(to),
					keys: alloc::vec![],
					values: alloc::vec![],
				}
				.abi_encode()
			};
			assert_refunded(consumed(&alice, mint(purse(0xD0).0)), consumed(&alice, mint(vault)));

			let force_transfer = |token: InstanceId, to: H160| {
				IScarcityCollection::forceTransferCall {
					tokenId: U256::from(token),
					to: alloy_address(to),
				}
				.abi_encode()
			};
			let (_, _, first) = mint_to_funded_purse(&alice, collection, item, 0xD1);
			let (_, _, second) = mint_to_funded_purse(&alice, collection, item, 0xD2);
			assert_refunded(
				consumed(&alice, force_transfer(first, purse(0xD3).0)),
				consumed(&alice, force_transfer(second, vault)),
			);

			let transfer_from = |from: H160, token: InstanceId, to: H160| {
				IScarcityCollection::transferFromCall {
					from: alloy_address(from),
					to: alloy_address(to),
					tokenId: U256::from(token),
				}
				.abi_encode()
			};
			let (first_address, first_holder, first) =
				mint_to_funded_purse(&alice, collection, item, 0xD4);
			let (second_address, second_holder, second) =
				mint_to_funded_purse(&alice, collection, item, 0xD5);
			assert_refunded(
				consumed(&first_holder, transfer_from(first_address, first, purse(0xD6).0)),
				consumed(&second_holder, transfer_from(second_address, second, vault)),
			);
		});
	}

	#[test]
	fn token_of_owner_by_index_lists_a_contracts_tokens_of_this_collection() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let other_collection = setup_collection(&alice);
			let vault = deploy(&alice, code);
			let vault_account = contract_account(vault);
			let first = mint_into(&alice, collection, &vault_account);
			mint_into(&alice, other_collection, &vault_account);
			let second = mint_into(&alice, collection, &vault_account);

			let mut listed = (0..2)
				.map(|index| token_of_owner_by_index(collection, vault, index))
				.collect::<Vec<_>>();
			listed.sort_unstable();

			assert_eq!(listed, vec![first, second]);
			call_reverted_with(
				&alice,
				collection_address(collection),
				token_of_owner_by_index_input(vault, 2),
				ERR_INDEX_OUT_OF_RANGE,
			);
		});
	}

	/// A contract that received one token before it had code holds it in its purse, at index 0.
	/// Its `ContractNfts` tokens follow, so a walk over `0..balanceOf` names each token once.
	#[test]
	fn token_of_owner_by_index_lists_a_contracts_purse_token_first() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let vault = deploy(&alice, code);
			let vault_account = contract_account(vault);
			let (_, scratch) = purse(0xD1);
			let in_purse = mint_into(&alice, collection, &scratch);
			let nft = NftsByOwner::<Test>::take(&scratch).unwrap();
			NftsByOwner::<Test>::insert(&vault_account, nft);
			Instances::<Test>::insert(in_purse, Location::Purse(vault_account.clone()));
			let mut held = (0..2)
				.map(|_| mint_into(&alice, collection, &vault_account))
				.collect::<Vec<_>>();
			assert_eq!(balance_of(collection, vault), U256::from(3));

			let mut listed = (0..3)
				.map(|index| token_of_owner_by_index(collection, vault, index))
				.collect::<Vec<_>>();

			assert_eq!(listed[0], in_purse);
			listed.sort_unstable();
			held.push(in_purse);
			held.sort_unstable();
			assert_eq!(listed, held);
			call_reverted_with(
				&alice,
				collection_address(collection),
				token_of_owner_by_index_input(vault, 3),
				ERR_INDEX_OUT_OF_RANGE,
			);
		});
	}

	#[test]
	fn a_token_a_contract_holds_costs_as_much_to_find_as_a_purse_token() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let vault = deploy(&alice, code);
			let held_by_contract = mint_into(&alice, collection, &contract_account(vault));
			let held_by_purse = mint_into(&alice, collection, &purse(0xD0).1);
			let weight_of = |token: u64| {
				call_full(
					&alice,
					collection_address(collection),
					IScarcityCollection::ownerOfCall { tokenId: U256::from(token) }.abi_encode(),
				)
				.weight_consumed
			};

			let (contract, purse) = (weight_of(held_by_contract), weight_of(held_by_purse));

			assert_eq!(contract, purse);
		});
	}

	#[test]
	fn token_of_owner_by_index_charges_for_each_token_it_passes() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let other_collection = setup_collection(&alice);
			let vault = deploy(&alice, code);
			let vault_account = contract_account(vault);
			for _ in 0..3 {
				mint_into(&alice, collection, &vault_account);
				mint_into(&alice, other_collection, &vault_account);
			}
			let weight_at = |index| {
				call_full(
					&alice,
					collection_address(collection),
					token_of_owner_by_index_input(vault, index),
				)
				.weight_consumed
			};

			let (first, last) = (weight_at(0), weight_at(2));

			// Index 2 passes two more tokens than index 0, one charged read each.
			assert_eq!(last.proof_size() - first.proof_size(), 2 * PROOF_SIZE_PER_READ);

			// The count rejects an index at or past it before the walk, so a far index costs no
			// more than the first index out of range.
			for index in [3, 1_000_000] {
				call_reverted_with(
					&alice,
					collection_address(collection),
					token_of_owner_by_index_input(vault, index),
					ERR_INDEX_OUT_OF_RANGE,
				);
			}
			let (past, far) = (weight_at(3), weight_at(1_000_000));
			assert_eq!(far, past);
			assert!(past.proof_size() < last.proof_size());
		});
	}

	#[test]
	fn token_of_owner_by_index_ignores_tokens_of_other_collections() {
		let code = fixture_code("TokenVault");
		new_test_ext().execute_with(|| {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let other_collection = setup_collection(&alice);
			let vault = deploy(&alice, code);
			let vault_account = contract_account(vault);
			for _ in 0..2 {
				mint_into(&alice, collection, &vault_account);
			}
			let weight_of_last = || {
				call_full(
					&alice,
					collection_address(collection),
					token_of_owner_by_index_input(vault, 1),
				)
				.weight_consumed
			};
			let (last, before) = (token_of_owner_by_index(collection, vault, 1), weight_of_last());

			for _ in 0..3 {
				mint_into(&alice, other_collection, &vault_account);
			}

			assert_eq!(token_of_owner_by_index(collection, vault, 1), last);
			assert_eq!(weight_of_last(), before);
		});
	}

	alloy::sol! {
		interface IStakeVault {
			function reserve(uint256 tokenId) external;
			function confirm(uint256[] calldata tokenIds) external;
			function withdraw(uint256 tokenId, address to) external;
			function entries(uint256 tokenId)
				external
				view
				returns (address player, uint64 stateNonce, uint8 status);

			error NotHolder();
			error TokenLocked();
			error NotReserved();
			error NotReceived();
			error NotStaker();
			error BatchTooLarge();
		}
	}

	/// `StakeVault`'s `Status::Reserved`.
	const RESERVED: u8 = 1;
	/// `StakeVault`'s `Status::Staked`.
	const STAKED: u8 = 2;

	/// A collection with one item and a deployed `StakeVault` that takes its tokens.
	///
	/// Built inside `execute_with`, because it writes pallet state.
	struct StakeWorld {
		alice: AccountId32,
		collection: CollectionId,
		item: indiv_pallet_scarcity::ItemIndex,
		vault: H160,
	}

	impl StakeWorld {
		fn new(code: Vec<u8>) -> Self {
			let alice = id_to_account(1);
			let collection = setup_collection(&alice);
			let item = setup_item(&alice, collection);
			let constructor = alloy::sol_types::SolValue::abi_encode(&alloy_address(
				collection_address(collection),
			));
			let vault = deploy_with_args(&alice, code, constructor);
			Self { alice, collection, item, vault }
		}

		/// A funded purse key holding one token, which can call the vault and the collection.
		fn player(&self, byte: u8) -> (H160, AccountId32, InstanceId) {
			mint_to_funded_purse(&self.alice, self.collection, self.item, byte)
		}

		/// Move `token` from `from` to `to`, on `from`'s authority.
		fn push(&self, from: &(H160, AccountId32), token: InstanceId, to: H160) {
			call_ok(
				&from.1,
				collection_address(self.collection),
				IScarcityCollection::transferFromCall {
					from: alloy_address(from.0),
					to: alloy_address(to),
					tokenId: U256::from(token),
				}
				.abi_encode(),
			);
		}

		fn reserve(&self, caller: &AccountId32, token: InstanceId) {
			call_ok(
				caller,
				self.vault,
				IStakeVault::reserveCall { tokenId: U256::from(token) }.abi_encode(),
			);
		}

		fn confirm_input(tokens: &[InstanceId]) -> Vec<u8> {
			IStakeVault::confirmCall {
				tokenIds: tokens.iter().map(|token| U256::from(*token)).collect(),
			}
			.abi_encode()
		}

		/// The player and status the vault records for `token`.
		fn entry(&self, token: InstanceId) -> (Address, u8) {
			let data = call_ok(
				&self.alice,
				self.vault,
				IStakeVault::entriesCall { tokenId: U256::from(token) }.abi_encode(),
			);
			let entry = IStakeVault::entriesCall::abi_decode_returns(&data).unwrap();
			(entry.player, entry.status)
		}

		/// Assert the vault's call reverts with exactly the custom error `error`.
		fn reverts_with<E: SolError>(&self, caller: &AccountId32, input: Vec<u8>, error: E) {
			let output = call_precompile(caller, self.vault, input);
			assert!(output.did_revert(), "expected a revert, got success: {output:?}");
			assert_eq!(output.data, error.abi_encode());
		}
	}

	fn assert_vault_credits_the_claimant(code: Vec<u8>) {
		new_test_ext().execute_with(|| {
			let world = StakeWorld::new(code);
			let (address, account, token) = world.player(0xB1);
			let (destination_address, destination) = purse(0xB2);

			world.reserve(&account, token);
			assert_eq!(world.entry(token), (alloy_address(address), RESERVED));
			world.push(&(address, account.clone()), token, world.vault);
			call_ok(&world.alice, world.vault, StakeWorld::confirm_input(&[token]));
			assert_eq!(world.entry(token), (alloy_address(address), STAKED));

			world.reverts_with(
				&world.alice,
				IStakeVault::withdrawCall {
					tokenId: U256::from(token),
					to: alloy_address(destination_address),
				}
				.abi_encode(),
				IStakeVault::NotStaker {},
			);
			call_ok(
				&account,
				world.vault,
				IStakeVault::withdrawCall {
					tokenId: U256::from(token),
					to: alloy_address(destination_address),
				}
				.abi_encode(),
			);

			assert_eq!(
				Instances::<Test>::get(token).map(|location| location.holder().clone()),
				Some(destination)
			);
			assert_eq!(world.entry(token), (Address::ZERO, 0));
		});
	}

	#[test]
	fn evm_stake_vault_credits_the_claimant() {
		assert_vault_credits_the_claimant(fixture_code("StakeVault"));
	}

	#[test]
	fn polkavm_stake_vault_credits_the_claimant() {
		assert_vault_credits_the_claimant(resolc_code("StakeVault"));
	}

	#[test]
	fn stake_vault_refuses_a_reservation_from_a_non_holder() {
		let code = fixture_code("StakeVault");
		new_test_ext().execute_with(|| {
			let world = StakeWorld::new(code);
			let (_, _, token) = world.player(0xB1);
			let (_, front_runner, _) = world.player(0xB2);

			world.reverts_with(
				&front_runner,
				IStakeVault::reserveCall { tokenId: U256::from(token) }.abi_encode(),
				IStakeVault::NotHolder {},
			);
			assert_eq!(world.entry(token), (Address::ZERO, 0));
		});
	}

	/// A pledgee seizes into the vault, but the vault never credits the holder for it. The holder
	/// cannot reserve a pledged token, and a reservation made before the pledge does not match the
	/// seize, because the pledge raises the nonce.
	#[test]
	fn stake_vault_never_credits_a_seize_to_the_holder() {
		let code = fixture_code("StakeVault");
		new_test_ext().execute_with(|| {
			MockNow::set(PLEDGE_NOW);
			let world = StakeWorld::new(code);
			let (_, early, early_token) = world.player(0xB1);
			let (_, late, late_token) = world.player(0xB2);
			world.reserve(&early, early_token);
			for holder in [&early, &late] {
				let nft = NftsByOwner::<Test>::take(holder).unwrap();
				let origin = RuntimeOrigin::from(indiv_pallet_scarcity::Origin::<Test>::Nft {
					owner: holder.clone(),
					nft,
				});
				assert_ok!(Scarcity::pledge(origin, world.alice.clone(), PLEDGE_UNTIL));
			}

			world.reverts_with(
				&late,
				IStakeVault::reserveCall { tokenId: U256::from(late_token) }.abi_encode(),
				IStakeVault::TokenLocked {},
			);
			for token in [early_token, late_token] {
				call_ok(
					&world.alice,
					collection_address(world.collection),
					IScarcityCollection::seizeCall {
						tokenId: U256::from(token),
						to: alloy_address(world.vault),
					}
					.abi_encode(),
				);
				assert_eq!(
					Instances::<Test>::get(token),
					Some(Location::Contract {
						holder: contract_account(world.vault),
						collection: world.collection
					})
				);
				world.reverts_with(
					&world.alice,
					StakeWorld::confirm_input(&[token]),
					IStakeVault::NotReserved {},
				);
			}
		});
	}

	#[test]
	fn stake_vault_lets_a_new_holder_replace_a_stale_reservation() {
		let code = fixture_code("StakeVault");
		new_test_ext().execute_with(|| {
			let world = StakeWorld::new(code);
			let (first_address, first, token) = world.player(0xB1);
			let (second_address, second) = purse(0xB2);
			Balances::make_free_balance_be(&second, u64::MAX / 2);

			world.reserve(&first, token);
			world.push(&(first_address, first), token, second_address);
			world.reserve(&second, token);
			world.push(&(second_address, second), token, world.vault);
			call_ok(&world.alice, world.vault, StakeWorld::confirm_input(&[token]));

			assert_eq!(world.entry(token), (alloy_address(second_address), STAKED));
		});
	}

	#[test]
	fn stake_vault_does_not_credit_a_reservation_after_a_sale() {
		let code = fixture_code("StakeVault");
		new_test_ext().execute_with(|| {
			let world = StakeWorld::new(code);
			let (seller_address, seller, token) = world.player(0xB1);
			let (buyer_address, buyer) = purse(0xB2);
			let (destination_address, _) = purse(0xB3);
			Balances::make_free_balance_be(&buyer, u64::MAX / 2);

			world.reserve(&seller, token);
			world.push(&(seller_address, seller.clone()), token, buyer_address);
			world.push(&(buyer_address, buyer), token, world.vault);

			world.reverts_with(
				&world.alice,
				StakeWorld::confirm_input(&[token]),
				IStakeVault::NotReserved {},
			);
			world.reverts_with(
				&seller,
				IStakeVault::withdrawCall {
					tokenId: U256::from(token),
					to: alloy_address(destination_address),
				}
				.abi_encode(),
				IStakeVault::NotStaker {},
			);
			assert_eq!(world.entry(token), (alloy_address(seller_address), RESERVED));
		});
	}

	#[test]
	fn stake_vault_does_not_credit_a_token_pushed_without_a_reservation() {
		let code = fixture_code("StakeVault");
		new_test_ext().execute_with(|| {
			let world = StakeWorld::new(code);
			let (address, account, token) = world.player(0xB1);

			world.push(&(address, account.clone()), token, world.vault);

			world.reverts_with(
				&world.alice,
				StakeWorld::confirm_input(&[token]),
				IStakeVault::NotReserved {},
			);
			// The vault holds the token, so its sender can no longer reserve it.
			world.reverts_with(
				&account,
				IStakeVault::reserveCall { tokenId: U256::from(token) }.abi_encode(),
				IStakeVault::NotHolder {},
			);
		});
	}

	#[test]
	fn stake_vault_does_not_confirm_a_token_before_it_arrives() {
		let code = fixture_code("StakeVault");
		new_test_ext().execute_with(|| {
			let world = StakeWorld::new(code);
			let (_, account, token) = world.player(0xB1);

			world.reserve(&account, token);

			world.reverts_with(
				&world.alice,
				StakeWorld::confirm_input(&[token]),
				IStakeVault::NotReceived {},
			);
			assert_eq!(world.entry(token).1, RESERVED);
		});
	}

	#[test]
	fn stake_vault_confirms_a_batch_of_stakes() {
		let code = fixture_code("StakeVault");
		new_test_ext().execute_with(|| {
			let world = StakeWorld::new(code);
			let players = (0xB1..0xB4).map(|byte| world.player(byte)).collect::<Vec<_>>();
			for (address, account, token) in &players {
				world.reserve(account, *token);
				world.push(&(*address, account.clone()), *token, world.vault);
			}
			let tokens = players.iter().map(|(_, _, token)| *token).collect::<Vec<_>>();

			call_ok(&world.alice, world.vault, StakeWorld::confirm_input(&tokens));

			for (address, _, token) in &players {
				assert_eq!(world.entry(*token), (alloy_address(*address), STAKED));
			}
		});
	}

	#[test]
	fn stake_vault_refuses_a_batch_above_its_limit() {
		let code = fixture_code("StakeVault");
		new_test_ext().execute_with(|| {
			let world = StakeWorld::new(code);

			world.reverts_with(
				&world.alice,
				StakeWorld::confirm_input(&[0; 17]),
				IStakeVault::BatchTooLarge {},
			);
		});
	}
}
