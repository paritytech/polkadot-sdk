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

//! Tests for the nft-claims pallet.

use crate::{
	mock::*, ClaimantKind, Config, CreditTrees, Event, NextExpectedSequence, PendingTreeDeletions,
	TreeExpiries, WeightInfo,
};
use frame_support::{assert_noop, assert_ok, dispatch::GetDispatchInfo, BoundedVec};
use indiv_support::credit_trees::{
	CreditProofNode, CreditTreeBlock, CreditTreeDelivery, ExpiryTimestamp, NftClaimCreditTree,
};
use sp_core::bounded_vec;
use sp_runtime::DispatchError;

#[test]
fn receive_credit_trees_stores_the_batch() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(0, 10), update(1, 14)])
		));

		assert_eq!(CreditTrees::<Test>::get(10), Some(tree(10)));
		assert_eq!(CreditTrees::<Test>::get(14), Some(tree(14)));
		assert_eq!(NextExpectedSequence::<Test>::get(), 2);
		assert_eq!(
			nft_claims_events(),
			vec![Event::CreditTreesReceived { count: 2, stored: bounded_vec![10, 14] }]
		);
	});
}

#[test]
fn a_stored_tree_is_readable_by_the_claim() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(0, 10)])
		));

		assert_eq!(NftClaims::credit_tree(10), Some(tree(10)));
		assert_eq!(NftClaims::credit_tree(11), None);
	});
}

#[test]
fn receive_credit_trees_rejects_a_foreign_origin() {
	new_test_ext().execute_with(|| {
		assert_noop!(
			NftClaims::receive_credit_trees(
				RuntimeOrigin::signed(GAME_CHAIN + 1),
				batch(vec![update(0, 10)])
			),
			DispatchError::BadOrigin
		);
		assert_noop!(
			NftClaims::receive_credit_trees(RuntimeOrigin::root(), batch(vec![update(0, 10)])),
			DispatchError::BadOrigin
		);

		assert!(!CreditTrees::<Test>::contains_key(10));
	});
}

#[test]
fn a_replayed_tree_that_is_already_stored_changes_nothing() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(0, 10)])
		));
		System::reset_events();

		assert_ok!(NftClaims::receive_credit_trees(game_chain_origin(), batch(vec![replay(10)])));

		assert_eq!(CreditTrees::<Test>::get(10), Some(tree(10)));
		assert_eq!(NextExpectedSequence::<Test>::get(), 1);
		assert_eq!(
			nft_claims_events(),
			vec![Event::CreditTreesReceived { count: 1, stored: bounded_vec![] }]
		);
	});
}

#[test]
fn a_conflicting_root_keeps_the_stored_tree() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(0, 10)])
		));
		System::reset_events();

		let conflicting = NftClaimCreditTree { root: CreditProofNode([0xff; 32]), ..tree(10) };
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![CreditTreeDelivery { sequence: None, block: 10, tree: conflicting }])
		));

		assert_eq!(CreditTrees::<Test>::get(10), Some(tree(10)));
		assert_eq!(
			nft_claims_events(),
			vec![
				Event::CreditTreeConflict { block: 10 },
				Event::CreditTreesReceived { count: 1, stored: bounded_vec![] },
			]
		);
	});
}

#[test]
fn a_sequenced_conflicting_delivery_does_not_consume_its_sequence() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(0, 10)])
		));
		System::reset_events();

		// The delivery is not accepted, so its sequence stays unconsumed and the next batch's
		// gap check reports it.
		let conflicting = NftClaimCreditTree { root: CreditProofNode([0xff; 32]), ..tree(10) };
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![CreditTreeDelivery { sequence: Some(1), block: 10, tree: conflicting }])
		));
		assert_eq!(NextExpectedSequence::<Test>::get(), 1);

		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(2, 12)])
		));
		assert_eq!(NextExpectedSequence::<Test>::get(), 3);
		assert!(nft_claims_events()
			.contains(&Event::CreditTreesMissing { from_sequence: 1, to_sequence: 1 }));
	});
}

#[test]
fn an_empty_or_zero_rooted_tree_is_rejected_without_consuming_its_sequence() {
	new_test_ext().execute_with(|| {
		let empty = NftClaimCreditTree { leaf_count: 0, ..tree(10) };
		let zero_rooted = NftClaimCreditTree { root: CreditProofNode([0u8; 32]), ..tree(11) };
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![
				CreditTreeDelivery { sequence: Some(0), block: 10, tree: empty },
				CreditTreeDelivery { sequence: Some(1), block: 11, tree: zero_rooted },
				update(2, 12),
			])
		));

		assert!(!CreditTrees::<Test>::contains_key(10));
		assert!(!CreditTrees::<Test>::contains_key(11));
		assert_eq!(CreditTrees::<Test>::get(12), Some(tree(12)));
		// The rejected sequences stay unconsumed, so the accepted tree's gap check names them.
		assert_eq!(NextExpectedSequence::<Test>::get(), 3);
		assert_eq!(
			nft_claims_events(),
			vec![
				Event::CreditTreeRejected { block: 10 },
				Event::CreditTreeRejected { block: 11 },
				Event::CreditTreesMissing { from_sequence: 0, to_sequence: 1 },
				Event::CreditTreesReceived { count: 3, stored: bounded_vec![12] },
			]
		);
	});
}

#[test]
fn a_rejected_trees_genuine_tree_is_recovered_by_a_resend() {
	new_test_ext().execute_with(|| {
		let zero_rooted = NftClaimCreditTree { root: CreditProofNode([0u8; 32]), ..tree(11) };
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![
				update(0, 10),
				CreditTreeDelivery { sequence: Some(1), block: 11, tree: zero_rooted },
			])
		));

		// The rejection ends the batch's accepted run, so the gap surfaces with the next
		// sequenced batch.
		assert_eq!(NextExpectedSequence::<Test>::get(), 1);
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(2, 12)])
		));
		assert_eq!(NextExpectedSequence::<Test>::get(), 3);
		assert!(nft_claims_events()
			.contains(&Event::CreditTreesMissing { from_sequence: 1, to_sequence: 1 }));

		// The genuine tree arrives as a replay, which carries no sequence, and is stored.
		assert_ok!(NftClaims::receive_credit_trees(game_chain_origin(), batch(vec![replay(11)])));
		assert_eq!(CreditTrees::<Test>::get(11), Some(tree(11)));
		assert_eq!(NextExpectedSequence::<Test>::get(), 3);
	});
}

#[test]
fn a_sequence_gap_is_reported() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(0, 10)])
		));
		System::reset_events();

		// Sequences 1 and 2 were lost on the way.
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(3, 20), update(4, 21)])
		));

		assert_eq!(NextExpectedSequence::<Test>::get(), 5);
		assert_eq!(
			nft_claims_events(),
			vec![
				Event::CreditTreesMissing { from_sequence: 1, to_sequence: 2 },
				Event::CreditTreesReceived { count: 2, stored: bounded_vec![20, 21] },
			]
		);
	});
}

#[test]
fn a_contiguous_stream_reports_no_gap() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(0, 10), update(1, 11)])
		));
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(2, 12)])
		));

		assert_eq!(NextExpectedSequence::<Test>::get(), 3);
		assert!(!nft_claims_events()
			.iter()
			.any(|event| matches!(event, Event::CreditTreesMissing { .. })));
	});
}

#[test]
fn a_replay_only_batch_leaves_the_expected_sequence_alone() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(0, 10), update(1, 11)])
		));

		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![replay(30), replay(31)])
		));

		assert_eq!(NextExpectedSequence::<Test>::get(), 2);
		assert_eq!(CreditTrees::<Test>::get(30), Some(tree(30)));
		assert!(!nft_claims_events()
			.iter()
			.any(|event| matches!(event, Event::CreditTreesMissing { .. })));
	});
}

#[test]
fn a_late_batch_below_the_expected_sequence_stores_but_reports_no_gap() {
	new_test_ext().execute_with(|| {
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(5, 20)])
		));
		System::reset_events();

		// A sequenced tree that arrives out of order must not rewind the expectation.
		assert_ok!(NftClaims::receive_credit_trees(
			game_chain_origin(),
			batch(vec![update(2, 15)])
		));

		assert_eq!(NextExpectedSequence::<Test>::get(), 6);
		assert_eq!(CreditTrees::<Test>::get(15), Some(tree(15)));
		assert_eq!(
			nft_claims_events(),
			vec![Event::CreditTreesReceived { count: 1, stored: bounded_vec![15] }]
		);
	});
}

mod claim {
	use super::*;
	use crate::{
		runtime_api::{
			CreditStatus, CreditStatusQueries, CreditStatusQuery, PreviewFailure, PreviewOutcome,
			PreviewQueries, PreviewQuery, SelectionKind, MAX_PREVIEW_QUERIES,
		},
		ClaimedLeaves, CollectionMinter, CollectionMinters, Error, ItemSelection,
	};
	use codec::{Decode, Encode};
	use indiv_pallet_scarcity::CollectionId;
	use indiv_support::{credit_trees::credit_leaf, identity::AccountOrPerson};
	use sp_core::H160;

	/// Like [`assert_noop!`], but for `claim`: asserts the error kind and that no storage
	/// changed, ignoring the `actual_weight` the selector-reservation refund attaches to every
	/// failure. The refunded weight itself is asserted in
	/// [`a_failed_claim_refunds_the_selector_reservation_to_the_branch`].
	macro_rules! assert_claim_noop {
		($call:expr, $err:expr $(,)?) => {{
			let root = sp_io::storage::root(sp_runtime::StateVersion::V1);
			assert_eq!($call.map(|_| ()).map_err(|e| e.error), Err($err.into()));
			assert_eq!(
				root,
				sp_io::storage::root(sp_runtime::StateVersion::V1),
				"storage has been mutated"
			);
		}};
	}

	const ALICE: u64 = 1;
	const BOB: u64 = 2;
	const PURSE: u64 = 100;

	/// The block whose tree the tests claim against.
	const BLOCK: CreditTreeBlock = 10;

	/// The collection the tests mint into.
	const COLLECTION: CollectionId = 3;
	/// The account owning [`COLLECTION`].
	const COLLECTION_OWNER: u64 = 50;
	/// The minter contract of [`COLLECTION`] when it is registered with a contract selection.
	const CONTRACT: H160 = H160::repeat_byte(0xcd);

	/// Make [`COLLECTION`] exist with two items and register it for claims with `selection`.
	///
	/// Two items keep the [`ItemSelection::Random`] draw meaningful: the item minted for a
	/// credit is its first four bytes modulo two.
	fn register_collection(selection: ItemSelection) {
		register_named_collection(COLLECTION, 2, selection);
	}

	/// Make a collection exist with `next_item_index` and register its claim selection.
	fn register_named_collection(
		collection: CollectionId,
		next_item_index: u32,
		selection: ItemSelection,
	) {
		add_collection(collection, COLLECTION_OWNER, next_item_index);
		CollectionMinters::<Test>::insert(
			collection,
			CollectionMinter { owner: COLLECTION_OWNER, selection },
		);
	}

	/// Three awards in one block: two of Alice's and one of the person's, in award order.
	fn awards() -> Vec<Award> {
		vec![
			(AccountOrPerson::Account(ALICE), [1u8; 32]),
			(AccountOrPerson::Person(PERSON_ALIAS), [2u8; 32]),
			(AccountOrPerson::Account(ALICE), [3u8; 32]),
		]
	}

	/// Stores the tree of [`awards`] under [`BLOCK`] with its expiry entry, as a delivery from the
	/// game chain does. Also registers [`COLLECTION`] for claims with [`ItemSelection::Random`].
	fn store_tree(awards: &[Award]) {
		let tree = tree_of(BLOCK, awards);
		CreditTrees::<Test>::insert(BLOCK, tree);
		TreeExpiries::<Test>::insert(ExpiryTimestamp::from(tree.timestamp), BLOCK, ());
		register_collection(ItemSelection::Random);
	}

	#[test]
	fn an_account_claims_its_credit() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));

			let leaf = credit_leaf(&AccountOrPerson::Account(ALICE), &[1u8; 32]);
			assert!(leaf_is_claimed(BLOCK, 0));
			assert_eq!(claimed_leaves(BLOCK), 1);
			assert_eq!(MintedInstances::get(), vec![(3, 1, PURSE)]);
			assert_eq!(
				nft_claims_events(),
				vec![Event::CreditClaimed {
					block: BLOCK,
					leaf,
					leaf_index: 0,
					collection: COLLECTION,
					item: 1,
					owner: PURSE,
					instance: 1
				}]
			);
		});
	}

	#[test]
	fn a_person_claims_the_credit_of_their_alias() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(PERSON),
				ClaimantKind::Person,
				BLOCK,
				[2u8; 32],
				1,
				proof_of(&awards, 1),
				COLLECTION,
				PURSE
			));

			assert!(leaf_is_claimed(BLOCK, 1));
		});
	}

	/// The alias lookup a person claimant needs is charged only to that kind.
	#[test]
	fn the_declared_weight_follows_the_claimant_kind() {
		new_test_ext().execute_with(|| {
			register_collection(ItemSelection::Contract(CONTRACT));
			let weight_of = |claimant| {
				crate::Call::<Test>::claim {
					claimant,
					block: BLOCK,
					credit: [1u8; 32],
					leaf_index: 0,
					proof: BoundedVec::truncate_from(vec![CreditProofNode([7u8; 32]); 4]),
					collection: COLLECTION,
					mint_to: PURSE,
				}
				.get_dispatch_info()
				.call_weight
			};

			// Both kinds are charged the draining branch, plus the contract collection's
			// selector ceiling and the mint hooks.
			assert_eq!(
				weight_of(ClaimantKind::Account),
				<Test as Config>::WeightInfo::claim_last_account(4)
					.saturating_add(SELECTOR_MAX_WEIGHT)
					.saturating_add(MINT_HOOK_WEIGHT)
			);
			assert_eq!(
				weight_of(ClaimantKind::Person),
				<Test as Config>::WeightInfo::claim_last_person(4)
					.saturating_add(SELECTOR_MAX_WEIGHT)
					.saturating_add(MINT_HOOK_WEIGHT)
			);
			assert!(weight_of(ClaimantKind::Account).all_lt(weight_of(ClaimantKind::Person)));
		});
	}

	/// Only a contract-registered collection reserves the selector ceiling. A random or
	/// unregistered one runs no contract, so its claims must not pay for one.
	#[test]
	fn the_declared_weight_follows_the_collection_registration() {
		new_test_ext().execute_with(|| {
			register_named_collection(COLLECTION, 2, ItemSelection::Random);
			register_named_collection(COLLECTION + 1, 2, ItemSelection::Contract(CONTRACT));
			let weight_of = |collection| {
				crate::Call::<Test>::claim {
					claimant: ClaimantKind::Account,
					block: BLOCK,
					credit: [1u8; 32],
					leaf_index: 0,
					proof: BoundedVec::truncate_from(vec![CreditProofNode([7u8; 32]); 4]),
					collection,
					mint_to: PURSE,
				}
				.get_dispatch_info()
				.call_weight
			};
			let unreserved = <Test as Config>::WeightInfo::claim_last_account(4)
				.saturating_add(MINT_HOOK_WEIGHT);

			assert_eq!(weight_of(COLLECTION), unreserved);
			assert_eq!(weight_of(COLLECTION + 1), unreserved.saturating_add(SELECTOR_MAX_WEIGHT));
			// An unregistered collection reserves nothing: its claim fails before a selector
			// runs.
			assert_eq!(weight_of(COLLECTION + 2), unreserved);
		});
	}

	#[test]
	fn every_leaf_of_a_tree_can_be_claimed_and_the_last_reports_the_tree_done() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(PERSON),
				ClaimantKind::Person,
				BLOCK,
				[2u8; 32],
				1,
				proof_of(&awards, 1),
				COLLECTION,
				PURSE + 1
			));
			System::reset_events();
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[3u8; 32],
				2,
				proof_of(&awards, 2),
				COLLECTION,
				PURSE + 2
			));

			// The claimed leaves reached the tree's `leaf_count`, which removed the tree.
			assert_eq!(claimed_leaves(BLOCK), 3);
			assert!(!CreditTrees::<Test>::contains_key(BLOCK));
			assert!(nft_claims_events().contains(&Event::TreeFullyClaimed { block: BLOCK }));
		});
	}

	#[test]
	fn the_last_claim_of_a_tree_removes_it_and_queues_its_deletion() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			let tree = tree_of(BLOCK, &awards);
			store_tree(&awards);

			for (leaf_index, (claimant, credit)) in awards.iter().enumerate() {
				let origin = match claimant {
					AccountOrPerson::Person(_) => RuntimeOrigin::signed(PERSON),
					AccountOrPerson::Account(who) => RuntimeOrigin::signed(*who),
				};
				let kind = match claimant {
					AccountOrPerson::Person(_) => ClaimantKind::Person,
					AccountOrPerson::Account(_) => ClaimantKind::Account,
				};
				assert_ok!(NftClaims::claim(
					origin,
					kind,
					BLOCK,
					*credit,
					leaf_index as u32,
					proof_of(&awards, leaf_index as u32),
					COLLECTION,
					PURSE + leaf_index as u64
				));
			}

			assert!(!CreditTrees::<Test>::contains_key(BLOCK), "the fully claimed tree is removed");
			assert_eq!(PendingTreeDeletions::<Test>::get().to_vec(), vec![BLOCK]);

			// The spent leaves outlive the tree, so a replay that puts it back mints nothing. The
			// expiry entry stays with them, and its sweep is what removes them at the deadline.
			for leaf_index in 0..awards.len() as u32 {
				assert!(leaf_is_claimed(BLOCK, leaf_index));
			}
			assert!(TreeExpiries::<Test>::contains_key(
				ExpiryTimestamp::from(tree.timestamp),
				BLOCK
			));
		});
	}

	#[test]
	fn a_sweep_drops_a_partly_claimed_trees_count_and_keeps_its_leaves() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			let tree = tree_of(BLOCK, &awards);
			store_tree(&awards);
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			assert_eq!(claimed_leaves(BLOCK), 1);

			set_now(due_at(tree.timestamp));
			assert_ok!(NftClaims::sweep_expired_trees(
				RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
				tree.timestamp,
				1
			));

			assert!(!CreditTrees::<Test>::contains_key(BLOCK), "the expired tree is removed");
			// The deadline has passed, so no replay delivers the tree again and the bitmap goes
			// with it.
			assert!(!ClaimedLeaves::<Test>::contains_key(BLOCK));
		});
	}

	#[test]
	fn a_leaf_past_the_first_byte_of_the_bitmap_claims() {
		new_test_ext().execute_with(|| {
			// Nine awards, so leaf eight sits in the bitmap's second byte.
			let awards = (1..=9u8)
				.map(|i| (AccountOrPerson::Account(ALICE), [i; 32]))
				.collect::<Vec<_>>();
			store_tree(&awards);

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[9u8; 32],
				8,
				proof_of(&awards, 8),
				COLLECTION,
				PURSE
			));

			assert!(leaf_is_claimed(BLOCK, 8));
			assert_eq!(claimed_leaves(BLOCK), 1);
			assert!(!leaf_is_claimed(BLOCK, 0), "the first byte is untouched");
		});
	}

	#[test]
	fn the_sweep_of_a_fully_claimed_block_drops_its_leaves_and_sends_no_second_deletion() {
		new_test_ext().execute_with(|| {
			// A one-leaf tree, so the first claim is its last and removes the tree.
			let awards = vec![(AccountOrPerson::Account(ALICE), [1u8; 32])];
			let tree = tree_of(BLOCK, &awards);
			store_tree(&awards);
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			assert_eq!(PendingTreeDeletions::<Test>::get().to_vec(), vec![BLOCK]);
			System::reset_events();

			set_now(due_at(tree.timestamp));
			assert_ok!(NftClaims::sweep_expired_trees(
				RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
				tree.timestamp,
				1
			));

			assert!(!ClaimedLeaves::<Test>::contains_key(BLOCK));
			assert_eq!(
				PendingTreeDeletions::<Test>::get().to_vec(),
				vec![BLOCK],
				"the deletion was queued by the claim, and the sweep holds no tree to queue again"
			);
			assert!(!nft_claims_events().contains(&Event::CreditTreesExpired { count: 1 }));
		});
	}

	#[test]
	fn a_claim_that_leaves_credits_behind_is_refunded_to_the_cheaper_branch() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			let proof = proof_of(&awards, 0);
			let charged = crate::Call::<Test>::claim {
				claimant: ClaimantKind::Account,
				block: BLOCK,
				credit: [1u8; 32],
				leaf_index: 0,
				proof: proof.clone(),
				collection: COLLECTION,
				mint_to: PURSE,
			}
			.get_dispatch_info()
			.call_weight;

			let nodes = proof.len() as u32;
			let post = NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof,
				COLLECTION,
				PURSE,
			)
			.expect("the claim goes through");

			// The mint ran, so this branch pays for its runtime hooks as well.
			let actual = post.actual_weight.expect("a partial claim reports its weight");
			assert_eq!(
				actual,
				<MockWeightInfo as crate::WeightInfo>::claim_account(nodes)
					.saturating_add(MINT_HOOK_WEIGHT)
			);
			assert!(actual.all_lt(charged), "the refund is below what a draining claim is charged");
		});
	}

	#[test]
	fn the_last_claim_of_a_tree_pays_the_draining_branch() {
		new_test_ext().execute_with(|| {
			// A one-leaf tree, so the first claim is also the last.
			let awards = vec![(AccountOrPerson::Account(ALICE), [1u8; 32])];
			store_tree(&awards);
			let proof = proof_of(&awards, 0);
			let nodes = proof.len() as u32;
			let charged = crate::Call::<Test>::claim {
				claimant: ClaimantKind::Account,
				block: BLOCK,
				credit: [1u8; 32],
				leaf_index: 0,
				proof: proof.clone(),
				collection: COLLECTION,
				mint_to: PURSE,
			}
			.get_dispatch_info()
			.call_weight;

			let post = NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof,
				COLLECTION,
				PURSE,
			)
			.expect("the claim goes through");

			// A random registration reserves no selector weight, so a draining claim reports what
			// it was charged: the draining branch and the mint hooks.
			let actual = post.actual_weight.expect("a claim reports its weight");
			assert_eq!(
				actual,
				<MockWeightInfo as crate::WeightInfo>::claim_last_account(nodes)
					.saturating_add(MINT_HOOK_WEIGHT)
			);
			assert_eq!(actual, charged, "a random claim has no reservation to refund");
		});
	}

	#[test]
	fn a_credit_is_claimed_once() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE + 1
				),
				Error::<Test>::AlreadyClaimed
			);
			assert_eq!(claimed_leaves(BLOCK), 1);
		});
	}

	#[test]
	fn a_claim_of_another_claimants_credit_proves_nothing() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			// Bob presents Alice's credit, with the proof of her leaf: his own leaf is not in the
			// tree, so the proof cannot rehash to the root.
			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(BOB),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::InvalidProof
			);
			// So does the person whose alias holds a different credit of the same tree.
			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(PERSON),
					ClaimantKind::Person,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::InvalidProof
			);
			assert!(MintedInstances::get().is_empty());
		});
	}

	#[test]
	fn a_claim_at_the_wrong_leaf_index_or_with_a_foreign_proof_fails() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			// Right credit, wrong position in the tree.
			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					2,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::InvalidProof
			);
			// Right position, but the proof belongs to another leaf.
			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 2),
					COLLECTION,
					PURSE
				),
				Error::<Test>::InvalidProof
			);
		});
	}

	#[test]
	fn a_claim_beyond_the_trees_leaves_fails() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					3,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::LeafIndexOutOfBounds
			);
		});
	}

	#[test]
	fn a_claim_against_a_tree_that_has_not_arrived_fails() {
		new_test_ext().execute_with(|| {
			let awards = awards();

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::UnknownCreditTree
			);
		});
	}

	#[test]
	fn a_claim_against_another_blocks_root_fails() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			// A different set of awards is committed under the block being claimed against, so
			// the proof is well-formed but rehashes to a root this block does not hold.
			store_tree(&[(AccountOrPerson::Account(BOB), [7u8; 32])]);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::InvalidProof
			);
		});
	}

	#[test]
	fn a_claim_rejects_an_origin_that_is_neither_an_account_nor_a_person() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::root(),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn a_person_claiming_under_their_account_proves_nothing() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			// The credit is the person's, but the account the signer resolves to under
			// `ClaimantKind::Account` hashes into a leaf that is in no tree.
			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(PERSON),
					ClaimantKind::Account,
					BLOCK,
					[2u8; 32],
					1,
					proof_of(&awards, 1),
					COLLECTION,
					PURSE
				),
				Error::<Test>::InvalidProof
			);
			assert!(MintedInstances::get().is_empty());
		});
	}

	#[test]
	fn a_signer_with_no_alias_binding_cannot_claim_as_a_person() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Person,
					BLOCK,
					[2u8; 32],
					1,
					proof_of(&awards, 1),
					COLLECTION,
					PURSE
				),
				DispatchError::BadOrigin
			);
		});
	}

	#[test]
	fn a_failing_mint_leaves_the_credit_unspent() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));

			// The purse key already holds an NFT, so the mint fails and the second credit stays
			// claimable at another key.
			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[3u8; 32],
					2,
					proof_of(&awards, 2),
					COLLECTION,
					PURSE
				),
				DispatchError::Other("AddressOccupied")
			);
			assert_eq!(claimed_leaves(BLOCK), 1);
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[3u8; 32],
				2,
				proof_of(&awards, 2),
				COLLECTION,
				PURSE + 1
			));
		});
	}

	#[test]
	fn a_claim_into_an_unregistered_collection_fails() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			CollectionMinters::<Test>::remove(COLLECTION);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::CollectionNotRegistered
			);
			assert!(MintedInstances::get().is_empty());
			assert_eq!(claimed_leaves(BLOCK), 0);
		});
	}

	#[test]
	fn a_new_collection_owner_must_register_before_claims_resume() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			let new_owner = COLLECTION_OWNER + 1;
			add_collection(COLLECTION, new_owner, 2);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::CollectionOwnerChanged
			);
			assert!(MintedInstances::get().is_empty());
			assert_eq!(claimed_leaves(BLOCK), 0);

			assert_ok!(NftClaims::set_collection_minter(
				RuntimeOrigin::signed(new_owner),
				COLLECTION,
				Some(ItemSelection::Random)
			));
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			assert_eq!(MintedInstances::get(), vec![(COLLECTION, 1, PURSE)]);
		});
	}

	#[test]
	fn a_random_selection_draws_the_item_from_the_credit() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			// The draw is the credit's first four bytes modulo the two items: `[1u8; 32]` is
			// odd, `[2u8; 32]` even.
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(PERSON),
				ClaimantKind::Person,
				BLOCK,
				[2u8; 32],
				1,
				proof_of(&awards, 1),
				COLLECTION,
				PURSE + 1
			));

			assert_eq!(
				MintedInstances::get(),
				vec![(COLLECTION, 1, PURSE), (COLLECTION, 0, PURSE + 1)]
			);
			assert!(SelectorCalls::get().is_empty());
		});
	}

	#[test]
	fn preview_and_claim_share_random_pure_and_stateful_selection() {
		new_test_ext().execute_with(|| {
			const PURE_COLLECTION: CollectionId = 4;
			const STATEFUL_COLLECTION: CollectionId = 5;
			const PURE_CONTRACT: H160 = H160::repeat_byte(0xaa);
			const STATEFUL_CONTRACT: H160 = H160::repeat_byte(0xbb);

			let awards = awards();
			CreditTrees::<Test>::insert(BLOCK, tree_of(BLOCK, &awards));
			register_named_collection(COLLECTION, 4, ItemSelection::Random);
			register_named_collection(PURE_COLLECTION, 8, ItemSelection::Contract(PURE_CONTRACT));
			register_named_collection(
				STATEFUL_COLLECTION,
				8,
				ItemSelection::Contract(STATEFUL_CONTRACT),
			);
			SelectorItem::set(&5);
			StatefulSelectorContract::set(&Some(STATEFUL_CONTRACT));
			StatefulSelectorItem::set(&2);

			let preview = NftClaims::preview_mints(
				vec![
					PreviewQuery { credit: [1u8; 32], collection: COLLECTION },
					PreviewQuery { credit: [2u8; 32], collection: PURE_COLLECTION },
					PreviewQuery { credit: [3u8; 32], collection: STATEFUL_COLLECTION },
				]
				.try_into()
				.expect("three queries fit the preview cap"),
			);
			assert_eq!(
				preview,
				vec![
					PreviewOutcome::Mints { item: 1, via: SelectionKind::Random },
					PreviewOutcome::Mints { item: 5, via: SelectionKind::Contract(PURE_CONTRACT) },
					PreviewOutcome::Mints {
						item: 2,
						via: SelectionKind::Contract(STATEFUL_CONTRACT),
					},
				]
			);
			assert_eq!(StatefulSelectorItem::get(), 2);

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(PERSON),
				ClaimantKind::Person,
				BLOCK,
				[2u8; 32],
				1,
				proof_of(&awards, 1),
				PURE_COLLECTION,
				PURSE + 1
			));
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[3u8; 32],
				2,
				proof_of(&awards, 2),
				STATEFUL_COLLECTION,
				PURSE + 2
			));

			let previewed_items = preview
				.into_iter()
				.map(|outcome| match outcome {
					PreviewOutcome::Mints { item, .. } => item,
					PreviewOutcome::Fails { reason } => panic!("preview failed: {reason:?}"),
				})
				.collect::<Vec<_>>();
			let minted_items =
				MintedInstances::get().into_iter().map(|(_, item, _)| item).collect::<Vec<_>>();
			assert_eq!(previewed_items, minted_items);
		});
	}

	#[test]
	fn preview_queries_are_independent_and_roll_back_selector_state() {
		new_test_ext().execute_with(|| {
			const STATEFUL_COLLECTION: CollectionId = 5;
			const STATEFUL_CONTRACT: H160 = H160::repeat_byte(0xbb);

			register_named_collection(
				STATEFUL_COLLECTION,
				8,
				ItemSelection::Contract(STATEFUL_CONTRACT),
			);
			StatefulSelectorContract::set(&Some(STATEFUL_CONTRACT));
			StatefulSelectorItem::set(&2);

			let preview = NftClaims::preview_mints(
				vec![
					PreviewQuery { credit: [1u8; 32], collection: STATEFUL_COLLECTION },
					PreviewQuery { credit: [2u8; 32], collection: STATEFUL_COLLECTION },
				]
				.try_into()
				.expect("two queries fit the preview cap"),
			);

			// Each query rolls its selector's writes back, so the second query sees the same
			// state as the first rather than a claim order no submission can guarantee.
			assert_eq!(
				preview,
				vec![
					PreviewOutcome::Mints {
						item: 2,
						via: SelectionKind::Contract(STATEFUL_CONTRACT),
					},
					PreviewOutcome::Mints {
						item: 2,
						via: SelectionKind::Contract(STATEFUL_CONTRACT),
					},
				]
			);
			assert_eq!(StatefulSelectorItem::get(), 2);
		});
	}

	#[test]
	fn preview_failure_rolls_back_the_selectors_writes() {
		new_test_ext().execute_with(|| {
			const STATEFUL_COLLECTION: CollectionId = 5;
			const STATEFUL_CONTRACT: H160 = H160::repeat_byte(0xbb);

			register_named_collection(
				STATEFUL_COLLECTION,
				8,
				ItemSelection::Contract(STATEFUL_CONTRACT),
			);
			StatefulSelectorContract::set(&Some(STATEFUL_CONTRACT));
			StatefulSelectorItem::set(&2);
			MissingItems::set(&vec![(STATEFUL_COLLECTION, 2)]);

			// The first query selects the deleted item 2 and fails. Its selector advance rolls
			// back, so the second query reports the same failure a fresh claim would hit,
			// instead of a compounded item no claim sequence reaches.
			assert_eq!(
				NftClaims::preview_mints(
					vec![
						PreviewQuery { credit: [1u8; 32], collection: STATEFUL_COLLECTION },
						PreviewQuery { credit: [2u8; 32], collection: STATEFUL_COLLECTION },
					]
					.try_into()
					.expect("two queries fit the preview cap"),
				),
				vec![
					PreviewOutcome::Fails { reason: PreviewFailure::UnknownItem { item: 2 } },
					PreviewOutcome::Fails { reason: PreviewFailure::UnknownItem { item: 2 } },
				]
			);
			assert_eq!(StatefulSelectorItem::get(), 2);
		});
	}

	#[test]
	fn preview_reports_selection_failures_without_failing_the_batch() {
		new_test_ext().execute_with(|| {
			const UNREGISTERED: CollectionId = 10;
			const OWNER_CHANGED: CollectionId = 11;
			const DELETED_ITEM: CollectionId = 12;
			const CONTRACT_FAILURE: CollectionId = 13;
			const NO_ITEMS: CollectionId = 14;
			const DELETED_COLLECTION: CollectionId = 15;

			add_collection(UNREGISTERED, COLLECTION_OWNER, 2);
			register_named_collection(OWNER_CHANGED, 2, ItemSelection::Random);
			add_collection(OWNER_CHANGED, COLLECTION_OWNER + 1, 2);
			register_named_collection(DELETED_ITEM, 2, ItemSelection::Random);
			MissingItems::set(&vec![(DELETED_ITEM, 1)]);
			register_named_collection(CONTRACT_FAILURE, 2, ItemSelection::Contract(CONTRACT));
			register_named_collection(NO_ITEMS, 0, ItemSelection::Random);
			register_named_collection(DELETED_COLLECTION, 2, ItemSelection::Random);
			let mut collections = MockCollections::get();
			collections.retain(|(collection, _, _)| *collection != DELETED_COLLECTION);
			MockCollections::set(&collections);
			SelectorFails::set(&true);

			assert_eq!(
				NftClaims::preview_mints(
					vec![
						PreviewQuery { credit: [1u8; 32], collection: UNREGISTERED },
						PreviewQuery { credit: [1u8; 32], collection: OWNER_CHANGED },
						PreviewQuery { credit: [1u8; 32], collection: DELETED_ITEM },
						PreviewQuery { credit: [1u8; 32], collection: CONTRACT_FAILURE },
						PreviewQuery { credit: [1u8; 32], collection: NO_ITEMS },
						PreviewQuery { credit: [1u8; 32], collection: DELETED_COLLECTION },
					]
					.try_into()
					.expect("six queries fit the preview cap"),
				),
				vec![
					PreviewOutcome::Fails { reason: PreviewFailure::CollectionNotRegistered },
					PreviewOutcome::Fails { reason: PreviewFailure::CollectionOwnerChanged },
					PreviewOutcome::Fails { reason: PreviewFailure::UnknownItem { item: 1 } },
					PreviewOutcome::Fails {
						reason: PreviewFailure::ContractSelectionFailed {
							error: DispatchError::Other("SelectorFailed"),
						},
					},
					PreviewOutcome::Fails { reason: PreviewFailure::NoItems },
					PreviewOutcome::Fails { reason: PreviewFailure::UnknownCollection },
				]
			);
		});
	}

	#[test]
	fn preview_query_bound_rejects_an_oversized_batch_at_decode() {
		let query = PreviewQuery { credit: [0u8; 32], collection: COLLECTION };
		let full = vec![query.clone(); MAX_PREVIEW_QUERIES as usize].encode();
		let oversized = vec![query; MAX_PREVIEW_QUERIES as usize + 1].encode();

		// The bound rejects an oversized batch at decode, before any query is materialized,
		// so no selector can run for a request over the ceiling.
		assert!(PreviewQueries::decode(&mut &full[..]).is_ok());
		assert!(PreviewQueries::decode(&mut &oversized[..]).is_err());
	}

	#[test]
	fn a_random_selection_with_no_items_fails() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			add_collection(COLLECTION, COLLECTION_OWNER, 0);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::NoItems
			);
		});
	}

	#[test]
	fn a_random_selection_over_an_emptied_collection_reports_no_items() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			// Two items were allocated and both were deleted: the allocation counter stays at
			// two, so an emptiness check on it would pass and the claim would only fail later
			// at the mint, with the wrong error.
			add_collection(COLLECTION, COLLECTION_OWNER, 2);
			MissingItems::set(&vec![(COLLECTION, 0), (COLLECTION, 1)]);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::NoItems
			);

			assert_eq!(
				NftClaims::preview_mints(
					vec![PreviewQuery { credit: [1u8; 32], collection: COLLECTION }]
						.try_into()
						.expect("one query fits the preview cap"),
				),
				vec![PreviewOutcome::Fails { reason: PreviewFailure::NoItems }]
			);
		});
	}

	#[test]
	fn a_random_selection_landing_on_a_deleted_item_reports_unknown_item() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			// Item 1 is deleted while item 0 lives, so the collection still draws but the
			// credit's own index is a hole. The claim names that as its error instead of
			// passing a gone item to the mint.
			MissingItems::set(&vec![(COLLECTION, 1)]);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::UnknownItem
			);
			assert!(!ClaimedLeaves::<Test>::contains_key(BLOCK));
			assert!(MintedInstances::get().is_empty());

			// The preview names the same item the claim refused, so a claimant can tell a hole
			// from a collection that accepts no claims at all.
			assert_eq!(
				NftClaims::preview_mints(
					vec![PreviewQuery { credit: [1u8; 32], collection: COLLECTION }]
						.try_into()
						.expect("one query fits the preview cap"),
				),
				vec![PreviewOutcome::Fails { reason: PreviewFailure::UnknownItem { item: 1 } }]
			);

			// The hole is the collection's to fill: the credit claims once item 1 is defined
			// again, at the index the draw keeps mapping it to.
			MissingItems::set(&vec![]);
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			assert_eq!(MintedInstances::get(), vec![(COLLECTION, 1, PURSE)]);
		});
	}

	#[test]
	fn a_random_selection_against_a_deleted_collection_fails() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			// The collection is gone from the backend while its registration lingers.
			MockCollections::set(&Vec::new());

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::UnknownCollection
			);
		});
	}

	#[test]
	fn a_contract_selection_asks_the_registered_contract() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			register_collection(ItemSelection::Contract(CONTRACT));
			add_collection(COLLECTION, COLLECTION_OWNER, 10);
			SelectorItem::set(&9);

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));

			// The contract is called with the claimed credit and the claim mints the item it
			// picked.
			assert_eq!(
				SelectorCalls::get(),
				vec![(COLLECTION_OWNER, CONTRACT, COLLECTION, [1u8; 32])]
			);
			assert_eq!(MintedInstances::get(), vec![(COLLECTION, 9, PURSE)]);
		});
	}

	#[test]
	fn a_minter_reentering_with_the_same_credit_fails_already_claimed() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			register_collection(ItemSelection::Contract(CONTRACT));

			// The selector claims the same credit mid-selection, as a reentrant minter
			// contract would. The credit is spent before the selector runs, so the nested
			// claim fails and the outer claim still mints exactly once.
			SelectorReentry::set(&Some(ReentrantClaim {
				claimant: ALICE,
				kind: ClaimantKind::Account,
				block: BLOCK,
				credit: [1u8; 32],
				leaf_index: 0,
				proof: proof_of(&awards, 0).into_inner(),
				collection: COLLECTION,
				mint_to: PURSE + 1,
			}));

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));

			assert_eq!(ReentryResult::get(), Some(Err(Error::<Test>::AlreadyClaimed.into())));
			assert_eq!(claimed_leaves(BLOCK), 1);
			assert_eq!(MintedInstances::get().len(), 1);
		});
	}

	#[test]
	fn a_minter_reentering_with_another_credit_loses_neither_claims_count() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			register_collection(ItemSelection::Contract(CONTRACT));

			// The selector claims a different credit of the same block mid-selection. The
			// claimed count is read after the selector returns, so the nested claim's
			// increment is not overwritten from a stale snapshot.
			SelectorReentry::set(&Some(ReentrantClaim {
				claimant: ALICE,
				kind: ClaimantKind::Account,
				block: BLOCK,
				credit: [3u8; 32],
				leaf_index: 2,
				proof: proof_of(&awards, 2).into_inner(),
				collection: COLLECTION,
				mint_to: PURSE + 1,
			}));

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));

			assert_eq!(ReentryResult::get(), Some(Ok(())));
			assert_eq!(claimed_leaves(BLOCK), 2);
			assert_eq!(MintedInstances::get().len(), 2);
			assert!(leaf_is_claimed(BLOCK, 0));
			assert!(leaf_is_claimed(BLOCK, 2));
		});
	}

	#[test]
	fn a_failing_contract_leaves_the_credit_unspent() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			register_collection(ItemSelection::Contract(CONTRACT));
			SelectorFails::set(&true);

			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				DispatchError::Other("SelectorFailed")
			);

			assert!(!leaf_is_claimed(BLOCK, 0));
			assert_eq!(claimed_leaves(BLOCK), 0);
			assert!(MintedInstances::get().is_empty());

			// The gate is the contract's to lift: once it stops failing, the credit claims.
			SelectorFails::set(&false);
			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
		});
	}

	#[test]
	fn try_state_holds_after_claims_and_catches_corrupted_accounting() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			assert_ok!(NftClaims::do_try_state());

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			assert_ok!(NftClaims::do_try_state());

			// More claimed leaves than the tree commits to is the corruption the check is for.
			ClaimedLeaves::<Test>::insert(BLOCK, BoundedVec::truncate_from(vec![0b1111u8]));
			assert!(NftClaims::do_try_state().is_err());
		});
	}

	#[test]
	fn try_state_catches_a_registration_that_outlived_its_collection() {
		new_test_ext().execute_with(|| {
			register_collection(ItemSelection::Random);
			assert_ok!(NftClaims::do_try_state());

			// What a runtime that left `OnCollectionDeleted` unwired would leave behind: a
			// registration naming a collection that no longer answers for an owner.
			CollectionMinters::<Test>::insert(
				COLLECTION + 1,
				CollectionMinter { owner: COLLECTION_OWNER, selection: ItemSelection::Random },
			);
			assert!(NftClaims::do_try_state().is_err());
		});
	}

	#[test]
	fn try_state_holds_once_a_tree_is_removed_and_catches_stranded_leaves() {
		new_test_ext().execute_with(|| {
			// A one-leaf tree, so the first claim is its last and removes it.
			let awards = vec![(AccountOrPerson::Account(ALICE), [1u8; 32])];
			let tree = tree_of(BLOCK, &awards);
			store_tree(&awards);

			assert_ok!(NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof_of(&awards, 0),
				COLLECTION,
				PURSE
			));
			// The claimed leaves outlive the tree, and their expiry entry stays with them, which
			// `try_state` accepts.
			assert!(!CreditTrees::<Test>::contains_key(BLOCK));
			assert!(TreeExpiries::<Test>::contains_key(
				ExpiryTimestamp::from(tree.timestamp),
				BLOCK
			));
			assert_ok!(NftClaims::do_try_state());

			// Without that entry no sweep reaches the bitmap, so it would sit there for good.
			TreeExpiries::<Test>::remove(ExpiryTimestamp::from(tree.timestamp), BLOCK);
			assert!(NftClaims::do_try_state().is_err());
		});
	}

	#[test]
	fn a_claim_refunds_the_selector_reservation_to_the_branch_taken() {
		use crate::weights::WeightInfo;
		use frame_support::dispatch::GetDispatchInfo;

		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);

			let proof = proof_of(&awards, 0);
			let charged_for = |claimant| {
				crate::Call::<Test>::claim {
					claimant,
					block: BLOCK,
					credit: [1u8; 32],
					leaf_index: 0,
					proof: proof.clone(),
					collection: COLLECTION,
					mint_to: PURSE,
				}
				.get_dispatch_info()
				.call_weight
			};
			// A successful claim mints, so it also pays for the mint's runtime hooks. Every claim
			// is charged the draining branch, which only the tree's last claim takes.
			let account_minted = <Test as Config>::WeightInfo::claim_account(proof.len() as u32)
				.saturating_add(MINT_HOOK_WEIGHT);
			let person_minted = <Test as Config>::WeightInfo::claim_person(proof.len() as u32)
				.saturating_add(MINT_HOOK_WEIGHT);
			let account_last = <Test as Config>::WeightInfo::claim_last_account(proof.len() as u32)
				.saturating_add(MINT_HOOK_WEIGHT);
			let person_last = <Test as Config>::WeightInfo::claim_last_person(proof.len() as u32)
				.saturating_add(MINT_HOOK_WEIGHT);

			// The random branch reserves no selector weight, so its refund covers only the
			// draining branch it did not take.
			assert_eq!(charged_for(ClaimantKind::Account), account_last);
			let post = NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof.clone(),
				COLLECTION,
				PURSE,
			)
			.expect("random-branch claim succeeds");
			assert_eq!(post.actual_weight, Some(account_minted));

			// The contract branch reserves the ceiling and pays what the selector consumed, which
			// is below it.
			register_collection(ItemSelection::Contract(CONTRACT));
			let charged = charged_for(ClaimantKind::Person);
			assert_eq!(charged, person_last.saturating_add(SELECTOR_MAX_WEIGHT));
			let post = NftClaims::claim(
				RuntimeOrigin::signed(PERSON),
				ClaimantKind::Person,
				BLOCK,
				[2u8; 32],
				1,
				proof_of(&awards, 1),
				COLLECTION,
				PURSE + 1,
			)
			.expect("contract-branch claim succeeds");
			assert_eq!(
				post.actual_weight,
				Some(person_minted.saturating_add(SELECTOR_CONSUMED_WEIGHT))
			);
			assert!(post.actual_weight.expect("set above").all_lt(charged));
		});
	}

	#[test]
	fn a_failed_claim_refunds_the_selector_reservation_to_the_branch() {
		use crate::weights::WeightInfo;
		use frame_support::dispatch::GetDispatchInfo;

		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			// The contract registration puts a refundable reservation on every charge below.
			register_collection(ItemSelection::Contract(CONTRACT));

			let proof = proof_of(&awards, 0);
			let charged_for = |claimant| {
				crate::Call::<Test>::claim {
					claimant,
					block: BLOCK,
					credit: [1u8; 32],
					leaf_index: 0,
					proof: proof.clone(),
					collection: COLLECTION,
					mint_to: PURSE,
				}
				.get_dispatch_info()
				.call_weight
			};
			let account_base = <Test as Config>::WeightInfo::claim_account(proof.len() as u32);
			let person_base = <Test as Config>::WeightInfo::claim_person(proof.len() as u32);

			// A failure before any selection refunds the whole reservation: a bad proof never
			// reaches a minter, so a failing claim cannot occupy the selector's block space.
			let err = NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				2,
				proof.clone(),
				COLLECTION,
				PURSE,
			)
			.expect_err("the wrong leaf index fails the proof");
			assert_eq!(err.error, Error::<Test>::InvalidProof.into());
			assert_eq!(err.post_info.actual_weight, Some(account_base));
			assert!(account_base.all_lt(charged_for(ClaimantKind::Account)));

			// A failing contract selection pays what the contract really burned before failing,
			// above the pre-selection floor and still below the reservation.
			SelectorFails::set(&true);
			let err = NftClaims::claim(
				RuntimeOrigin::signed(PERSON),
				ClaimantKind::Person,
				BLOCK,
				[2u8; 32],
				1,
				proof_of(&awards, 1),
				COLLECTION,
				PURSE + 1,
			)
			.expect_err("the contract selection fails");
			assert_eq!(err.error, DispatchError::Other("SelectorFailed"));
			let actual = err.post_info.actual_weight.expect("a failure refunds to a weight");
			assert_eq!(actual, person_base.saturating_add(SELECTOR_FAILED_WEIGHT));
			assert!(person_base.all_lt(actual));
			assert!(actual.all_lt(charged_for(ClaimantKind::Person)));

			// A contract that returns a deleted item ran to completion, so the claim charges
			// what it consumed, not the cheaper failed-call weight.
			SelectorFails::set(&false);
			SelectorItem::set(&1);
			MissingItems::set(&vec![(COLLECTION, 1)]);
			let err = NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof.clone(),
				COLLECTION,
				PURSE,
			)
			.expect_err("the selected item has no definition");
			assert_eq!(err.error, Error::<Test>::UnknownItem.into());
			let actual = err.post_info.actual_weight.expect("a failure refunds to a weight");
			assert_eq!(actual, account_base.saturating_add(SELECTOR_CONSUMED_WEIGHT));
			assert!(actual.all_lt(charged_for(ClaimantKind::Account)));
		});
	}

	/// The pallet enforces the selector's ceiling itself. A selection that reports more than the
	/// reservation is charged the reservation, on the success and the failure exit.
	#[test]
	fn a_selection_overreporting_weight_is_clamped_to_the_reservation() {
		use crate::weights::WeightInfo;

		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			register_collection(ItemSelection::Contract(CONTRACT));
			SelectorOverreports::set(&true);
			assert!(SELECTOR_MAX_WEIGHT.all_lt(SELECTOR_OVERREPORTED_WEIGHT));

			let proof = proof_of(&awards, 0);
			let account_base = <Test as Config>::WeightInfo::claim_account(proof.len() as u32);

			// The failure exit: the over-report is cut to the reservation.
			SelectorFails::set(&true);
			let err = NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof.clone(),
				COLLECTION,
				PURSE,
			)
			.expect_err("the contract selection fails");
			assert_eq!(
				err.post_info.actual_weight,
				Some(account_base.saturating_add(SELECTOR_MAX_WEIGHT))
			);

			// The success exit: the mint and its hooks are paid on top of the clamp.
			SelectorFails::set(&false);
			let post = NftClaims::claim(
				RuntimeOrigin::signed(ALICE),
				ClaimantKind::Account,
				BLOCK,
				[1u8; 32],
				0,
				proof,
				COLLECTION,
				PURSE,
			)
			.expect("the claim succeeds");
			assert_eq!(
				post.actual_weight,
				Some(
					account_base
						.saturating_add(SELECTOR_MAX_WEIGHT)
						.saturating_add(MINT_HOOK_WEIGHT)
				)
			);
		});
	}

	/// An ownership handover clears the registration through the owner-change hook, so an A to B
	/// to A round trip cannot reactivate it.
	#[test]
	fn an_ownership_round_trip_does_not_reactivate_a_registration() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			register_collection(ItemSelection::Contract(CONTRACT));

			// Scarcity hands the collection to a new owner and back, calling the hook on each
			// handover as `claim_collection_ownership` does.
			add_collection(COLLECTION, COLLECTION_OWNER + 1, 2);
			<crate::ClearCollectionMinter<Test> as indiv_pallet_scarcity::OnCollectionOwnerChanged>::on_collection_owner_changed(COLLECTION);
			add_collection(COLLECTION, COLLECTION_OWNER, 2);
			<crate::ClearCollectionMinter<Test> as indiv_pallet_scarcity::OnCollectionOwnerChanged>::on_collection_owner_changed(COLLECTION);

			// The registering owner holds the collection again, but the registration is gone: a
			// claim needs a fresh opt-in.
			assert_eq!(CollectionMinters::<Test>::get(COLLECTION), None);
			assert_claim_noop!(
				NftClaims::claim(
					RuntimeOrigin::signed(ALICE),
					ClaimantKind::Account,
					BLOCK,
					[1u8; 32],
					0,
					proof_of(&awards, 0),
					COLLECTION,
					PURSE
				),
				Error::<Test>::CollectionNotRegistered
			);
		});
	}

	/// The status of the credit at `leaf_index` of [`BLOCK`].
	fn status(leaf_index: u32) -> CreditStatus {
		let queries: CreditStatusQueries =
			vec![CreditStatusQuery { block: BLOCK, leaf_index }].try_into().unwrap();
		NftClaims::credit_statuses(queries)[0]
	}

	fn claim_leaf(awards: &[Award], leaf_index: u32) {
		let (claimant, credit) = &awards[leaf_index as usize];
		let (origin, kind) = match claimant {
			AccountOrPerson::Account(account) =>
				(RuntimeOrigin::signed(*account), ClaimantKind::Account),
			AccountOrPerson::Person(_) => (RuntimeOrigin::signed(PERSON), ClaimantKind::Person),
		};
		assert_ok!(NftClaims::claim(
			origin,
			kind,
			BLOCK,
			*credit,
			leaf_index,
			proof_of(awards, leaf_index),
			COLLECTION,
			PURSE + u64::from(leaf_index)
		));
	}

	#[test]
	fn credit_statuses_follow_a_credit_from_delivery_to_claim() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			assert_eq!(status(0), CreditStatus::NotStored);

			store_tree(&awards);
			let expires_at = due_at(tree_of(BLOCK, &awards).timestamp);
			assert_eq!(status(0), CreditStatus::Claimable { expires_at });
			assert_eq!(status(3), CreditStatus::LeafIndexOutOfBounds);

			claim_leaf(&awards, 0);
			assert_eq!(status(0), CreditStatus::Claimed);
			assert_eq!(status(1), CreditStatus::Claimable { expires_at });
		});
	}

	#[test]
	fn a_credit_stays_claimed_after_its_fully_claimed_tree_is_removed() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			for leaf_index in 0..3 {
				claim_leaf(&awards, leaf_index);
			}
			assert!(!CreditTrees::<Test>::contains_key(BLOCK));

			assert_eq!(status(2), CreditStatus::Claimed);
			let (claimant, credit) = &awards[2];
			assert!(nft_claims_events().contains(&Event::CreditClaimed {
				block: BLOCK,
				leaf: credit_leaf(claimant, credit),
				leaf_index: 2,
				collection: COLLECTION,
				item: 1,
				owner: PURSE + 2,
				instance: 3
			}));
		});
	}

	#[test]
	fn an_expired_credit_is_claimable_until_the_sweep_removes_its_tree() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			claim_leaf(&awards, 0);
			let timestamp = tree_of(BLOCK, &awards).timestamp;
			set_now(due_at(timestamp));

			assert_eq!(status(1), CreditStatus::Claimable { expires_at: due_at(timestamp) });

			assert_ok!(NftClaims::sweep_expired_trees(
				RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
				timestamp,
				1
			));
			assert_eq!(status(0), CreditStatus::NotStored);
			assert_eq!(status(1), CreditStatus::NotStored);
		});
	}

	#[test]
	fn credit_statuses_align_with_their_queries() {
		new_test_ext().execute_with(|| {
			let awards = awards();
			store_tree(&awards);
			claim_leaf(&awards, 1);
			let queries: CreditStatusQueries = vec![
				CreditStatusQuery { block: BLOCK, leaf_index: 1 },
				CreditStatusQuery { block: BLOCK + 1, leaf_index: 0 },
				CreditStatusQuery { block: BLOCK, leaf_index: 7 },
			]
			.try_into()
			.unwrap();

			assert_eq!(
				NftClaims::credit_statuses(queries),
				vec![
					CreditStatus::Claimed,
					CreditStatus::NotStored,
					CreditStatus::LeafIndexOutOfBounds
				]
			);
		});
	}

	/// Wallets batch up to 256 queries per call, as `docs/nft-minting.md` documents, so the test
	/// uses the literal bound rather than the constant.
	#[test]
	fn a_status_request_over_the_limit_does_not_decode() {
		let query = CreditStatusQuery { block: BLOCK, leaf_index: 0 };
		let full = vec![query; 256].encode();
		let oversized = vec![query; 257].encode();

		assert!(CreditStatusQueries::decode(&mut &full[..]).is_ok());
		assert!(CreditStatusQueries::decode(&mut &oversized[..]).is_err());
	}

	/// A credit's proof claims at its own leaf index and at no other, in every tree the mock
	/// accepts.
	///
	/// Fails today: `binary_merkle_tree::verify_proof` also accepts the proof of the last node of
	/// an odd layer at the index of its left neighbour, e.g. leaf 2 of 3 at index 1
	/// (individuality-formal IND-001).
	#[test]
	#[ignore = "claim accepts a proof at more than one leaf index (individuality-formal IND-001)"]
	fn a_proof_claims_only_at_its_own_leaf_index() {
		let max_leaf_count = new_test_ext().execute_with(MaxCreditsPerTree::get);
		for leaf_count in 1..=max_leaf_count {
			new_test_ext().execute_with(|| {
				let awards = (0..leaf_count)
					.map(|i| {
						let mut credit = [0u8; 32];
						credit[..4].copy_from_slice(&i.to_le_bytes());
						(AccountOrPerson::Account(ALICE), credit)
					})
					.collect::<Vec<_>>();
				store_tree(&awards);

				for (leaf, (_, credit)) in awards.iter().enumerate() {
					for leaf_index in (0..leaf_count).filter(|&index| index != leaf as u32) {
						assert_claim_noop!(
							NftClaims::claim(
								RuntimeOrigin::signed(ALICE),
								ClaimantKind::Account,
								BLOCK,
								*credit,
								leaf_index,
								proof_of(&awards, leaf as u32),
								COLLECTION,
								PURSE
							),
							Error::<Test>::InvalidProof
						);
					}
				}
			});
		}
	}
}

mod set_collection_minter {
	use super::*;
	use crate::{CollectionMinter, CollectionMinters, Error, Event, ItemSelection};
	use sp_core::H160;

	const OWNER: u64 = 50;
	const COLLECTION: u32 = 3;
	const CONTRACT: H160 = H160::repeat_byte(0xcd);

	#[test]
	fn the_owner_registers_and_withdraws_a_collection() {
		new_test_ext().execute_with(|| {
			add_collection(COLLECTION, OWNER, 2);

			let selection = ItemSelection::Contract(CONTRACT);
			assert_ok!(NftClaims::set_collection_minter(
				RuntimeOrigin::signed(OWNER),
				COLLECTION,
				Some(selection)
			));
			assert_eq!(
				CollectionMinters::<Test>::get(COLLECTION),
				Some(CollectionMinter { owner: OWNER, selection })
			);

			assert_ok!(NftClaims::set_collection_minter(
				RuntimeOrigin::signed(OWNER),
				COLLECTION,
				None
			));
			assert_eq!(CollectionMinters::<Test>::get(COLLECTION), None);

			assert_eq!(
				nft_claims_events(),
				vec![
					Event::CollectionMinterSet {
						collection: COLLECTION,
						selection: Some(selection)
					},
					Event::CollectionMinterSet { collection: COLLECTION, selection: None },
				]
			);
		});
	}

	#[test]
	fn only_the_owner_registers() {
		new_test_ext().execute_with(|| {
			add_collection(COLLECTION, OWNER, 2);

			assert_noop!(
				NftClaims::set_collection_minter(
					RuntimeOrigin::signed(OWNER + 1),
					COLLECTION,
					Some(ItemSelection::Random)
				),
				Error::<Test>::NotCollectionOwner
			);
			assert_eq!(CollectionMinters::<Test>::get(COLLECTION), None);
		});
	}

	#[test]
	fn an_unknown_collection_cannot_be_registered() {
		new_test_ext().execute_with(|| {
			assert_noop!(
				NftClaims::set_collection_minter(
					RuntimeOrigin::signed(OWNER),
					COLLECTION,
					Some(ItemSelection::Random)
				),
				Error::<Test>::UnknownCollection
			);
			assert_noop!(
				NftClaims::set_collection_minter(RuntimeOrigin::signed(OWNER), COLLECTION, None),
				Error::<Test>::UnknownCollection
			);
		});
	}

	#[test]
	fn deleting_a_collection_clears_its_registration() {
		new_test_ext().execute_with(|| {
			add_collection(COLLECTION, OWNER, 2);
			assert_ok!(NftClaims::set_collection_minter(
				RuntimeOrigin::signed(OWNER),
				COLLECTION,
				Some(ItemSelection::Random)
			));

			// Scarcity calls the deletion hook when the collection is deleted, so no
			// registration outlives the collection it names and none can be stranded.
			<crate::ClearCollectionMinter<Test> as indiv_pallet_scarcity::OnCollectionDeleted>::on_collection_deleted(
				COLLECTION,
			);
			assert_eq!(CollectionMinters::<Test>::get(COLLECTION), None);
		});
	}
	#[test]
	fn an_address_without_code_cannot_be_registered_as_a_minter() {
		new_test_ext().execute_with(|| {
			add_collection(COLLECTION, OWNER, 2);
			ContractValid::set(&false);

			assert_noop!(
				NftClaims::set_collection_minter(
					RuntimeOrigin::signed(OWNER),
					COLLECTION,
					Some(ItemSelection::Contract(CONTRACT))
				),
				sp_runtime::DispatchError::Other("NotAContract")
			);
			assert_eq!(CollectionMinters::<Test>::get(COLLECTION), None);

			// Only a contract selection is validated: the random one names no contract.
			assert_ok!(NftClaims::set_collection_minter(
				RuntimeOrigin::signed(OWNER),
				COLLECTION,
				Some(ItemSelection::Random)
			));
		});
	}
}

mod expiry {
	use super::*;
	use crate::{AuthorizeInvalidity, PendingTreeDeletions, TreeExpiries};
	use frame_support::pallet_prelude::{
		InvalidTransaction, TransactionSource, TransactionValidityError,
	};
	use indiv_support::credit_trees::oldest_expiry;

	/// The timestamp the mock's `tree(10)` commits to, which is the oldest any test here files.
	const TIMESTAMP: u32 = 1_010;

	fn sweep(oldest: u32) -> frame_support::dispatch::DispatchResultWithPostInfo {
		NftClaims::sweep_expired_trees(
			RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
			oldest,
			1,
		)
	}

	/// The timestamp the next sweep starts at.
	fn oldest_filed() -> Option<u32> {
		oldest_expiry::<TreeExpiries<Test>, CreditTreeBlock>()
	}

	#[test]
	fn a_received_tree_is_filed_under_its_timestamp() {
		new_test_ext().execute_with(|| {
			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 10)])
			));

			assert!(TreeExpiries::<Test>::contains_key(ExpiryTimestamp::from(TIMESTAMP), 10));
			assert_eq!(oldest_filed(), Some(TIMESTAMP));
		});
	}

	#[test]
	fn a_tree_that_arrives_past_its_deadline_is_not_stored() {
		new_test_ext().execute_with(|| {
			// The tree of block 10 is timestamped 1010, so its deadline is one TTL later.
			set_now(due_at(TIMESTAMP));

			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![replay(10)])
			));

			assert!(!CreditTrees::<Test>::contains_key(10));
			assert_eq!(oldest_filed(), None);
			assert_eq!(
				nft_claims_events(),
				vec![
					Event::CreditTreeStale { block: 10 },
					Event::CreditTreesReceived { count: 1, stored: bounded_vec![] },
				]
			);
		});
	}

	#[test]
	fn a_tree_of_more_leaves_than_the_bitmap_holds_is_not_stored() {
		new_test_ext().execute_with(|| {
			// The mock's trees commit to three leaves.
			MaxCreditsPerTree::set(&2);

			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 10)])
			));

			assert!(!CreditTrees::<Test>::contains_key(10));
			assert_eq!(
				nft_claims_events(),
				vec![
					Event::CreditTreeOversized { block: 10 },
					Event::CreditTreesReceived { count: 1, stored: bounded_vec![] },
				]
			);
		});
	}

	#[test]
	fn a_tree_one_second_short_of_its_deadline_is_still_stored() {
		new_test_ext().execute_with(|| {
			set_now(due_at(TIMESTAMP) - 1);

			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![replay(10)])
			));

			assert_eq!(CreditTrees::<Test>::get(10), Some(tree(10)));
		});
	}

	#[test]
	fn a_sweep_removes_the_due_trees_and_queues_their_deletion() {
		new_test_ext().execute_with(|| {
			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 10)])
			));
			set_now(due_at(TIMESTAMP));
			System::reset_events();

			assert_ok!(sweep(TIMESTAMP));

			assert!(!CreditTrees::<Test>::contains_key(10));
			assert_eq!(oldest_filed(), None);
			assert_eq!(PendingTreeDeletions::<Test>::get().to_vec(), vec![10]);
			assert!(nft_claims_events().contains(&Event::CreditTreesExpired { count: 1 }));
		});
	}

	#[test]
	fn a_sweep_stops_at_the_first_tree_that_is_not_due() {
		new_test_ext().execute_with(|| {
			// Block 11's tree is timestamped one second after block 10's, so its deadline is one
			// second later as well.
			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 10), update(1, 11)])
			));
			set_now(due_at(TIMESTAMP));

			let post = sweep(TIMESTAMP).expect("the sweep goes through");

			assert_eq!(
				post.actual_weight,
				Some(<MockWeightInfo as crate::WeightInfo>::sweep_expired_trees(1)),
			);
			assert!(!CreditTrees::<Test>::contains_key(10));
			assert!(CreditTrees::<Test>::contains_key(11), "the tree that is not due stays");
			assert_eq!(oldest_filed(), Some(TIMESTAMP + 1));
			assert_eq!(PendingTreeDeletions::<Test>::get().to_vec(), vec![10]);
		});
	}

	#[test]
	fn more_due_trees_than_one_sweep_removes_take_several() {
		new_test_ext().execute_with(|| {
			// Three trees against a `MaxTreeDeletionsPerMessage` of two.
			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 10), update(1, 11), update(2, 12)])
			));
			set_now(due_at(TIMESTAMP + 2));

			let post = sweep(TIMESTAMP).expect("the first sweep goes through");
			assert_eq!(
				post.actual_weight,
				Some(<MockWeightInfo as crate::WeightInfo>::sweep_expired_trees(2)),
			);
			assert_eq!(oldest_filed(), Some(TIMESTAMP + 2), "the sweep is up to the third tree");

			let post = sweep(TIMESTAMP + 2).expect("the second sweep goes through");
			assert_eq!(
				post.actual_weight,
				Some(<MockWeightInfo as crate::WeightInfo>::sweep_expired_trees(1)),
			);
			assert_eq!(CreditTrees::<Test>::iter().count(), 0);
			assert_eq!(oldest_filed(), None);
		});
	}

	#[test]
	fn a_tree_that_arrives_out_of_order_is_swept_first() {
		new_test_ext().execute_with(|| {
			// A later block's tree first, then an earlier one, as an out-of-order delivery gives.
			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 11)])
			));
			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![replay(10)])
			));

			assert_eq!(oldest_filed(), Some(TIMESTAMP), "the sweep starts at the earlier tree");

			set_now(due_at(TIMESTAMP));
			assert_ok!(sweep(TIMESTAMP));

			assert!(!CreditTrees::<Test>::contains_key(10));
			assert!(CreditTrees::<Test>::contains_key(11), "the tree that is not due stays");
		});
	}

	#[test]
	fn the_offchain_worker_submits_one_sweep_per_block() {
		new_test_ext().execute_with(|| {
			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 10)])
			));
			set_now(due_at(TIMESTAMP));

			run_offchain_worker(5);
			run_offchain_worker(6);

			// The discriminator is the submitting block, so the sweeps of two blocks differ while
			// no sweep has been included. `oldest` alone cannot tell them apart, and a repeated
			// encoding gives a hash the pool has banned.
			assert_eq!(
				submitted_calls(),
				vec![
					RuntimeCall::NftClaims(crate::Call::sweep_expired_trees {
						oldest: TIMESTAMP,
						discriminator: 5
					}),
					RuntimeCall::NftClaims(crate::Call::sweep_expired_trees {
						oldest: TIMESTAMP,
						discriminator: 6
					}),
				]
			);
		});
	}

	#[test]
	fn a_sweep_is_authorized_only_for_the_oldest_filed_timestamp() {
		new_test_ext().execute_with(|| {
			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_trees(
					TransactionSource::Local,
					&TIMESTAMP
				),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
					AuthorizeInvalidity::NothingToSweep as u8
				))),
				"nothing is filed",
			);

			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 10), update(1, 11)])
			));

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_trees(
					TransactionSource::Local,
					&TIMESTAMP
				),
				Err(InvalidTransaction::Future.into()),
				"the oldest tree's deadline has not passed",
			);

			set_now(due_at(TIMESTAMP));
			assert!(crate::Pallet::<Test>::authorize_sweep_expired_trees(
				TransactionSource::Local,
				&TIMESTAMP
			)
			.is_ok());

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_trees(
					TransactionSource::Local,
					&(TIMESTAMP + 1)
				),
				Err(InvalidTransaction::Future.into()),
				"a timestamp the sweep has not reached",
			);

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_trees(
					TransactionSource::Local,
					&(TIMESTAMP - 1)
				),
				Err(InvalidTransaction::Stale.into()),
				"a timestamp the sweep is past",
			);
		});
	}

	#[test]
	fn a_sweep_from_an_external_source_is_rejected() {
		new_test_ext().execute_with(|| {
			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![update(0, 10)])
			));
			set_now(due_at(TIMESTAMP));

			assert_eq!(
				crate::Pallet::<Test>::authorize_sweep_expired_trees(
					TransactionSource::External,
					&TIMESTAMP
				),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
					AuthorizeInvalidity::TransactionNotLocal as u8
				))),
			);
		});
	}
}

mod deletions {
	use super::*;
	use crate::{AuthorizeInvalidity, PendingTreeDeletions};
	use codec::Encode;
	use frame_support::pallet_prelude::{
		InvalidTransaction, TransactionSource, TransactionValidityError,
	};

	fn send(front: CreditTreeBlock) -> frame_support::dispatch::DispatchResultWithPostInfo {
		NftClaims::send_tree_deletions(
			RuntimeOrigin::from(frame_system::RawOrigin::Authorized),
			front,
			1,
		)
	}

	fn queue(blocks: Vec<CreditTreeBlock>) {
		PendingTreeDeletions::<Test>::put(
			BoundedVec::try_from(blocks).expect("fits MaxQueuedTreeDeletions"),
		);
	}

	#[test]
	fn a_send_carries_a_messages_worth_and_leaves_the_rest_queued() {
		new_test_ext().execute_with(|| {
			// Three blocks against a `MaxTreeDeletionsPerMessage` of two.
			queue(vec![10, 11, 12]);

			assert_ok!(send(10));

			assert_eq!(last_sent_deletions(), vec![10, 11]);
			assert_eq!(PendingTreeDeletions::<Test>::get().to_vec(), vec![12]);
			assert!(nft_claims_events().contains(&Event::TreeDeletionsSent {
				blocks: BoundedVec::truncate_from(vec![10, 11])
			}));
		});
	}

	#[test]
	fn a_failed_send_keeps_the_queue_for_the_next_cycle() {
		new_test_ext().execute_with(|| {
			queue(vec![10]);
			fail_deletion_xcms(true);

			assert_ok!(send(10));

			assert_eq!(PendingTreeDeletions::<Test>::get().to_vec(), vec![10]);
			assert!(nft_claims_events().contains(&Event::TreeDeletionSendFailed));
			assert!(sent_deletion_xcms().is_empty());
		});
	}

	#[test]
	fn a_full_queue_drops_the_deletions_it_has_no_room_for_and_reports_them_together() {
		new_test_ext().execute_with(|| {
			// One slot short of `MaxQueuedTreeDeletions`. One sweep cannot fill the queue that far,
			// but a stalled delivery leaves it in this state.
			queue(vec![1, 2, 3]);

			crate::Pallet::<Test>::queue_tree_deletions(&[5, 6]);

			// The last slot took the first block, so only the second one is dropped.
			assert_eq!(PendingTreeDeletions::<Test>::get().to_vec(), vec![1, 2, 3, 5]);
			assert!(nft_claims_events().contains(&Event::TreeDeletionsDropped {
				blocks: BoundedVec::truncate_from(vec![6])
			}));

			// A queue with no room left drops every block of the call.
			crate::Pallet::<Test>::queue_tree_deletions(&[7, 8]);

			assert_eq!(PendingTreeDeletions::<Test>::get().to_vec(), vec![1, 2, 3, 5]);
			assert!(nft_claims_events().contains(&Event::TreeDeletionsDropped {
				blocks: BoundedVec::truncate_from(vec![7, 8])
			}));

			// One event per call, whatever a call drops.
			assert_eq!(
				nft_claims_events()
					.iter()
					.filter(|event| matches!(event, Event::TreeDeletionsDropped { .. }))
					.count(),
				2
			);
		});
	}

	#[test]
	fn the_offchain_worker_names_the_front_it_sends() {
		new_test_ext().execute_with(|| {
			// Three blocks against a `MaxTreeDeletionsPerMessage` of two, so one send leaves a
			// second front to send.
			queue(vec![10, 11, 12]);

			run_offchain_worker(5);
			// The send of the first front goes through, which leaves block 12 at the front.
			assert_ok!(send(10));
			run_offchain_worker(6);

			// Both submissions sit in one retry window and differ in `front` alone. That gives the
			// second a hash the pool has not banned.
			assert_eq!(
				submitted_calls(),
				vec![
					RuntimeCall::NftClaims(crate::Call::send_tree_deletions {
						front: 10,
						discriminator: 0
					}),
					RuntimeCall::NftClaims(crate::Call::send_tree_deletions {
						front: 12,
						discriminator: 0
					}),
				]
			);
		});
	}

	#[test]
	fn a_send_is_authorized_only_while_something_is_queued() {
		new_test_ext().execute_with(|| {
			assert_eq!(
				crate::Pallet::<Test>::authorize_send_tree_deletions(TransactionSource::Local, &10),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
					AuthorizeInvalidity::NoQueuedTreeDeletions as u8
				))),
				"nothing is queued",
			);

			queue(vec![10, 11]);
			let validity =
				crate::Pallet::<Test>::authorize_send_tree_deletions(TransactionSource::Local, &10)
					.expect("the queue has a front to send")
					.0;
			assert_eq!(
				validity.provides,
				vec![("nft-claims:send-tree-deletions", 10u32).encode()],
				"the tag is the front of the queue, so a send that goes through frees the next one",
			);

			assert_eq!(
				crate::Pallet::<Test>::authorize_send_tree_deletions(TransactionSource::Local, &11),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Stale)),
				"block 11 is queued but is not the front, so only the send naming 10 authorizes",
			);

			assert_eq!(
				crate::Pallet::<Test>::authorize_send_tree_deletions(
					TransactionSource::External,
					&10
				),
				Err(TransactionValidityError::Invalid(InvalidTransaction::Custom(
					AuthorizeInvalidity::TransactionNotLocal as u8
				))),
			);
		});
	}
}

mod migration {
	use super::*;
	use crate::{
		migration::{
			v1::{ClaimedCounts, ClaimedCredits},
			MigrateV0ToV1,
		},
		ClaimedLeaves,
	};
	use frame_support::traits::{GetStorageVersion, OnRuntimeUpgrade, StorageVersion};
	use indiv_support::credit_trees::NftClaimCreditLeaf;

	/// Whether the tree of `block` is filed for expiry under the timestamp it commits to.
	fn filed(block: CreditTreeBlock) -> bool {
		TreeExpiries::<Test>::contains_key(ExpiryTimestamp::from(tree(block).timestamp), block)
	}

	/// Stores the tree of `block` the way a chain running the old code left it: the tree alone,
	/// with no expiry entry and with `claimed` of its leaves recorded by hash.
	fn store_old_tree(block: CreditTreeBlock, claimed: u32) {
		CreditTrees::<Test>::insert(block, tree(block));
		for index in 0..claimed {
			ClaimedCredits::<Test>::insert(block, NftClaimCreditLeaf([index as u8; 32]), ());
		}
		ClaimedCounts::<Test>::insert(block, claimed);
	}

	fn migrate() {
		StorageVersion::new(0).put::<NftClaims>();
		<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();
	}

	#[test]
	fn the_migration_files_an_unclaimed_tree_under_its_timestamp() {
		new_test_ext().execute_with(|| {
			store_old_tree(10, 0);

			migrate();

			assert_eq!(CreditTrees::<Test>::get(10), Some(tree(10)));
			assert!(filed(10));
			assert!(!ClaimedLeaves::<Test>::contains_key(10), "no leaf of it was claimed");
			assert_eq!(NftClaims::on_chain_storage_version(), 1);
		});
	}

	#[test]
	fn the_migration_settles_a_partly_claimed_tree() {
		new_test_ext().execute_with(|| {
			// One of the three leaves was claimed, under a hash that names no leaf index.
			store_old_tree(10, 1);

			migrate();

			assert_eq!(CreditTrees::<Test>::get(10), None, "the tree is removed as claimed");
			assert_eq!(
				ClaimedLeaves::<Test>::get(10).into_inner(),
				vec![0b111u8],
				"every leaf of it counts as spent"
			);
			assert!(filed(10), "the sweep drops the bitmap");
			assert_eq!(PendingTreeDeletions::<Test>::get().into_inner(), vec![10]);
		});
	}

	#[test]
	fn a_settled_tree_cannot_be_claimed_after_a_replay() {
		new_test_ext().execute_with(|| {
			store_old_tree(10, 1);
			migrate();

			assert_ok!(NftClaims::receive_credit_trees(
				game_chain_origin(),
				batch(vec![replay(10)])
			));

			assert_eq!(CreditTrees::<Test>::get(10), Some(tree(10)));
			for leaf_index in 0..tree(10).leaf_count {
				assert!(
					NftClaims::leaf_is_claimed(&ClaimedLeaves::<Test>::get(10), leaf_index),
					"a replayed tree must mint nothing"
				);
			}
		});
	}

	#[test]
	fn the_migration_removes_a_tree_that_outgrew_the_credit_bound() {
		new_test_ext().execute_with(|| {
			let mut oversized = tree(10);
			oversized.leaf_count = MaxCreditsPerTree::get() + 1;
			CreditTrees::<Test>::insert(10, oversized);

			migrate();

			assert_eq!(CreditTrees::<Test>::get(10), None);
			assert!(!filed(10), "nothing is left to sweep");
			assert!(!ClaimedLeaves::<Test>::contains_key(10), "no bitmap covers its leaves");
			assert_eq!(PendingTreeDeletions::<Test>::get().into_inner(), vec![10]);
		});
	}

	#[test]
	fn the_migration_clears_the_records_the_bitmap_replaces() {
		new_test_ext().execute_with(|| {
			store_old_tree(10, 2);
			store_old_tree(11, 0);

			migrate();

			assert_eq!(ClaimedCredits::<Test>::iter().count(), 0);
			assert_eq!(ClaimedCounts::<Test>::iter().count(), 0);
		});
	}

	#[test]
	fn the_version_gate_keeps_the_migration_from_running_twice() {
		new_test_ext().execute_with(|| {
			store_old_tree(10, 0);
			migrate();

			// A tree of the shape the migration files, stored after it ran. Only a second run
			// files this one, and the version gate is what stops that.
			store_old_tree(11, 0);
			<MigrateV0ToV1<Test> as OnRuntimeUpgrade>::on_runtime_upgrade();

			assert!(!filed(11), "the version gate must keep the migration from running twice");
		});
	}
}
