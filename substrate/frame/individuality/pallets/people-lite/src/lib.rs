// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Substrate.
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

//! People lite.
//!
//! Warning: This pallet must be configured with some spam prevention mechanism.
//! The spam prevention mechanism must limit how many calls the origins
//! `LitePerson` and `LiteAlias` can do.
//! The recommended approach is to use pallet-origin-restriction.
//!
//! ## Lite people cap
//!
//! The pallet registers at most `MaxLitePeople` lite people. The cap applies to attested
//! registrations ([`Call::attest`]) and paid registrations ([`Call::register_with_fee`]).
//!
//! ## Paid registration throttling
//!
//! From `PaidRegistrationThreshold` lite people on, the pallet accepts at most
//! `PaidRegistrationsPerPeriod` paid registrations per `PaidRegistrationPeriod` seconds. Attested
//! registrations count towards the threshold but are not throttled, since governance bounds them
//! through attestation allowances. A zero `PaidRegistrationPeriod` disables the throttling.

#![cfg_attr(not(feature = "std"), no_std)]
#![allow(clippy::borrowed_box)]
extern crate alloc;
use alloc::{boxed::Box, vec, vec::Vec};
use codec::Encode;
use frame_support::{
	dispatch::{CachedCall, DispatchResultWithPostInfo, PostDispatchInfo},
	traits::{
		fungible::{Inspect, Mutate},
		tokens::Preservation,
		IsSubType, UnixTime,
	},
	PalletId,
};
use indiv_support::{
	context::personhood,
	traits::{
		Alias, AppendOnlyMembers, CommunicationIdentifier, ConsumerRegistrar, Context,
		ContextualAlias, CountedMembers, Identifier, MembershipProver, RevisedContextualAlias,
		RingExponent, RingMode, PEOPLE_LITE_IDENTIFIER,
	},
	tx_priority,
};
use sp_runtime::{
	traits::{AccountIdConversion, Dispatchable, IdentifyAccount, Verify},
	SaturatedConversion, Saturating,
};
use types::{
	CryptoOf, LiteConsumerRegistrationParamsOf, LitePersonInfo, LitePersonInfoOf, MemberOf,
	PaidRegistrationWindow, ProofOf, RecognitionMethod, SignatureOf,
};
use verifiable::GenerateVerifiable;

#[cfg(feature = "runtime-benchmarks")]
pub mod benchmarking;
pub mod extension;
pub mod migration;
pub mod types;
pub mod weights;

#[cfg(test)]
mod mock;
#[cfg(test)]
mod tests;

pub use extension::{PeopleLiteAuth, PeopleLiteAuthData};
pub use pallet::*;
pub use weights::WeightInfo;

#[frame_support::pallet]
pub mod pallet {
	use super::*;
	use frame_support::{
		pallet_prelude::*,
		traits::{Contains, EnsureOriginWithArg},
	};
	use frame_system::pallet_prelude::*;

	pub const MSG_PREFIX: &[u8; 30] = b"pop:people-lite:register using";
	/// Fixed-width namespaced storage identifier for the lite people collection.
	pub use indiv_support::traits::PEOPLE_LITE_IDENTIFIER as LITE_PEOPLE_MEMBER_IDENTIFIER;

	const STORAGE_VERSION: StorageVersion = StorageVersion::new(1);

	#[pallet::pallet]
	#[pallet::storage_version(STORAGE_VERSION)]
	pub struct Pallet<T>(_);

	/// Native balance used to pay the lite-person registration fee.
	pub type BalanceOf<T> =
		<<T as Config>::Currency as Inspect<<T as frame_system::Config>::AccountId>>::Balance;

	#[pallet::hooks]
	impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {
		fn integrity_test() {
			assert!(
				T::LiteOnboardingSize::get() <= T::LiteRingExponent::get().ring_capacity(),
				"LiteOnboardingSize must not exceed the lite ring capacity"
			);
		}
	}

	#[pallet::config]
	pub trait Config:
		frame_system::Config<
		RuntimeOrigin: From<Origin<Self>> + OriginTrait<PalletsOrigin: TryInto<Origin<Self>>>,
		RuntimeCall: IsSubType<Call<Self>> + Dispatchable<PostInfo = PostDispatchInfo>,
	>
	{
		/// Weight information for extrinsics in this pallet.
		type WeightInfo: WeightInfo;

		/// Native currency used to collect the lite-person registration fee.
		type Currency: Mutate<Self::AccountId>;

		/// Account identifier used to derive the account that receives registration fees.
		#[pallet::constant]
		type PotId: Get<PalletId>;

		/// Fee required to register as a lite person without device attestation.
		///
		/// The getter can use a dynamic parameter or future pricing adapter without changing this
		/// pallet.
		type RegistrationFee: Get<BalanceOf<Self>>;

		/// Maximum number of lite people, attested as well as paid.
		///
		/// Lowering it below the number of lite people removes no lite person.
		type MaxLitePeople: Get<u32>;

		/// Clock that defines the paid registration periods.
		type Clock: UnixTime;

		/// Number of lite people from which paid registrations are throttled.
		type PaidRegistrationThreshold: Get<u32>;

		/// Length of a paid registration period in seconds.
		///
		/// Zero disables the throttling. A change can reset the current period's count.
		type PaidRegistrationPeriod: Get<u32>;

		/// Number of paid registrations accepted per period once the threshold is reached.
		///
		/// Zero stops paid registrations beyond the threshold.
		type PaidRegistrationsPerPeriod: Get<u32>;

		/// Runtime-wide network suffix used to derive product contexts.
		type Suffix: Get<indiv_support::context::ProductContextNetworkSuffix>;

		/// The origin that can issue quotas to verifiers.
		type AttestationAllowanceManager: EnsureOrigin<Self::RuntimeOrigin>;

		/// Service handling lite people member collection lifecycle.
		type MemberService: AppendOnlyMembers
			+ MembershipProver<
				Crypto: GenerateVerifiable<
					Proof: Send + Sync + DecodeWithMemTracking,
					Signature: Send + Sync + DecodeWithMemTracking,
					Member: DecodeWithMemTracking,
				>,
			>;

		/// Owner location for the lite people collection.
		type CollectionOwner: Get<<Self::MemberService as AppendOnlyMembers>::Location>;

		/// Ring exponent used for the lite people collection.
		#[pallet::constant]
		type LiteRingExponent: Get<RingExponent>;

		/// Onboarding size used when creating the lite people collection.
		#[pallet::constant]
		type LiteOnboardingSize: Get<u32>;

		/// Signature generated by lite people and used by verifiers to claim attestations on their
		/// behalf.
		type AttestationSignature: Verify<Signer: IdentifyAccount<AccountId = Self::AccountId>>
			+ Parameter;

		/// Lite personhood consumer service. Lite people can be automatically registered when
		/// attested.
		type LiteConsumerRegistrar: ConsumerRegistrar<Self::AccountId, Error: Into<DispatchError>>;

		/// List of contexts a lite person may set up account aliases in.
		///
		/// It limits the contexts the `LiteAlias` origin can dispatch in.
		type AccountContexts: Contains<Context>;

		/// A set of helper functions for benchmarking.
		///
		/// The default configuration `()` uses the `SR25519` signature schema.
		#[cfg(feature = "runtime-benchmarks")]
		type BenchmarkHelper: BenchmarkHelper<Self::AccountId, Self::AttestationSignature>;
	}

	#[pallet::origin]
	#[derive(
		CloneNoBound,
		PartialEqNoBound,
		EqNoBound,
		DebugNoBound,
		Encode,
		Decode,
		MaxEncodedLen,
		TypeInfo,
		DecodeWithMemTracking,
	)]
	#[scale_info(skip_type_params(T))]
	pub enum Origin<T: Config> {
		/// A person litely recognized.
		LitePerson(T::AccountId),
		/// A privacy-preserving lite alias.
		LiteAlias(RevisedContextualAlias),
	}

	/// Registered lite people.
	///
	/// The counter gives the number of lite people for the cap and the throttling.
	#[pallet::storage]
	pub type LitePeople<T: Config> =
		CountedStorageMap<_, Blake2_128Concat, T::AccountId, LitePersonInfoOf<T>>;

	/// Conversion of a lite contextual alias to an account ID.
	#[pallet::storage]
	pub type AliasToAccount<T: Config> =
		StorageMap<_, Blake2_128Concat, ContextualAlias, T::AccountId, OptionQuery>;

	/// Conversion of an account ID to a lite contextual alias.
	#[pallet::storage]
	pub type AccountToAlias<T: Config> =
		StorageMap<_, Blake2_128Concat, T::AccountId, RevisedContextualAlias, OptionQuery>;

	/// Paid registrations accepted in the latest throttled period.
	///
	/// The pallet updates it only while the number of lite people is at or above
	/// `PaidRegistrationThreshold`. An entry from an earlier period counts as zero registrations.
	#[pallet::storage]
	pub type PaidRegistrations<T: Config> = StorageValue<_, PaidRegistrationWindow, ValueQuery>;

	/// Whether the lite people member collection has been created.
	#[pallet::storage]
	pub type LitePeopleCollectionCreated<T: Config> = StorageValue<_, bool, ValueQuery>;

	/// Number of attestations available to distribute for a verifier account id.
	#[pallet::storage]
	pub type AttestationAllowance<T: Config> =
		StorageMap<_, Blake2_128Concat, T::AccountId, u32, ValueQuery>;

	#[pallet::event]
	#[pallet::generate_deposit(pub(super) fn deposit_event)]
	pub enum Event<T: Config> {
		/// All attestation allowance has been removed for the verifier.
		AllAttestationAllowanceCleared { verifier: T::AccountId },
		/// Attestation allowance was increased for an account by `count` attestations.
		AttestationAllowanceIncreased { account: T::AccountId, count: u32 },
		/// A new lite person was registered through attestation.
		PersonAttested { candidate: T::AccountId, verifier: T::AccountId },
		/// A new lite person was registered by paying the registration fee.
		PersonRegisteredWithFee { candidate: T::AccountId },
		/// A lite person was registered as a consumer.
		ConsumerRegistered { account: T::AccountId },
		/// An alias-to-account mapping was set or updated.
		AliasAccountSet { alias: ContextualAlias, account: T::AccountId },
		/// An alias-to-account mapping was removed.
		AliasAccountUnset { alias: ContextualAlias, account: T::AccountId },
		/// The lite people member collection was created.
		CollectionCreated,
	}

	#[pallet::extra_constants]
	impl<T: Config> Pallet<T> {
		/// The account that receives non-refundable lite-person registration fees.
		pub fn lite_people_pot_id() -> T::AccountId {
			T::PotId::get().into_account_truncating()
		}

		/// The context used to authenticate lite people.
		pub fn auth_context() -> Context {
			indiv_support::context::build_product_context(
				indiv_support::context::personhood::PRODUCT_NAME,
				&T::Suffix::get(),
				indiv_support::context::personhood::PEOPLE_LITE_AUTH,
			)
		}

		/// The number of blocks of tolerance we allow for an alias setup transaction.
		pub fn account_setup_block_tolerance() -> BlockNumberFor<T> {
			600u32.into()
		}

		/// The personhood signing context on this network. An account signs this context
		/// followed by the message when it signs a message that is not a transaction; see
		/// [`Pallet::account_signing_payload`].
		#[pallet::constant_name(SigningContext)]
		pub fn signing_context() -> Context {
			indiv_support::context::signing_context(personhood::PRODUCT_NAME, &T::Suffix::get())
		}
	}

	#[pallet::error]
	pub enum Error<T> {
		/// No attestation allowance.
		NoAttestationAllowance,
		/// The signature created by the candidate's account is invalid.
		InvalidAttestationSignature,
		/// The signature created by the candidate's ring vrf key is invalid.
		InvalidProofOfOwnership,
		/// The candidate is already registered.
		AlreadyRegistered,
		/// The ring VRF key is already enrolled by another lite person.
		KeyAlreadyInUse,
		/// The account is already in use.
		AccountInUse,
		/// The alias <-> account mapping is already set and current.
		AliasAccountAlreadySet,
		/// The alias <-> account mapping is not set.
		AliasAccountNotSet,
		/// The requested alias setup block window is invalid for the current block.
		CallBlockOutOfRange,
		/// The alias context is invalid.
		InvalidAliasContext,
		/// The lite people member collection has not been initialized yet.
		LitePeopleCollectionNotCreated,
		/// The consumer registration account does not match the candidate.
		InvalidConsumerRegistrationAccount,
		/// The paid registrations allowed in the current period are used up.
		PaidRegistrationLimitReached,
		/// The number of lite people reached `MaxLitePeople`.
		TooManyLitePeople,
	}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		/// Grant some attestation allowance to an account so they can attest people.
		///
		/// The origin must be `AttestationAllowanceManager`.
		///
		/// - `account`: The account to grant attestations to.
		/// - `count`: The number of attestations to grant.
		#[pallet::call_index(0)]
		#[pallet::weight(<T as Config>::WeightInfo::increase_attestation_allowance())]
		pub fn increase_attestation_allowance(
			origin: OriginFor<T>,
			account: T::AccountId,
			count: u32,
		) -> DispatchResult {
			T::AttestationAllowanceManager::ensure_origin(origin)?;
			let mut available = AttestationAllowance::<T>::get(&account);
			available = available.saturating_add(count);
			AttestationAllowance::<T>::insert(&account, available);
			Self::deposit_event(Event::AttestationAllowanceIncreased { account, count });
			Ok(())
		}

		/// Clear all attestation allowance for an account.
		///
		/// The origin must be `AttestationAllowanceManager`.
		///
		/// - `account`: The account to remove all attestations from.
		#[pallet::call_index(1)]
		#[pallet::weight(<T as Config>::WeightInfo::clear_attestation_allowance())]
		pub fn clear_attestation_allowance(
			origin: OriginFor<T>,
			account: T::AccountId,
		) -> DispatchResult {
			T::AttestationAllowanceManager::ensure_origin(origin)?;
			AttestationAllowance::<T>::remove(&account);
			Self::deposit_event(Event::AllAttestationAllowanceCleared { verifier: account });

			Ok(())
		}

		/// Attest an account.
		///
		/// The origin must be signed by an account and have some attestation allowance left.
		///
		/// The authority will have to get two signatures from the user:
		/// - one created using their account key attesting to the ownership of the `candidate`
		///   account;
		/// - one created using their ring-vrf key attesting to the ownership of the `ring_vrf_key`
		///   key.
		///
		/// The registration message concatenates the bytes "pop:people-lite:register using", the
		/// encoded `candidate` account and the encoded `ring_vrf_key`. The ring VRF key signs this
		/// message. The account key signs [`Pallet::account_signing_payload`] of this message.
		///
		/// On success, this call:
		/// - stores lite registration data in `LitePeople`,
		/// - adds the user's ring VRF key to the lite member collection.
		///
		/// The lite member collection must already have been created (via the
		/// `migration::CreateLitePeopleCollection` runtime upgrade or
		/// [`Call::create_lite_people_collection`]).
		///
		/// - `candidate`: The candidate to be recognized as a lite person.
		/// - `candidate_signature`: The candidate's account signature over the registration message
		///   in the personhood signing context. It allows the attester to register the candidate.
		/// - `ring_vrf_key`: The ring VRF key to be associated with the lite person.
		/// - `ring_vrf_key_signature`: The ring VRF signature, provided by the candidate, to allow
		///   the attester to complete the registration process. This also prove the ownership of
		///   the ring VRF key by the candidate.
		/// - consumer_registration: Optional parameter which can contain the necessary information
		///   to forward a consumer registration request to the `LiteConsumerRegistrar` service. If
		///   present, it also contains the user's signature over the payload from
		///   [types::LiteConsumerRegistrationParams::signing_payload] in the personhood signing
		///   context.
		#[pallet::call_index(2)]
		#[pallet::weight({ if consumer_registration.is_some() {
			<T as Config>::WeightInfo::attest().saturating_add(<T as Config>::WeightInfo::register_lite_consumer())
		} else {
			<T as Config>::WeightInfo::attest()
		}})]
		pub fn attest(
			origin: OriginFor<T>,
			candidate: T::AccountId,
			candidate_signature: T::AttestationSignature,
			ring_vrf_key: MemberOf<T>,
			proof_of_ownership: SignatureOf<T>,
			consumer_registration: Option<LiteConsumerRegistrationParamsOf<T>>,
		) -> DispatchResultWithPostInfo {
			let verifier = ensure_signed(origin)?;
			ensure!(!LitePeople::<T>::contains_key(&candidate), Error::<T>::AlreadyRegistered);
			ensure!(!AccountToAlias::<T>::contains_key(&candidate), Error::<T>::AccountInUse);
			ensure!(
				T::MemberService::member_status(LITE_PEOPLE_MEMBER_IDENTIFIER, &ring_vrf_key)
					.is_none(),
				Error::<T>::KeyAlreadyInUse,
			);
			let available = AttestationAllowance::<T>::get(&verifier)
				.checked_sub(1)
				.ok_or(Error::<T>::NoAttestationAllowance)?;
			Self::ensure_lite_collection_created()?;
			Self::ensure_below_lite_people_cap()?;

			let msg = Self::registration_message(&candidate, &ring_vrf_key);
			ensure!(
				CryptoOf::<T>::verify_signature(&proof_of_ownership, &msg[..], &ring_vrf_key),
				Error::<T>::InvalidProofOfOwnership,
			);
			ensure!(
				candidate_signature.verify(&Self::account_signing_payload(&msg)[..], &candidate),
				Error::<T>::InvalidAttestationSignature,
			);

			if available > 0 {
				AttestationAllowance::<T>::insert(&verifier, available);
			} else {
				AttestationAllowance::<T>::remove(&verifier);
			}

			Self::insert_lite_person(
				&candidate,
				LitePersonInfo {
					ring_vrf_key,
					method: RecognitionMethod::UniqueDevice(verifier.clone()),
				},
			)?;
			Self::deposit_event(Event::PersonAttested { candidate, verifier: verifier.clone() });

			// If provided with additional params and signature to register as lite consumer,
			// forward the registration to the `ConsumerRegistrar` service.
			if let Some(params) = consumer_registration {
				Self::register_lite_consumer(params, &verifier)?;
			}

			Ok(Pays::No.into())
		}

		/// Register as a lite person by paying the configured native registration fee.
		///
		/// The origin must be the candidate's signed account. The candidate proves ownership of the
		/// `ring_vrf_key` by signing the same registration message used by [`Self::attest`].
		///
		/// On success, this call transfers the configured fee to the pallet pot, stores lite
		/// registration data in `LitePeople` and adds the ring VRF key to the lite member
		/// collection. The fee is not refunded.
		///
		/// Once the number of lite people reaches `PaidRegistrationThreshold`, the call fails with
		/// [`Error::PaidRegistrationLimitReached`] after `PaidRegistrationsPerPeriod` paid
		/// registrations in the current period.
		///
		/// The lite member collection must already have been created via the
		/// `migration::CreateLitePeopleCollection` runtime upgrade or
		/// [`Call::create_lite_people_collection`].
		///
		/// - `ring_vrf_key`: The ring VRF key to be associated with the lite person.
		/// - `proof_of_ownership`: The ring VRF signature proving ownership of `ring_vrf_key`.
		/// - `consumer_registration`: Optional parameters to register the candidate as a lite
		///   consumer. The request must contain a signature over the consumer payload in the
		///   personhood signing context, with the signed candidate account in both the account and
		///   verifier positions.
		#[pallet::call_index(3)]
		#[pallet::weight(if consumer_registration.is_some() {
			<T as Config>::WeightInfo::register_with_fee()
				.saturating_add(<T as Config>::WeightInfo::register_lite_consumer())
		} else {
			<T as Config>::WeightInfo::register_with_fee()
		})]
		pub fn register_with_fee(
			origin: OriginFor<T>,
			ring_vrf_key: MemberOf<T>,
			proof_of_ownership: SignatureOf<T>,
			consumer_registration: Option<LiteConsumerRegistrationParamsOf<T>>,
		) -> DispatchResult {
			let candidate = ensure_signed(origin)?;
			ensure!(!LitePeople::<T>::contains_key(&candidate), Error::<T>::AlreadyRegistered);
			ensure!(!AccountToAlias::<T>::contains_key(&candidate), Error::<T>::AccountInUse);
			ensure!(
				T::MemberService::member_status(LITE_PEOPLE_MEMBER_IDENTIFIER, &ring_vrf_key)
					.is_none(),
				Error::<T>::KeyAlreadyInUse,
			);
			if let Some(params) = &consumer_registration {
				ensure!(
					params.account == candidate,
					Error::<T>::InvalidConsumerRegistrationAccount
				);
			}
			Self::ensure_lite_collection_created()?;
			let count = Self::ensure_below_lite_people_cap()?;
			Self::throttle_paid_registration(count)?;

			let msg = Self::registration_message(&candidate, &ring_vrf_key);
			ensure!(
				CryptoOf::<T>::verify_signature(&proof_of_ownership, &msg[..], &ring_vrf_key),
				Error::<T>::InvalidProofOfOwnership,
			);
			let registration_fee = T::RegistrationFee::get();
			let transferred = T::Currency::transfer(
				&candidate,
				&Self::lite_people_pot_id(),
				registration_fee,
				Preservation::Preserve,
			)?;
			debug_assert_eq!(transferred, registration_fee);
			Self::insert_lite_person(
				&candidate,
				LitePersonInfo { ring_vrf_key, method: RecognitionMethod::Fee },
			)?;
			Self::deposit_event(Event::PersonRegisteredWithFee { candidate: candidate.clone() });

			if let Some(params) = consumer_registration {
				Self::register_lite_consumer(params, &candidate)?;
			}

			Ok(())
		}

		#[pallet::call_index(5)]
		#[pallet::weight(
			<T as Config>::WeightInfo::dispatch_as_signer()
			.saturating_add(call.get_dispatch_info().call_weight)
		)]
		pub fn dispatch_as_signer(
			mut origin: OriginFor<T>,
			call: Box<CachedCall<T::RuntimeCall>>,
		) -> DispatchResultWithPostInfo {
			let who = match origin.clone().into_caller().try_into() {
				Ok(Origin::LitePerson(account)) => account,
				_ => return Err(DispatchError::BadOrigin.into()),
			};

			origin.set_caller_from(frame_system::RawOrigin::Signed(who));

			call.dispatch(origin)
		}

		/// Set the account associated with a lite alias.
		///
		/// The call is valid from `valid_at_block` until
		/// `valid_at_block + account_setup_block_tolerance`.
		///
		/// This call is authorized through the `AsLiteAliasWithProof` variant of the
		/// `PeopleLiteAuth` transaction extension, which provides no nonce-based replay
		/// protection. Replay is only prevented for as long as the alias still points at the
		/// account this call sets. As soon as the alias is pointed at a different account (by
		/// another `set_alias_account`), this call becomes replayable again until its validity
		/// period elapses. Consequently, if 2 such transactions setting 2 different accounts have
		/// overlapping validity periods, they can be replayed against each other indefinitely for
		/// the duration of the overlap. To avoid this, the caller must not have 2 such
		/// transactions alive (within their validity period) at the same time.
		#[pallet::call_index(6)]
		#[pallet::weight(<T as Config>::WeightInfo::set_alias_account())]
		pub fn set_alias_account(
			origin: OriginFor<T>,
			account: T::AccountId,
			valid_at_block: BlockNumberFor<T>,
		) -> DispatchResultWithPostInfo {
			let rev_ca = EnsureRevisedLiteAlias::<T>::ensure_origin(origin)?;
			let current_block = frame_system::Pallet::<T>::block_number();
			let block_tolerance = Self::account_setup_block_tolerance();
			ensure!(
				valid_at_block <= current_block &&
					current_block <= valid_at_block.saturating_add(block_tolerance),
				Error::<T>::CallBlockOutOfRange
			);
			ensure!(
				T::AccountContexts::contains(&rev_ca.ca.context),
				Error::<T>::InvalidAliasContext
			);
			ensure!(!LitePeople::<T>::contains_key(&account), Error::<T>::AlreadyRegistered);

			let old_account = AliasToAccount::<T>::get(&rev_ca.ca);
			let old_rev_ca = old_account.as_ref().and_then(AccountToAlias::<T>::get);
			let needs_revision = old_rev_ca.is_some_and(|old_rev_ca| {
				old_rev_ca.ring != rev_ca.ring || old_rev_ca.revision < rev_ca.revision
			});

			ensure!(
				old_account.as_ref() != Some(&account) || needs_revision,
				Error::<T>::AliasAccountAlreadySet
			);

			match old_account.as_ref() {
				// No previous binding: create a new alias -> account mapping.
				None => {
					ensure!(!AccountToAlias::<T>::contains_key(&account), Error::<T>::AccountInUse);
					frame_system::Pallet::<T>::inc_sufficients(&account);
				},
				// Bound to a different account: swap the mapping and move sufficients.
				Some(old_account) if old_account != &account => {
					ensure!(!AccountToAlias::<T>::contains_key(&account), Error::<T>::AccountInUse);
					frame_system::Pallet::<T>::dec_sufficients(old_account);
					AccountToAlias::<T>::remove(old_account);
					frame_system::Pallet::<T>::inc_sufficients(&account);
				},
				// Same account: only the alias revision/ring is being refreshed.
				Some(_) => {},
			}

			AccountToAlias::<T>::insert(&account, &rev_ca);
			AliasToAccount::<T>::insert(&rev_ca.ca, &account);
			Self::deposit_event(Event::AliasAccountSet { alias: rev_ca.ca, account });

			if old_account.is_none() || needs_revision {
				Ok(Pays::No.into())
			} else {
				Ok(Pays::Yes.into())
			}
		}

		#[pallet::call_index(7)]
		#[pallet::weight(<T as Config>::WeightInfo::unset_alias_account())]
		pub fn unset_alias_account(origin: OriginFor<T>) -> DispatchResult {
			let rev_ca = EnsureRevisedLiteAlias::<T>::ensure_origin(origin)?;
			let account =
				AliasToAccount::<T>::take(&rev_ca.ca).ok_or(Error::<T>::AliasAccountNotSet)?;
			AccountToAlias::<T>::remove(&account);
			frame_system::Pallet::<T>::dec_sufficients(&account);
			Self::deposit_event(Event::AliasAccountUnset { alias: rev_ca.ca, account });
			Ok(())
		}

		/// Create the lite people collection.
		///
		/// This call is valid only if the collection doesn't exist yet. Once created,
		/// this call cannot be executed again.
		///
		/// The collection is created with a fixed configuration:
		/// - Owner: Configured via `CollectionOwner` type
		/// - Onboarding size: `LiteOnboardingSize`
		/// - Mode: `AppendOnly`
		/// - Ring size: `LiteRingExponent`
		#[pallet::call_index(8)]
		#[pallet::authorize(Pallet::<T>::authorize_create_lite_people_collection)]
		#[pallet::weight(<T as Config>::WeightInfo::create_lite_people_collection())]
		#[pallet::weight_of_authorize(<T as Config>::WeightInfo::authorize_create_lite_people_collection())]
		pub fn create_lite_people_collection(origin: OriginFor<T>) -> DispatchResult {
			ensure_authorized(origin)?;
			Self::do_create_lite_people_collection()
		}
	}

	#[pallet::view_functions]
	impl<T: Config> Pallet<T> {
		/// Returns the current value of [`Config::RegistrationFee`].
		pub fn get_registration_fee() -> BalanceOf<T> {
			T::RegistrationFee::get()
		}

		/// Returns the current value of [`Config::MaxLitePeople`].
		pub fn get_max_lite_people() -> u32 {
			T::MaxLitePeople::get()
		}

		/// Returns the current value of [`Config::PaidRegistrationThreshold`].
		pub fn get_paid_registration_threshold() -> u32 {
			T::PaidRegistrationThreshold::get()
		}

		/// Returns the current value of [`Config::PaidRegistrationPeriod`].
		pub fn get_paid_registration_period() -> u32 {
			T::PaidRegistrationPeriod::get()
		}

		/// Returns the current value of [`Config::PaidRegistrationsPerPeriod`].
		pub fn get_paid_registrations_per_period() -> u32 {
			T::PaidRegistrationsPerPeriod::get()
		}
	}

	impl<T: Config> Pallet<T> {
		/// Returns the bytes an account signs for `msg`: the personhood signing context followed by
		/// `msg`.
		pub fn account_signing_payload(msg: &[u8]) -> Vec<u8> {
			[&Self::signing_context()[..], msg].concat()
		}

		/// Creates the message a candidate signs to prove ownership of a ring VRF key.
		pub(crate) fn registration_message(
			candidate: &T::AccountId,
			ring_vrf_key: &MemberOf<T>,
		) -> Vec<u8> {
			candidate.using_encoded(|candidate_bytes| {
				ring_vrf_key.using_encoded(|key_bytes| {
					[&MSG_PREFIX[..], candidate_bytes, key_bytes].concat()
				})
			})
		}

		/// Validates that the lite people collection can be created.
		///
		/// Returns a valid transaction if the collection doesn't exist yet,
		/// or `InvalidTransaction::Call` if it already exists.
		pub fn authorize_create_lite_people_collection(
			_source: TransactionSource,
		) -> TransactionValidityWithRefund {
			if LitePeopleCollectionCreated::<T>::get() {
				return Err(InvalidTransaction::Call.into());
			}
			let validity = ValidTransaction::with_tag_prefix("pallet-people-lite")
				.and_provides("create_lite_people_collection")
				.priority(tx_priority::PROTOCOL_LIVENESS)
				.into();
			Ok((validity, Weight::zero()))
		}

		/// Register a lite person as a consumer by calling into the `LiteConsumerRegistrar`
		/// service.
		///
		/// This action requires user consent. The user signs [`Pallet::account_signing_payload`]
		/// of the payload from [types::LiteConsumerRegistrationParams::signing_payload].
		pub fn register_lite_consumer(
			params: LiteConsumerRegistrationParamsOf<T>,
			verifier: &T::AccountId,
		) -> DispatchResult {
			// Verify the candidate's signature for the consumer registration.
			ensure!(
				params.signature.verify(
					&Self::account_signing_payload(&params.signing_payload(verifier))[..],
					&params.account
				),
				Error::<T>::InvalidAttestationSignature,
			);
			let account = params.account.clone();
			T::LiteConsumerRegistrar::register_lite_consumer(params.account, params.identifier_key)
				.map_err(|e| e.into())?;
			Self::deposit_event(Event::ConsumerRegistered { account });
			Ok(())
		}

		/// Create the lite people collection and emit [`Event::CollectionCreated`].
		///
		/// Shared between the [`Call::create_lite_people_collection`] extrinsic and the
		/// [`migration::CreateLitePeopleCollection`] runtime upgrade.
		pub(crate) fn do_create_lite_people_collection() -> DispatchResult {
			T::MemberService::create_collection(
				T::CollectionOwner::get(),
				LITE_PEOPLE_MEMBER_IDENTIFIER,
				T::LiteOnboardingSize::get(),
				RingMode::AppendOnly,
				T::LiteRingExponent::get(),
				None,
			)?;
			LitePeopleCollectionCreated::<T>::put(true);
			Self::deposit_event(Event::<T>::CollectionCreated);
			Ok(())
		}

		/// Store `info` for `candidate` and add its ring VRF key to the lite member
		/// collection.
		///
		/// The caller must call [`Self::ensure_below_lite_people_cap`] first.
		fn insert_lite_person(
			candidate: &T::AccountId,
			info: LitePersonInfoOf<T>,
		) -> DispatchResult {
			LitePeople::<T>::insert(candidate, &info);
			T::MemberService::add_members(LITE_PEOPLE_MEMBER_IDENTIFIER, vec![info.ring_vrf_key])?;
			frame_system::Pallet::<T>::inc_sufficients(candidate);
			Ok(())
		}

		/// Ensure the lite people count is below `MaxLitePeople` and return the count.
		///
		/// Fails with [`Error::TooManyLitePeople`] otherwise. Registrations check it before the
		/// paid registration throttle, so a caller at the cap does not get a period error.
		fn ensure_below_lite_people_cap() -> Result<u32, DispatchError> {
			let count = LitePeople::<T>::count();
			ensure!(count < T::MaxLitePeople::get(), Error::<T>::TooManyLitePeople);
			Ok(count)
		}

		/// Record one paid registration in the current period once `count` lite people reach
		/// `PaidRegistrationThreshold`.
		///
		/// Fails with [`Error::PaidRegistrationLimitReached`] when the period has no registrations
		/// left.
		fn throttle_paid_registration(count: u32) -> DispatchResult {
			let period_length = T::PaidRegistrationPeriod::get();
			if period_length == 0 || count < T::PaidRegistrationThreshold::get() {
				return Ok(());
			}
			let period =
				(T::Clock::now().as_secs() / u64::from(period_length)).saturated_into::<u32>();
			let mut window = PaidRegistrations::<T>::get();
			if window.period != period {
				window = PaidRegistrationWindow { period, registrations: 0 };
			}
			ensure!(
				window.registrations < T::PaidRegistrationsPerPeriod::get(),
				Error::<T>::PaidRegistrationLimitReached
			);
			window.registrations.saturating_inc();
			PaidRegistrations::<T>::put(window);
			Ok(())
		}

		/// Ensure the lite people member collection was already created.
		pub(crate) fn ensure_lite_collection_created() -> DispatchResult {
			ensure!(
				LitePeopleCollectionCreated::<T>::get(),
				Error::<T>::LitePeopleCollectionNotCreated
			);
			Ok(())
		}
	}

	#[pallet::genesis_config]
	pub struct GenesisConfig<T: Config> {
		/// Whether to create the lite people collection at genesis.
		///
		/// Chains that start from genesis need this, since
		/// [`migration::CreateLitePeopleCollection`] only runs on an actual runtime upgrade.
		pub create_collection: bool,
		#[serde(skip)]
		pub _phantom: PhantomData<T>,
	}

	impl<T: Config> Default for GenesisConfig<T> {
		fn default() -> Self {
			Self { create_collection: false, _phantom: Default::default() }
		}
	}

	#[pallet::genesis_build]
	impl<T: Config> BuildGenesisConfig for GenesisConfig<T> {
		fn build(&self) {
			if self.create_collection {
				Pallet::<T>::do_create_lite_people_collection()
					.expect("couldn't create the lite people collection at genesis");
			}
		}
	}

	/// Guard to ensure that the given origin is a lite person. The account of the lite person is
	/// provided on success.
	pub struct EnsureLitePerson<T>(PhantomData<T>);
	impl<T: Config> EnsureOrigin<OriginFor<T>> for EnsureLitePerson<T> {
		type Success = T::AccountId;

		fn try_origin(o: OriginFor<T>) -> Result<Self::Success, OriginFor<T>> {
			match o.clone().into_caller().try_into() {
				Ok(Origin::LitePerson(account)) => Ok(account),
				_ => Err(o),
			}
		}

		#[cfg(feature = "runtime-benchmarks")]
		fn try_successful_origin() -> Result<OriginFor<T>, ()> {
			let who = frame_benchmarking::account::<T::AccountId>("successful_origin", 0, 0);
			Ok(Origin::LitePerson(who).into())
		}
	}

	/// Guard to ensure that the given origin is a revised lite alias.
	///
	/// The revised contextual alias is provided on success. The revision can be used to detect
	/// whether the alias binding may have become stale.
	pub struct EnsureRevisedLiteAlias<T>(PhantomData<T>);
	impl<T: Config> EnsureOrigin<OriginFor<T>> for EnsureRevisedLiteAlias<T> {
		type Success = RevisedContextualAlias;

		fn try_origin(o: OriginFor<T>) -> Result<Self::Success, OriginFor<T>> {
			match o.clone().into_caller().try_into() {
				Ok(Origin::LiteAlias(rev_ca)) => Ok(rev_ca),
				_ => Err(o),
			}
		}

		#[cfg(feature = "runtime-benchmarks")]
		fn try_successful_origin() -> Result<OriginFor<T>, ()> {
			Ok(Origin::LiteAlias(RevisedContextualAlias {
				revision: 0,
				ring: 0,
				ca: ContextualAlias { alias: [1; 32], context: [0; 32] },
			})
			.into())
		}
	}

	/// Guard yielding `(Alias, Identifier)` when the origin carries a lite-people proof matching
	/// the supplied context. The identifier is always `PEOPLE_LITE_IDENTIFIER`. Designed to be
	/// composed with `EnsurePersonalAliasInContextWithCollection` (people-multi) under
	/// `EitherOf` so a caller can admit either collection and learn which one authenticated.
	pub struct EnsureLiteAliasInContextWithCollection<T>(PhantomData<T>);
	impl<T: Config> EnsureOriginWithArg<OriginFor<T>, Context>
		for EnsureLiteAliasInContextWithCollection<T>
	{
		type Success = (Alias, Identifier);

		fn try_origin(o: OriginFor<T>, arg: &Context) -> Result<Self::Success, OriginFor<T>> {
			match o.clone().into_caller().try_into() {
				Ok(Origin::LiteAlias(rev_ca)) if &rev_ca.ca.context == arg =>
					Ok((rev_ca.ca.alias, *PEOPLE_LITE_IDENTIFIER)),
				_ => Err(o),
			}
		}

		#[cfg(feature = "runtime-benchmarks")]
		fn try_successful_origin(context: &Context) -> Result<OriginFor<T>, ()> {
			Ok(Origin::LiteAlias(RevisedContextualAlias {
				revision: 0,
				ring: 0,
				ca: ContextualAlias { alias: [1; 32], context: *context },
			})
			.into())
		}
	}

	/// Guard yielding the alias when the origin is a lite alias matching the supplied context.
	///
	/// This lets another pallet act on behalf of a lite person without learning who they are: the
	/// alias is unlinkable from the lite person's account.
	pub struct EnsureLiteAliasInContext<T>(PhantomData<T>);
	impl<T: Config> EnsureOriginWithArg<OriginFor<T>, Context> for EnsureLiteAliasInContext<T> {
		type Success = Alias;

		fn try_origin(o: OriginFor<T>, arg: &Context) -> Result<Self::Success, OriginFor<T>> {
			match o.clone().into_caller().try_into() {
				Ok(Origin::LiteAlias(rev_ca)) if &rev_ca.ca.context == arg => Ok(rev_ca.ca.alias),
				_ => Err(o),
			}
		}

		#[cfg(feature = "runtime-benchmarks")]
		fn try_successful_origin(context: &Context) -> Result<OriginFor<T>, ()> {
			Ok(Origin::LiteAlias(RevisedContextualAlias {
				revision: 0,
				ring: 0,
				ca: ContextualAlias { alias: [1; 32], context: *context },
			})
			.into())
		}
	}

	impl<T: Config> CountedMembers for EnsureLiteAliasInContextWithCollection<T> {
		fn active_count() -> u32 {
			T::MemberService::active_count(LITE_PEOPLE_MEMBER_IDENTIFIER)
		}

		#[cfg(feature = "runtime-benchmarks")]
		fn set_active_count(count: u32) {
			T::MemberService::set_active_count(LITE_PEOPLE_MEMBER_IDENTIFIER, count)
		}
	}

	#[cfg(feature = "runtime-benchmarks")]
	pub trait BenchmarkHelper<AccountId, Signature> {
		fn sign_message(message: &[u8]) -> (AccountId, Signature);

		/// Return an accepted context that exercises the runtime's worst-case allowlist path.
		fn worst_case_account_context(default: Context) -> Context {
			default
		}
	}
	#[cfg(feature = "runtime-benchmarks")]
	impl BenchmarkHelper<sp_runtime::AccountId32, sp_runtime::MultiSignature> for () {
		fn sign_message(message: &[u8]) -> (sp_runtime::AccountId32, sp_runtime::MultiSignature) {
			use sp_core::Pair;
			use sp_runtime::traits::IdentifyAccount;
			let entropy = [1u8; 32];
			let pair = sp_core::ed25519::Pair::from_seed(&entropy);
			let account = pair.public().into_account().into();
			let secret = ed25519_zebra::SigningKey::from(entropy);
			let signature = sp_core::ed25519::Signature::from_raw(secret.sign(message).into());
			(account, signature.into())
		}
	}
}
