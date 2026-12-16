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

//! Resources-origin transaction extension.

use crate::{
	types::{MembershipCollection, NotificationReference, ProofOf},
	weights::WeightInfo as _,
	Config, Origin, Pallet,
};
use codec::{Decode, DecodeWithMemTracking, Encode};
use core::fmt;
use frame_support::{
	ensure,
	pallet_prelude::TransactionSource,
	traits::{Get, IsSubType, OriginTrait, UnixTime},
	weights::Weight,
	CloneNoBound, DefaultNoBound, EqNoBound, PartialEqNoBound,
};
use indiv_pallet_people::PEOPLE_MEMBER_IDENTIFIER;
use indiv_pallet_people_lite::LITE_PEOPLE_MEMBER_IDENTIFIER;
use indiv_support::{
	traits::{MembershipProver, RevisionIndex, RingIndex},
	tx_priority,
};
use scale_info::TypeInfo;
use sp_crypto_hashing::twox_64;
use sp_runtime::{
	traits::{DispatchInfoOf, TransactionExtension, ValidateResult, Verify},
	transaction_validity::{InvalidTransaction, TransactionValidityError, ValidTransaction},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Custom invalidity reasons for the `AsResources` transaction extension.
#[repr(u8)]
pub enum CustomValidity {
	/// The notification period is outside the accepted current window.
	InvalidNotificationPeriod = 220,
	/// The notification sequence is above the collection-specific slot limit.
	InvalidNotificationSequence = 221,
	/// The requested demotion is not currently valid.
	InvalidPersonDemotion = 223,
	/// The requested notification cleanup is not currently valid.
	InvalidExpiredNotificationCleanup = 224,
	/// The alias or account is already registered for a notification slot.
	NotificationRegistrationConflict = 225,
	/// The statement store period is outside the accepted current window.
	InvalidStmtStorePeriod = 226,
	/// The statement store sequence is above the collection-specific slot limit.
	InvalidStmtStoreSequence = 227,
	/// The statement store slot entry was written at the current timestamp.
	StmtStoreReplacementTooEarly = 228,
	/// The requested expired statement store cleanup is not currently valid.
	InvalidExpiredStmtStoreCleanup = 229,
	/// The long-term storage period is outside the accepted current/grace window.
	InvalidLongTermStoragePeriod = 230,
	/// The long-term storage alias has already been used in this period.
	LongTermStorageAliasAlreadySpent = 231,
	/// The long-term storage counter is out of range.
	InvalidLongTermStorageCounter = 232,
	/// The long-term storage period has not expired yet (for cleanup).
	LongTermStoragePeriodNotExpired = 233,
	/// There are no long-term storage aliases to clear for the period.
	NothingToClearForLongTermStoragePeriod = 234,
	/// The statement store slot already has an entry for this period.
	StmtStoreSlotAlreadyClaimed = 235,
	/// No statement store allowance entry exists for the alias in this period.
	StmtStoreEntryNotFound = 236,
	/// The replacement signature was not made by the account holding the slot.
	StmtStoreReplacementBadSignature = 237,
	/// The statement account already holds the statement store slot.
	StmtStoreReplacementSameAccount = 238,
	/// The `since` witness in the call differs from the timestamp recorded in the slot entry.
	StmtStoreReplacementSinceMismatch = 239,
}

impl From<CustomValidity> for TransactionValidityError {
	fn from(e: CustomValidity) -> Self {
		InvalidTransaction::Custom(e as u8).into()
	}
}

/// Information required to dispatch the notification registration call as an anonymous alias.
#[derive(
	Encode, Decode, TypeInfo, EqNoBound, CloneNoBound, PartialEqNoBound, DecodeWithMemTracking,
)]
#[scale_info(skip_type_params(T))]
pub enum AsResourcesInfo<T: Config> {
	/// Validate the notification registration proof for the anonymous alias.
	///
	/// This variant can only be used with
	/// `Call::set_notification_statement_account_for_sequence`.
	///
	/// Proof construction:
	/// - the proof must be valid for the people member collection (`PEOPLE_MEMBER_IDENTIFIER`),
	/// - `ring_index` must point to the ring used to create the proof,
	/// - `revision` must be the ring revision the proof was built against,
	/// - the proof context is derived on-chain from the call payload using
	///   `Pallet::<T>::notification_context(reference)`,
	/// - the proof message must be `blake2_256(scale_encode(inherited_implication))`.
	///
	/// See [`AsResourcesInfo::RegisterNotificationForCollection`] for the collection-aware form.
	RegisterNotificationWithProof(ProofOf<T>, RingIndex, RevisionIndex),
	/// Validate a notification registration proof for a member collection.
	///
	/// This variant can only be used with
	/// `Call::set_notification_statement_account_for_sequence`.
	///
	/// Proof construction:
	/// - `collection` selects which member collection the proof targets:
	///   [`MembershipCollection::People`] uses `PEOPLE_MEMBER_IDENTIFIER`,
	///   [`MembershipCollection::LitePeople`] uses `LITE_PEOPLE_MEMBER_IDENTIFIER`,
	/// - `ring_index` must point to the ring used to create the proof,
	/// - `revision` must be the ring revision the proof was built against,
	/// - the proof context is derived on-chain from the call payload using
	///   `Pallet::<T>::notification_context(reference)`,
	/// - the proof message must be `blake2_256(scale_encode(inherited_implication))`.
	RegisterNotificationForCollection(ProofOf<T>, RingIndex, RevisionIndex, MembershipCollection),
	/// Validate a statement store allowance claim proof for a member collection.
	///
	/// This variant can only be used with `Call::set_statement_store_account`.
	///
	/// Proof construction:
	/// - `collection` selects which member collection the proof targets:
	///   [`MembershipCollection::People`] uses `PEOPLE_MEMBER_IDENTIFIER`,
	///   [`MembershipCollection::LitePeople`] uses `LITE_PEOPLE_MEMBER_IDENTIFIER`,
	/// - `ring_index` must point to the ring used to create the proof,
	/// - `revision` must be the ring revision the proof was built against,
	/// - the proof context is derived on-chain from the call payload using
	///   `Pallet::<T>::stmt_store_slot_context(period, seq)`,
	/// - the proof message must be `blake2_256(scale_encode(inherited_implication))`.
	RegisterStatementStoreAllowance(ProofOf<T>, RingIndex, RevisionIndex, MembershipCollection),
	/// Validate a long-term storage claim proof for a member collection.
	///
	/// This variant can only be used with `Call::claim_long_term_storage`.
	///
	/// Proof construction:
	/// - `collection` selects which member collection the proof targets:
	///   [`MembershipCollection::People`] uses `PEOPLE_MEMBER_IDENTIFIER`,
	///   [`MembershipCollection::LitePeople`] uses `LITE_PEOPLE_MEMBER_IDENTIFIER`,
	/// - `ring_index` must point to the ring used to create the proof,
	/// - `revision` must be the ring revision the proof was built against; any revision still
	///   retained within the grace window is accepted, so a proof remains valid across ring
	///   revisions as long as the corresponding old root has not yet expired,
	/// - the proof context is derived on-chain from the call payload using
	///   `Pallet::<T>::long_term_storage_context(period, counter)`,
	/// - the proof message must be `blake2_256(scale_encode(inherited_implication))`.
	ClaimLongTermStorage(ProofOf<T>, RingIndex, RevisionIndex, MembershipCollection),
	/// Validate the signature of the statement account that holds a statement store slot.
	///
	/// This variant can only be used with `Call::replace_statement_store_account`.
	///
	/// Signature construction:
	/// - the signer is the account recorded in the slot's `StatementStoreAllowances` entry,
	/// - the signed bytes are `blake2_256(scale_encode(inherited_implication))`, the payload
	///   `pallet_verify_signature` checks. The implication contains the call, so the signature
	///   covers the call's `since`.
	///
	/// Validation fails with `StmtStoreReplacementSinceMismatch` when the call's `since` differs
	/// from the timestamp recorded in the entry, and with `StmtStoreReplacementTooEarly` while
	/// the current timestamp equals `since`, so submit after a later block.
	ReplaceStatementStoreAccount(T::OffchainSignature),
}

/// Extension to validate the proofs and signatures that authorize the resources pallet's
/// anonymous calls and transmute the origin into the matching `resources::Origin` variant.
#[derive(
	Encode,
	Decode,
	TypeInfo,
	EqNoBound,
	CloneNoBound,
	PartialEqNoBound,
	DefaultNoBound,
	DecodeWithMemTracking,
)]
#[scale_info(skip_type_params(T))]
pub struct AsResources<T: Config>(Option<AsResourcesInfo<T>>);

impl<T: Config> fmt::Debug for AsResources<T> {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "AsResources")
	}
}

impl<T: Config> AsResources<T> {
	pub fn new(explicit: Option<AsResourcesInfo<T>>) -> Self {
		Self(explicit)
	}
}

impl<T: Config> AsResources<T> {
	fn validate_notification(
		origin: <T as frame_system::Config>::RuntimeOrigin,
		call: &<T as frame_system::Config>::RuntimeCall,
		inherited_implication: &impl Encode,
		proof: &ProofOf<T>,
		ring_index: RingIndex,
		revision: RevisionIndex,
		collection: &MembershipCollection,
	) -> ValidateResult<(), <T as frame_system::Config>::RuntimeCall> {
		ensure!(
			matches!(origin.as_system_ref(), Some(frame_system::RawOrigin::None)),
			InvalidTransaction::BadSigner
		);

		let Some(crate::Call::<T>::set_notification_statement_account_for_sequence {
			reference,
			account_id,
		}) = call.is_sub_type()
		else {
			return Err(InvalidTransaction::Call.into());
		};

		Pallet::<T>::validate_notification_period(reference.period)
			.map_err(|_| CustomValidity::InvalidNotificationPeriod)?;

		match collection {
			MembershipCollection::People => Pallet::<T>::validate_notification_seq(reference.seq),
			MembershipCollection::LitePeople =>
				Pallet::<T>::validate_lite_notification_seq(reference.seq),
		}
		.map_err(|_| CustomValidity::InvalidNotificationSequence)?;

		let context = Pallet::<T>::notification_context(NotificationReference {
			period: reference.period,
			seq: reference.seq,
		});
		let msg = inherited_implication.using_encoded(sp_io::hashing::blake2_256);

		let identifier = match collection {
			MembershipCollection::People => *PEOPLE_MEMBER_IDENTIFIER,
			MembershipCollection::LitePeople => *LITE_PEOPLE_MEMBER_IDENTIFIER,
		};

		let validated_ca = T::MemberService::verify_membership(
			&identifier,
			proof,
			ring_index,
			revision,
			context,
			&msg[..],
		)
		.map_err(|_| InvalidTransaction::BadProof)?;

		Pallet::<T>::validate_notification_registration(validated_ca.alias, account_id)
			.map_err(|_| CustomValidity::NotificationRegistrationConflict)?;

		// Deduplicate by the notification slot itself so a user cannot queue many
		// unsigned variants for the same `(alias, period, seq)` by only changing the
		// statement account.
		let provides = twox_64(&("notification-slot", validated_ca.alias, context).encode());
		let validity = ValidTransaction::with_tag_prefix("Res:Notification")
			.and_provides(provides)
			.priority(tx_priority::USER_DEFAULT);

		let local_origin = Origin::NotificationAlias(validated_ca.alias);
		let mut origin = origin;
		origin.set_caller_from(local_origin);

		Ok((validity.into(), (), origin))
	}

	fn validate_stmt_store_slot(
		origin: <T as frame_system::Config>::RuntimeOrigin,
		call: &<T as frame_system::Config>::RuntimeCall,
		inherited_implication: &impl Encode,
		proof: &ProofOf<T>,
		ring_index: RingIndex,
		revision: RevisionIndex,
		collection: &MembershipCollection,
	) -> ValidateResult<(), <T as frame_system::Config>::RuntimeCall> {
		ensure!(
			matches!(origin.as_system_ref(), Some(frame_system::RawOrigin::None)),
			InvalidTransaction::BadSigner
		);

		let Some(crate::Call::<T>::set_statement_store_account { period, seq, target_account: _ }) =
			call.is_sub_type()
		else {
			return Err(InvalidTransaction::Call.into());
		};

		let current_period =
			Pallet::<T>::stmt_store_period_from_timestamp(T::Clock::now().as_secs());
		ensure!(*period == current_period, CustomValidity::InvalidStmtStorePeriod);

		let (identifier, seq_limit) = match collection {
			MembershipCollection::People =>
				(*PEOPLE_MEMBER_IDENTIFIER, T::StmtStoreSlotsPerPeriod::get()),
			MembershipCollection::LitePeople =>
				(*LITE_PEOPLE_MEMBER_IDENTIFIER, T::LiteStmtStoreSlotsPerPeriod::get()),
		};
		ensure!(*seq < seq_limit, CustomValidity::InvalidStmtStoreSequence);

		let context = Pallet::<T>::stmt_store_slot_context(*period, *seq);
		let msg = inherited_implication.using_encoded(sp_io::hashing::blake2_256);

		let validated_ca = T::MemberService::verify_membership(
			&identifier,
			proof,
			ring_index,
			revision,
			context,
			&msg[..],
		)
		.map_err(|_| InvalidTransaction::BadProof)?;

		let alias = validated_ca.alias;
		let period_key = indiv_support::utils::BigEndianU32::from(*period);

		ensure!(
			!crate::StatementStoreAllowances::<T>::contains_key(period_key, alias),
			CustomValidity::StmtStoreSlotAlreadyClaimed
		);

		// Deduplicate by (alias, period, seq) so a user cannot queue many unsigned variants
		// for the same slot by only changing the target account.
		let provides = twox_64(&("stmt-store-slot", alias, context).encode());
		let validity = ValidTransaction::with_tag_prefix("Res:StmtStoreSlot")
			.and_provides(provides)
			.priority(tx_priority::USER_DEFAULT);

		let local_origin = Origin::StmtStoreAlias(alias);
		let mut origin = origin;
		origin.set_caller_from(local_origin);

		Ok((validity.into(), (), origin))
	}

	fn validate_stmt_store_replacement(
		origin: <T as frame_system::Config>::RuntimeOrigin,
		call: &<T as frame_system::Config>::RuntimeCall,
		inherited_implication: &impl Encode,
		signature: &T::OffchainSignature,
	) -> ValidateResult<(), <T as frame_system::Config>::RuntimeCall> {
		ensure!(
			matches!(origin.as_system_ref(), Some(frame_system::RawOrigin::None)),
			InvalidTransaction::BadSigner
		);

		let Some(crate::Call::<T>::replace_statement_store_account {
			period,
			alias,
			new_account,
			since,
		}) = call.is_sub_type()
		else {
			return Err(InvalidTransaction::Call.into());
		};

		let now = T::Clock::now().as_secs();
		let current_period = Pallet::<T>::stmt_store_period_from_timestamp(now);
		ensure!(*period == current_period, CustomValidity::InvalidStmtStorePeriod);

		let period_key = indiv_support::utils::BigEndianU32::from(*period);
		let existing = crate::StatementStoreAllowances::<T>::get(period_key, alias)
			.ok_or(CustomValidity::StmtStoreEntryNotFound)?;
		ensure!(
			existing.account_id != *new_account,
			CustomValidity::StmtStoreReplacementSameAccount
		);
		ensure!(existing.since == *since, CustomValidity::StmtStoreReplacementSinceMismatch);
		ensure!(now > existing.since, CustomValidity::StmtStoreReplacementTooEarly);

		let msg = inherited_implication.using_encoded(sp_io::hashing::blake2_256);
		ensure!(
			signature.verify(&msg[..], &existing.account_id),
			CustomValidity::StmtStoreReplacementBadSignature
		);

		// The proof claim uses the same tag, so the pool holds one transaction per slot.
		let context = Pallet::<T>::stmt_store_slot_context(*period, existing.seq);
		let provides = twox_64(&("stmt-store-slot", alias, context).encode());
		let validity = ValidTransaction::with_tag_prefix("Res:StmtStoreSlot")
			.and_provides(provides)
			.priority(tx_priority::USER_DEFAULT);

		let local_origin = Origin::StmtStoreHolder(*alias);
		let mut origin = origin;
		origin.set_caller_from(local_origin);

		Ok((validity.into(), (), origin))
	}

	fn validate_long_term_storage_claim(
		origin: <T as frame_system::Config>::RuntimeOrigin,
		call: &<T as frame_system::Config>::RuntimeCall,
		inherited_implication: &impl Encode,
		proof: &ProofOf<T>,
		ring_index: RingIndex,
		revision: RevisionIndex,
		collection: &MembershipCollection,
	) -> ValidateResult<(), <T as frame_system::Config>::RuntimeCall> {
		ensure!(
			matches!(origin.as_system_ref(), Some(frame_system::RawOrigin::None)),
			InvalidTransaction::BadSigner
		);

		let Some(crate::Call::<T>::claim_long_term_storage { period, counter, account_id: _ }) =
			call.is_sub_type()
		else {
			return Err(InvalidTransaction::Call.into());
		};

		ensure!(
			Pallet::<T>::is_accepted_long_term_storage_period(*period),
			CustomValidity::InvalidLongTermStoragePeriod
		);
		ensure!(
			*counter < <T as crate::Config>::LongTermStorageClaimsPerPeriod::get(),
			CustomValidity::InvalidLongTermStorageCounter
		);
		let context = Pallet::<T>::long_term_storage_context(*period, *counter);
		let msg = inherited_implication.using_encoded(sp_io::hashing::blake2_256);

		let identifier = match collection {
			MembershipCollection::People => *PEOPLE_MEMBER_IDENTIFIER,
			MembershipCollection::LitePeople => *LITE_PEOPLE_MEMBER_IDENTIFIER,
		};

		let validated_ca = T::MemberService::verify_membership(
			&identifier,
			proof,
			ring_index,
			revision,
			context,
			&msg[..],
		)
		.map_err(|_| InvalidTransaction::BadProof)?;

		ensure!(
			!crate::SpentLongTermStorageAliases::<T>::contains_key(
				indiv_support::utils::BigEndianU32::from(*period),
				validated_ca.alias
			),
			CustomValidity::LongTermStorageAliasAlreadySpent
		);

		let provides = twox_64(&("lts-claim", validated_ca.alias, context).encode());
		let validity = ValidTransaction::with_tag_prefix("Res:LongTermStorage")
			.and_provides(provides)
			.priority(tx_priority::USER_DEFAULT);

		let local_origin = Origin::LongTermStorageClaim(validated_ca.alias, *collection);
		let mut origin = origin;
		origin.set_caller_from(local_origin);

		Ok((validity.into(), (), origin))
	}
}

impl<T: Config> TransactionExtension<<T as frame_system::Config>::RuntimeCall> for AsResources<T> {
	const IDENTIFIER: &'static str = "AsResources";
	type Implicit = ();
	type Val = ();
	type Pre = ();

	fn weight(&self, _call: &<T as frame_system::Config>::RuntimeCall) -> Weight {
		match self.0 {
			Some(AsResourcesInfo::RegisterNotificationWithProof(..)) =>
				<T as Config>::WeightInfo::as_register_with_proof_tx_ext(),
			Some(AsResourcesInfo::RegisterNotificationForCollection(..)) =>
				<T as Config>::WeightInfo::as_register_for_collection_tx_ext(),
			Some(AsResourcesInfo::RegisterStatementStoreAllowance(..)) =>
				<T as Config>::WeightInfo::as_stmt_store_allowance_tx_ext(),
			Some(AsResourcesInfo::ReplaceStatementStoreAccount(..)) =>
				<T as Config>::WeightInfo::as_replace_stmt_store_account_tx_ext(),
			Some(AsResourcesInfo::ClaimLongTermStorage(..)) =>
				<T as Config>::WeightInfo::claim_long_term_storage_tx_ext(),
			None => Weight::zero(),
		}
	}

	fn validate(
		&self,
		origin: <T as frame_system::Config>::RuntimeOrigin,
		call: &<T as frame_system::Config>::RuntimeCall,
		_info: &DispatchInfoOf<<T as frame_system::Config>::RuntimeCall>,
		_len: usize,
		_self_implicit: Self::Implicit,
		inherited_implication: &impl Encode,
		_source: TransactionSource,
	) -> ValidateResult<Self::Val, <T as frame_system::Config>::RuntimeCall> {
		match &self.0 {
			Some(AsResourcesInfo::RegisterNotificationWithProof(proof, ring_index, revision)) =>
				Self::validate_notification(
					origin,
					call,
					inherited_implication,
					proof,
					*ring_index,
					*revision,
					&MembershipCollection::People,
				),
			Some(AsResourcesInfo::RegisterNotificationForCollection(
				proof,
				ring_index,
				revision,
				collection,
			)) => Self::validate_notification(
				origin,
				call,
				inherited_implication,
				proof,
				*ring_index,
				*revision,
				collection,
			),
			Some(AsResourcesInfo::RegisterStatementStoreAllowance(
				proof,
				ring_index,
				revision,
				collection,
			)) => Self::validate_stmt_store_slot(
				origin,
				call,
				inherited_implication,
				proof,
				*ring_index,
				*revision,
				collection,
			),
			Some(AsResourcesInfo::ReplaceStatementStoreAccount(signature)) =>
				Self::validate_stmt_store_replacement(
					origin,
					call,
					inherited_implication,
					signature,
				),
			Some(AsResourcesInfo::ClaimLongTermStorage(
				proof,
				ring_index,
				revision,
				collection,
			)) => Self::validate_long_term_storage_claim(
				origin,
				call,
				inherited_implication,
				proof,
				*ring_index,
				*revision,
				collection,
			),
			// Extension not in use by this transaction: pass through with default validity. The
			// effective priority comes from whichever extension authorizes the call.
			None => Ok((ValidTransaction::default(), (), origin)),
		}
	}

	fn prepare(
		self,
		_val: Self::Val,
		_origin: &<T as frame_system::Config>::RuntimeOrigin,
		_call: &<T as frame_system::Config>::RuntimeCall,
		_info: &DispatchInfoOf<<T as frame_system::Config>::RuntimeCall>,
		_len: usize,
	) -> Result<Self::Pre, TransactionValidityError> {
		Ok(())
	}
}
