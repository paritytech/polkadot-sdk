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

//! Coinage pallet benchmarks.

mod proof_cache;

use super::*;
use crate::extension::{AsCoinage, AsCoinageInfo};
use alloc::vec;
use frame_benchmarking::{account, v2::*, BenchmarkError};
use frame_support::{
	dispatch::{DispatchInfo, PostDispatchInfo},
	pallet_prelude::Authorize,
	traits::{
		fungible::{Inspect as _, Mutate as _},
		fungibles::{Mutate as _, MutateHold as _},
		Consideration, Get, UnixTime,
	},
	BoundedVec,
};
use frame_system::RawOrigin as SystemOrigin;
use sp_runtime::{
	traits::{
		AppendZerosInput, Bounded, DispatchTransaction, Dispatchable, One, SaturatedConversion,
	},
	transaction_validity::TransactionSource,
	Saturating, TokenError,
};
use verifiable::GenerateVerifiable;

type SecretOf<T> = <CryptoOf<T> as GenerateVerifiable>::Secret;
type ProofOf<T> = <CryptoOf<T> as GenerateVerifiable>::Proof;
type SignatureOf<T> = <CryptoOf<T> as GenerateVerifiable>::Signature;
type BoundedProofsOf<T> = BoundedVec<ProofOf<T>, <T as Config>::MaxConsolidation>;
type BoundedInputsOf<T> = BoundedVec<
	UnloadRecyclerInput<<T as Config>::MaxConsolidation>,
	<T as Config>::MaxConsolidation,
>;
type BoundedAliasesOf<T> = BoundedVec<Alias, <T as Config>::MaxConsolidation>;

struct MixedOutputScenario<T: Config> {
	aliases: BoundedAliasesOf<T>,
	alias_proofs: BoundedProofsOf<T>,
	input_value: Denomination,
	index: RingIndex,
	revision: RevisionIndex,
	dest: T::AccountId,
	external_asset_amount: FungiblesBalanceOf<T>,
	loaded_coins: BoundedVec<(Denomination, MemberOf<T>), T::MaxSplitOutputs>,
}

/// Common benchmark setup: set time, assets, fee conversion, and initialize chunks.
fn common_setup<T: Config>() {
	// Set a non-zero time (benchmarks run at genesis where time is 0)
	T::BenchmarkHelper::set_time(core::time::Duration::from_secs(3600));
	T::BenchmarkHelper::setup_assets();
	T::BenchmarkHelper::setup_fee_conversion();

	// Initialize chunks for ring-VRF operations via pallet-members.
	// Initializes both recycler and paid token ring exponents (or just one if they're equal).
	let recycler_exp = T::RecyclerRingExponent::get();
	let paid_exp = T::PaidUnloadTokenRingExponent::get();
	T::MemberService::initialize_chunks(recycler_exp);
	if paid_exp != recycler_exp {
		T::MemberService::initialize_chunks(paid_exp);
	}

	// `setup_assets` creates the instance, and with it the recycler collections.
	// Paid token collections are per period and created on demand, so pre-create
	// the current one to keep that cost out of the benchmarks.
	PaidTknManager::<T>::ensure_current_period_collection_exists()
		.expect("paid token collection creation should succeed");
}

/// The instance the benchmarks operate on.
///
/// `common_setup` creates it via `T::BenchmarkHelper::setup_assets()`. In the
/// `create_sufficient_instance` benchmark, the measured call creates it.
const INSTANCE_ID: InstanceId = 0;

/// The record of the instance the benchmarks operate on.
///
/// Any benchmark that performs `common_setup` first can call this to unwrap without noise.
fn instance<T: Config>() -> InstanceRecord<T> {
	Instances::<T>::get(INSTANCE_ID).expect("created by setup_assets in common_setup")
}

/// Underlying asset id helper for benchmarks.
fn asset_id<T: Config>() -> FungiblesAssetIdOf<T> {
	instance::<T>().asset_id
}

/// Asset unit helper for benchmarks.
fn asset_unit<T: Config>() -> FungiblesBalanceOf<T> {
	instance::<T>().asset_unit
}

/// Seed for the sponsored asset in benchmarks.
const SPONSORED_ASSET_SEED: u32 = 1_000_000;

/// A [`Config::SponsorOrigin`] origin and its account, the account is funded.
fn funded_sponsor<T: Config>() -> (<T as frame_system::Config>::RuntimeOrigin, T::AccountId) {
	let origin = T::SponsorOrigin::try_successful_origin().unwrap();
	let creator = T::SponsorOrigin::ensure_origin(origin.clone()).unwrap();
	T::InstanceCreationDeposit::ensure_successful(
		&creator,
		Pallet::<T>::instance_creation_footprint(),
	);
	// Native asset to touch the pallet account and the pot.
	let native_minimum = <T::NativeFungible as fungible::Inspect<_>>::minimum_balance();
	T::NativeFungible::mint_into(&creator, native_minimum.saturating_mul(1_000_000u32.into()))
		.unwrap();
	(origin, creator)
}

/// Mint `price * 1_000` of the configured load deposit asset amount to `who`.
fn fund_load_deposit_asset<T: Config>(who: &T::AccountId) {
	let (asset_id, price) = T::LoadDeposit::get();
	T::Fungibles::mint_into(asset_id, who, price.saturating_mul(1_000u32.into())).unwrap();
}

/// Create a sponsored instance over a fresh extra asset, returning its id and funded creator.
fn setup_sponsored_instance<T: Config>() -> (InstanceId, T::AccountId) {
	let (origin, creator) = funded_sponsor::<T>();
	let asset_id = T::BenchmarkHelper::create_extra_asset(SPONSORED_ASSET_SEED, &creator);
	let asset_unit: FungiblesBalanceOf<T> =
		(1u32 << T::MinimumExponent::get().unsigned_abs() as u32).into();
	let instance_id = NextInstanceId::<T>::get();
	Pallet::<T>::create_sponsored_instance(origin, asset_id, asset_unit, None).unwrap();
	(instance_id, creator)
}

/// A tier at the `seed`-th deposit asset id, holding one unit at a fixed price.
fn deposit_tier<T: Config>(seed: u32) -> DepositTier<FungiblesAssetIdOf<T>, FungiblesBalanceOf<T>> {
	DepositTier {
		asset_id: T::BenchmarkHelper::extra_asset_id(seed),
		price: 1_000u32.into(),
		count: 1,
	}
}

/// Put a privileged `instance_id` into the worst state a sponsored load validation can hit
/// while staying valid: mode switched to sponsored, deposit set, pot funded, and a current tier
/// priced away from the governance price so the next load rotates.
///
/// The inserted tier carries no matching hold, which is fine for validation-only benchmarks:
/// nothing here settles.
fn worst_case_sponsored_validation<T: Config>(instance_id: InstanceId) {
	let origin = T::AdminOrigin::try_successful_origin().unwrap();
	Pallet::<T>::make_instance_sponsored(origin, instance_id).unwrap();

	let (asset_id, price) = T::LoadDeposit::get();
	let pot = Pallet::<T>::pot_account(instance_id);
	fund_load_deposit_asset::<T>(&pot);

	// A price the configured one has superseded, so the next load rotates this tier out.
	let superseded_price = price.saturating_add(One::one());
	set_load_deposit_ledger::<T>(
		instance_id,
		Some(DepositTier { asset_id, price: superseded_price, count: 1 }),
		None,
	);
}

/// Overwrite the deposit ledger of `instance_id`, bypassing the load path.
fn set_load_deposit_ledger<T: Config>(
	instance_id: InstanceId,
	current: Option<DepositTier<FungiblesAssetIdOf<T>, FungiblesBalanceOf<T>>>,
	old: Option<DepositTier<FungiblesAssetIdOf<T>, FungiblesBalanceOf<T>>>,
) {
	Instances::<T>::mutate(instance_id, |maybe_record| {
		let record = maybe_record.as_mut().expect("instance exists");
		record.current_load_deposit = current;
		record.old_load_deposit = old;
	});
}

/// A [`deposit_tier`] whose asset_id exists and whose single unit is actually held on the
/// instance's pot.
fn funded_held_tier<T: Config>(
	instance_id: InstanceId,
	seed: u32,
) -> DepositTier<FungiblesAssetIdOf<T>, FungiblesBalanceOf<T>> {
	let pot = Pallet::<T>::pot_account(instance_id);
	T::BenchmarkHelper::create_extra_asset(seed, &pot);
	let tier = deposit_tier::<T>(seed);
	T::Fungibles::hold(tier.asset_id.clone(), &HoldReason::LoadDeposit.into(), &pot, tier.price)
		.unwrap();
	tier
}

/// Create a new secret key and public key from indices.
fn new_member_from<T: Config>(i: u32, seed: u32) -> (SecretOf<T>, MemberOf<T>) {
	let mut entropy = &(i, seed).encode()[..];
	let mut entropy = AppendZerosInput::new(&mut entropy);
	let secret = CryptoOf::<T>::new_secret(Decode::decode(&mut entropy).unwrap());
	let public = CryptoOf::<T>::member_from_secret(&secret);
	(secret, public)
}

/// Create a coin at a fresh address.
fn create_coin<T: Config>(value: Denomination, age: u16, seed: u32) -> T::AccountId {
	let owner: T::AccountId = account("coin_owner", seed, 0);
	let coin = Coin { instance_id: INSTANCE_ID, value, age };
	CoinsByOwner::<T>::insert(&owner, coin);
	owner
}

/// Create a signature for proof of ownership.
fn create_proof_of_ownership<T: Config>(
	secret: &SecretOf<T>,
	account_id: &T::AccountId,
) -> SignatureOf<T> {
	CryptoOf::<T>::sign(secret, &account_id.encode()[..]).expect("signing should not fail")
}

/// Setup recycler with n pending members for the given value.
/// Returns the secrets and their corresponding members.
fn setup_recycler_with_pending<T: Config>(
	value: Denomination,
	count: u32,
	seed: u32,
) -> Vec<(SecretOf<T>, MemberOf<T>)> {
	let mut members = Vec::new();
	for i in 0..count {
		let (secret, member) = new_member_from::<T>(i, seed);
		members.push((secret, member.clone()));
		RecyclerManager::<T>::load(INSTANCE_ID, value, member).expect("should load");
	}
	members
}

/// Setup a built recycler (ring completed) with n members.
/// Returns the ring index, revision, and secrets/members.
///
/// The member count is padded to fill the ring so the onboarding cohort constraint is
/// satisfied. Callers should use `members[..n]` for their actual proofs and
/// `members.iter()` for the full ring member list.
fn setup_built_recycler<T: Config>(
	value: Denomination,
	count: u32,
	seed: u32,
) -> (RingIndex, RevisionIndex, Vec<(SecretOf<T>, MemberOf<T>)>) {
	let padded_count = count.max(T::RecyclerRingExponent::get().ring_capacity());
	let members = setup_recycler_with_pending::<T>(value, padded_count, seed);
	let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);
	let ring_index = 0u32;
	T::MemberService::onboard_all_and_build_ring(&identifier, ring_index)
		.expect("should build ring");
	let revision =
		T::MemberService::ring_revision(&identifier, ring_index).expect("ring should be built");
	(ring_index, revision, members)
}

/// Builds a sealed ring for output-sweep benchmarks with a fixed member list across samples.
/// Verification uses the configured ring exponent and root, not the number of occupied slots.
/// Cleaning benchmarks still use full rings because they measure work over stored members.
fn setup_built_unload_recycler<T: Config>(
	value: Denomination,
	seed: u32,
) -> (RingIndex, RevisionIndex, Vec<(SecretOf<T>, MemberOf<T>)>) {
	let count = Pallet::<T>::max_aliases_per_unload().max(pallet::RECYCLER_ONBOARDING_SIZE);
	let members = setup_recycler_with_pending::<T>(value, count, seed);
	let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);
	let ring_index = 0;
	T::MemberService::onboard_all_and_build_ring(&identifier, ring_index)
		.expect("should build unload ring");
	let status = T::MemberService::ring_status(&identifier, ring_index).expect("ring exists");
	assert_eq!(status.included, count);
	if status.immutable_since.is_none() {
		// Preserve the expiration check and next-ring state of a full append-only ring.
		T::MemberService::seal_current_ring(&identifier).expect("should seal unload ring");
	}
	let revision =
		T::MemberService::ring_revision(&identifier, ring_index).expect("ring should be built");
	(ring_index, revision, members)
}

#[cfg(any(
	feature = "benchmark-proof-cache-regenerate",
	feature = "benchmark-proof-cache-check"
))]
use alloc::string::String;
#[cfg(any(
	feature = "benchmark-proof-cache-regenerate",
	feature = "benchmark-proof-cache-check"
))]
use core::fmt::Write;

#[cfg(any(feature = "benchmark-proof-cache-regenerate", feature = "benchmark-proof-cache-check"))]
fn to_hex(bytes: &[u8]) -> String {
	let mut out = String::with_capacity(bytes.len() * 2);
	for byte in bytes {
		write!(&mut out, "{byte:02x}").expect("writing to string should not fail");
	}
	out
}

#[cfg(feature = "benchmark-proof-cache-regenerate")]
fn emit_cache_entry(cache_key: &[u8; 32], proof: &[u8], alias: &Alias) {
	let entry = alloc::format!(
		"CACHE_ENTRY: (hex!(\"{}\"), &hex!(\"{}\"), hex!(\"{}\")),",
		to_hex(cache_key),
		to_hex(proof),
		to_hex(alias),
	);

	#[cfg(feature = "std")]
	eprintln!("{entry}");

	#[cfg(not(feature = "std"))]
	log::error!("{entry}");
}

/// The directory of the proof cache and its tooling, from the repository root.
#[cfg(not(feature = "benchmark-proof-cache-regenerate"))]
const PROOF_CACHE_DIR: &str = "substrate/frame/individuality/pallets/coinage/src/benchmarking";

/// Generates an alias proof for a recycler unload from the cache when available.
/// Normal mode warns before generating a missed proof; check mode panics on a miss.
/// Regeneration mode emits cached and generated proofs and takes precedence over check mode.
fn generate_alias_proof<T: Config>(
	secret: &SecretOf<T>,
	all_members: &[MemberOf<T>],
	msg: &[u8; 32],
) -> (ProofOf<T>, Alias) {
	let member = CryptoOf::<T>::member_from_secret(secret);

	if let Some((proof, alias)) = proof_cache::lookup_alias_proof::<_, ProofOf<T>>(
		T::RecyclerRingExponent::get(),
		&member,
		all_members,
		msg,
	) {
		#[cfg(feature = "benchmark-proof-cache-regenerate")]
		emit_cache_entry(
			&sp_crypto_hashing::blake2_256(&(&member, all_members, msg).encode()),
			&proof.encode(),
			&alias,
		);
		return (proof, alias);
	}
	#[cfg(all(
		feature = "benchmark-proof-cache-check",
		not(feature = "benchmark-proof-cache-regenerate")
	))]
	{
		let cache_key = sp_crypto_hashing::blake2_256(&(&member, all_members, msg).encode());
		panic!(
			"alias proof cache miss: ring exponent {}, member count {} and key {}; run python3 \
			 {PROOF_CACHE_DIR}/scripts/regen_proof_cache.py, commit the regenerated \
			 {PROOF_CACHE_DIR}/proof_cache.rs and see {PROOF_CACHE_DIR}/README.md",
			T::RecyclerRingExponent::get().exponent(),
			all_members.len(),
			to_hex(&cache_key),
		);
	}
	#[cfg(not(any(
		feature = "benchmark-proof-cache-regenerate",
		feature = "benchmark-proof-cache-check"
	)))]
	log::warn!(
		target: LOG_TARGET,
		"alias proof cache miss: creating a ring-VRF proof; regenerate the cache with \
		 {PROOF_CACHE_DIR}/scripts/regen_proof_cache.py"
	);

	#[cfg(any(
		feature = "benchmark-proof-cache-regenerate",
		not(feature = "benchmark-proof-cache-check")
	))]
	{
		// Cache miss: compute the proof
		let domain_size: <CryptoOf<T> as GenerateVerifiable>::Config =
			T::RecyclerRingExponent::get().try_into().ok().expect("valid ring exponent");
		let commitment = CryptoOf::<T>::open(domain_size, &member, all_members.iter().cloned())
			.expect("should open commitment");
		let (proof, alias) = CryptoOf::<T>::create(
			commitment,
			secret,
			pallet::UNLOADING_RECYCLER_CONTEXT.as_ref(),
			msg.as_ref(),
		)
		.expect("should create proof");

		#[cfg(feature = "benchmark-proof-cache-regenerate")]
		{
			let cache_key = sp_crypto_hashing::blake2_256(&(&member, all_members, msg).encode());
			let encoded_proof = proof.encode();
			emit_cache_entry(&cache_key, &encoded_proof, &alias);
		}

		(proof, alias)
	}
}

/// Setup paid unload token ring with n pending members.
/// Returns the period, ring index, and secrets/members.
fn setup_paid_token_ring_pending<T: Config>(
	count: u32,
	seed: u32,
) -> (u32, u32, Vec<(SecretOf<T>, MemberOf<T>)>) {
	let now = T::UnixTime::now().as_secs() as u32;
	let period = now.checked_div(T::PaidUnloadTokenTimePeriod::get()).unwrap_or(0);
	let index = 0u32;

	let mut members = Vec::new();
	for i in 0..count {
		let caller: T::AccountId = account("paid_caller", seed + i, 0);
		let (secret, member) = new_member_from::<T>(i, seed);
		let sig = create_proof_of_ownership::<T>(&secret, &caller);
		members.push((secret, member.clone()));
		PaidTknManager::<T>::add_member(caller, member, sig).expect("should add member");
	}

	(period, index, members)
}

/// Setup a built paid token ring with n members.
///
/// The member count is padded to fill the ring so the onboarding cohort constraint is
/// satisfied.
fn setup_built_paid_token_ring<T: Config>(
	count: u32,
	seed: u32,
) -> (u32, u32, Vec<(SecretOf<T>, MemberOf<T>)>) {
	let padded_count = count.max(T::PaidUnloadTokenRingExponent::get().ring_capacity());
	let (period, index, members) = setup_paid_token_ring_pending::<T>(padded_count, seed);
	let identifier = Pallet::<T>::paid_token_collection_identifier(period);
	T::MemberService::onboard_all_and_build_ring(&identifier, index).expect("should build ring");
	(period, index, members)
}

/// Fund the pallet account with held assets for unloading.
fn fund_pallet_account<T: Config>(amount: FungiblesBalanceOf<T>) {
	use frame_support::traits::fungibles::MutateHold;

	let pallet_account = Pallet::<T>::pallet_account();

	// Mint extra to cover existential deposit requirements
	let extra: FungiblesBalanceOf<T> = 1000u32.into();
	let total = amount.saturating_add(extra);

	// First mint to pallet account
	T::Fungibles::mint_into(asset_id::<T>(), &pallet_account, total).expect("should mint");

	// Then hold the amount (not the extra)
	T::Fungibles::hold(asset_id::<T>(), &HoldReason::Wrapped.into(), &pallet_account, amount)
		.expect("should hold");
}

/// Sets up `n` distinct recycler rings, each with the minimum onboarding cohort.
///
/// Denominations cycle first and ring indices advance after every denomination. This gives one
/// independently verified ring per input even when `n` exceeds the denomination count.
fn setup_multi_recyclers<T: Config>(
	n: u32,
	seed: u32,
) -> (
	Vec<UnloadRecyclerInput<T::MaxConsolidation>>,
	Vec<(SecretOf<T>, Vec<MemberOf<T>>)>,
	FungiblesBalanceOf<T>,
) {
	let min_exp = T::MinimumExponent::get();
	let denomination_count = Pallet::<T>::denomination_count();
	let onboarding_size = pallet::RECYCLER_ONBOARDING_SIZE;

	let mut inputs = Vec::new();
	let mut sign_data = Vec::new();
	let mut total_asset_amount: FungiblesBalanceOf<T> = 0u32.into();

	for i in 0..n {
		let value_offset = i % denomination_count;
		let value = i8::try_from(
			i16::from(min_exp) + i16::try_from(value_offset).expect("i8 exponent range"),
		)
		.expect("configured denomination must fit i8");
		let ring_index = i / denomination_count;
		let member_seed = seed
			.checked_add(i.checked_mul(onboarding_size).expect("benchmark seed multiplication"))
			.expect("benchmark seed addition");

		let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);
		let members = setup_recycler_with_pending::<T>(value, onboarding_size, member_seed);

		T::MemberService::onboard_all_and_build_ring(&identifier, ring_index)
			.expect("should build ring");
		let revision =
			T::MemberService::ring_revision(&identifier, ring_index).expect("ring should be built");

		let actual_ring_members = T::MemberService::ring_members(&identifier, ring_index);
		assert_eq!(actual_ring_members.len(), onboarding_size as usize);
		assert!(
			!inputs.iter().any(|input: &UnloadRecyclerInput<T::MaxConsolidation>| {
				input.value == value && input.index == ring_index
			}),
			"each benchmark recycler must have a distinct denomination and ring index",
		);

		let (secret, _) = &members[0];
		let alias =
			CryptoOf::<T>::alias_in_context(secret, pallet::UNLOADING_RECYCLER_CONTEXT.as_ref())
				.expect("alias should be valid");

		inputs.push(UnloadRecyclerInput {
			value,
			index: ring_index,
			revision,
			aliases: vec![alias].try_into().unwrap(),
		});
		sign_data.push((secret.clone(), actual_ring_members));

		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");
		total_asset_amount = total_asset_amount.saturating_add(asset_amount);

		T::MemberService::seal_current_ring(&identifier).expect("should advance benchmark ring");
	}

	(inputs, sign_data, total_asset_amount)
}

/// Returns the first denomination from `start` that covers the unload fee and minimum balance.
/// This keeps `FromOutput` benchmarks valid after deducting the fee. Call after `common_setup`.
fn denomination_covering_unload_fee<T: Config>(start: Denomination) -> Denomination {
	let fee = Pallet::<T>::quote_paid_unload_token_fee_in_asset(INSTANCE_ID)
		.expect("fee should be available after setup");
	let required = fee.saturating_add(T::Fungibles::minimum_balance(asset_id::<T>()));
	let mut value = start;
	while Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value).unwrap_or_default() <
		required
	{
		assert!(
			value < T::MaximumExponent::get(),
			"no denomination up to the maximum exponent covers the unload fee and minimum balance"
		);
		value = value.saturating_add(1);
	}
	value
}

#[benchmarks(
	where
		<T as frame_system::Config>::RuntimeCall: From<Call<T>> +
		Dispatchable<Info = DispatchInfo, PostInfo = PostDispatchInfo>,
)]
mod benches {
	use super::*;
	use indiv_support::traits::RingMembershipProof;

	fn setup_single_recycler_unload<T: Config>(
		n: u32,
		fund_multiplier: u32,
		mode: UnloadFeeBenchMode,
	) -> (
		BoundedAliasesOf<T>,
		BoundedProofsOf<T>,
		Denomination,
		RingIndex,
		RevisionIndex,
		T::AccountId,
		FungiblesBalanceOf<T>,
	) {
		common_setup::<T>();

		// In `FromOutput` mode the unload fee is deducted from the output and the remainder is
		// transferred to a fresh destination account. A single alias's output must therefore cover
		// both the fee and the destination's minimum balance, otherwise the `n = 1` sample would
		// fail (the remainder transfer drops below the existential deposit) and get skipped,
		// leaving too few points to fit a slope.
		let value = match mode {
			UnloadFeeBenchMode::FromOutput =>
				denomination_covering_unload_fee::<T>(T::MinimumExponent::get()),
			UnloadFeeBenchMode::Prepaid => T::MinimumExponent::get(),
		};
		let (index, revision, members) = setup_built_recycler::<T>(value, n, 0);
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");
		let funded_amount =
			asset_amount.saturating_mul(n.into()).saturating_mul(fund_multiplier.into());
		fund_pallet_account::<T>(funded_amount);

		let msg: [u8; 32] = [0u8; 32];
		let members_only: Vec<MemberOf<T>> =
			members.iter().map(|(_, member)| member.clone()).collect();
		let aliases: BoundedAliasesOf<T> = members[..n as usize]
			.iter()
			.map(|(secret, _)| {
				CryptoOf::<T>::alias_in_context(secret, UNLOADING_RECYCLER_CONTEXT.as_ref())
					.expect("alias should be valid")
			})
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();
		let bounded_proofs: BoundedProofsOf<T> = members[..n as usize]
			.iter()
			.map(|(secret, _)| generate_alias_proof::<T>(secret, &members_only, &msg).0)
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();
		let dest: T::AccountId = account("dest", 0, 0);

		// `FromOutput` pre-marks the first alias in the extension before dispatch; the call then
		// verifies only the remaining `n - 1` proofs and deducts the fee from the output.
		if mode == UnloadFeeBenchMode::FromOutput {
			RecyclerManager::<T>::mark_alias_unloaded(INSTANCE_ID, value, index, aliases[0]);
		}

		(aliases, bounded_proofs, value, index, revision, dest, asset_amount)
	}

	fn setup_single_recycler_unload_non_anonymous<T: Config>(
		n: u32,
	) -> (
		UnloadRecyclerInput<T::MaxConsolidation>,
		BoundedProofsOf<T>,
		T::AccountId,
		T::AccountId,
		FungiblesBalanceOf<T>,
	) {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let (index, revision, members) = setup_built_recycler::<T>(value, n, 0);
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");
		fund_pallet_account::<T>(asset_amount.saturating_mul(n.into()).saturating_mul(2u32.into()));

		let aliases: Vec<Alias> = members[..n as usize]
			.iter()
			.map(|(secret, _)| {
				CryptoOf::<T>::alias_in_context(secret, UNLOADING_RECYCLER_CONTEXT.as_ref())
					.expect("alias should be valid")
			})
			.collect();
		let input =
			UnloadRecyclerInput { value, index, revision, aliases: aliases.try_into().unwrap() };
		let inputs = vec![input.clone()];

		let caller: T::AccountId = account("caller", 0, 0);
		let dest: T::AccountId = account("dest", 0, 0);
		T::BenchmarkHelper::fund_account(
			&caller,
			asset_amount.saturating_mul(n.into()).saturating_mul(10u32.into()),
		);

		let proven_msg =
			sp_crypto_hashing::blake2_256(&(INSTANCE_ID, &inputs, &dest, &caller).encode());
		let members_only: Vec<MemberOf<T>> =
			members.iter().map(|(_, member)| member.clone()).collect();
		let bounded_proofs: BoundedProofsOf<T> = members[..n as usize]
			.iter()
			.map(|(secret, _)| generate_alias_proof::<T>(secret, &members_only, &proven_msg).0)
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();

		(input, bounded_proofs, caller, dest, asset_amount)
	}

	fn setup_multi_recycler_unload_non_anonymous<T: Config>(
		n: u32,
	) -> (BoundedInputsOf<T>, BoundedProofsOf<T>, T::AccountId, T::AccountId, FungiblesBalanceOf<T>)
	{
		common_setup::<T>();

		let (inputs, sign_data, total_asset_amount) = setup_multi_recyclers::<T>(n, 0);
		let caller: T::AccountId = account("caller", 0, 0);
		let dest: T::AccountId = account("dest", 0, 0);

		fund_pallet_account::<T>(total_asset_amount);
		T::BenchmarkHelper::fund_account(&caller, total_asset_amount.saturating_mul(10u32.into()));

		let proven_msg =
			sp_crypto_hashing::blake2_256(&(INSTANCE_ID, &inputs, &dest, &caller).encode());
		let mut alias_proofs = Vec::new();
		for (secret, actual_ring_members) in &sign_data {
			let (proof, _) = generate_alias_proof::<T>(secret, actual_ring_members, &proven_msg);
			alias_proofs.push(proof);
		}
		let bounded_proofs: BoundedProofsOf<T> = alias_proofs.try_into().unwrap();
		let bounded_inputs: BoundedInputsOf<T> = inputs.try_into().unwrap();

		(bounded_inputs, bounded_proofs, caller, dest, total_asset_amount)
	}

	fn split_units_into_exact_output_pieces(total_units: u64, d: u32) -> Option<Vec<i8>> {
		if total_units == 0 || d == 0 || d < total_units.count_ones() {
			return None;
		}

		// 2. Decompose `total_units` into powers of 2 (binary representation).
		// Each set bit at position `i` becomes an output piece with exponent offset `i`.
		let mut pieces = Vec::new();
		for i in 0..64 {
			if (total_units & (1u64 << i)) != 0 {
				pieces.push(i as i8);
			}
		}

		// 3. Split pieces until we have exactly `d` outputs.
		// Splitting: one piece of 2^n becomes two pieces of 2^(n-1).
		while pieces.len() < d as usize {
			pieces.sort_unstable();
			let largest = pieces.pop()?;
			if largest == 0 {
				// Can't split a piece of value 2^0 = 1.
				return None;
			}
			// Split: 2^largest = 2^(largest-1) + 2^(largest-1)
			pieces.push(largest - 1);
			pieces.push(largest - 1);
		}

		pieces.sort_unstable();
		Some(pieces)
	}

	/// Fee mode an unload benchmark scenario is set up for.
	///
	/// Neither mode dominates the other: `Prepaid` verifies one more proof, `FromOutput` adds a fee
	/// transfer and a remainder burn. Each dual-mode call is therefore benchmarked in both modes;
	/// the call charges the component-wise maximum up front and refunds down to the mode it ran
	/// via `PostDispatchInfo`.
	#[derive(Clone, Copy, PartialEq)]
	enum UnloadFeeBenchMode {
		/// The unload fee is settled by the token; no fee is reserved from the output. All `a`
		/// proofs are verified in the call.
		Prepaid,
		/// The unload fee is deducted from the output; a fee reserve is carved out of the output.
		/// The first alias is pre-marked by the extension, so the call verifies the remaining
		/// `a - 1` proofs and additionally transfers the fee.
		FromOutput,
	}

	/// Sets up a benchmark scenario for unloading a recycler into coins.
	/// - `a`: number of input aliases (coins consumed from the recycler)
	/// - `d`: number of destination output coins to produce
	/// - `mode`: whether the scenario reserves a fee from the output (`FromOutput`) or not
	///   (`Prepaid`)
	fn setup_unload_recycler_into_coins<T: Config>(
		a: u32,
		d: u32,
		mode: UnloadFeeBenchMode,
	) -> Result<
		(
			BoundedAliasesOf<T>,
			BoundedProofsOf<T>,
			Denomination,
			RingIndex,
			RevisionIndex,
			BoundedVec<
				(Denomination, BoundedVec<T::AccountId, T::MaxSplitOutputs>),
				T::MaxSplitOutputs,
			>,
			FungiblesBalanceOf<T>,
		),
		BenchmarkError,
	> {
		common_setup::<T>();

		let min_exp = T::MinimumExponent::get();
		let max_exp = T::MaximumExponent::get();
		let amount_per_unit = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), min_exp)
			.expect("minimum exponent should be in range");
		let required_fee = Pallet::<T>::quote_paid_unload_token_fee_in_asset(INSTANCE_ID)
			.expect("fee should be available after setup");
		let amount_per_unit_u128: u128 = amount_per_unit.saturated_into();
		let required_fee_u128: u128 = required_fee.saturated_into();
		let min_fee_units_u128 = required_fee_u128
			.saturating_add(amount_per_unit_u128.saturating_sub(1)) /
			amount_per_unit_u128;
		// `Prepaid` reserves no fee from the output (`max_fee` must be zero), so the whole input
		// value is split into the `d` outputs. `FromOutput` reserves strictly more than the
		// required unload fee so the benchmark also exercises the remainder-burn branch.
		let min_fee_units: u32 = match mode {
			UnloadFeeBenchMode::Prepaid => 0,
			UnloadFeeBenchMode::FromOutput => min_fee_units_u128
				.saturating_add(1)
				.try_into()
				.map_err(|_| BenchmarkError::Skip)?,
		};

		// Since denominations are powers of 2, the minimum number of outputs needed to represent a
		// value is the popcount of its minimum-denomination units.
		// After reserving fee units for `FromOutput`, each candidate remaining value must therefore
		// satisfy that lower bound before it can be split into exactly `d` outputs.
		// Determines the minimum input denomination needed so that `a` coins can be split into
		// exactly `d` output coins while still reserving enough value for the `FromOutput` fee
		// path. We reserve strictly more than the required unload fee so the benchmark also
		// measures the remainder burn accounting branch.
		//
		// It works by:
		// 1. Finding the smallest exponent offset `k` such that `a * 2^k` leaves enough units for
		//    `d` outputs plus at least `min_fee_units` (each input coin is worth 2^k
		//    minimum-denomination units).
		// 2. Trying fee reserves from `min_fee_units` upward until the remaining value can be
		//    decomposed and split into exactly `d` output coins.
		// 3. Grouping pieces by denomination and assigning destination accounts.
		//
		// After a fee reserve is chosen, the remaining units go through the same decomposition and
		// split process as before.
		//
		// Example: if the remaining units are 6 and `d=5`
		// - binary 110 gives initial pieces at bit positions 1 and 2: [1, 2]
		// - split pieces by halving the largest until we have 5 pieces: [1, 2] -> [1, 1, 1] -> [1,
		//   1, 0, 0] -> [1, 0, 0, 0, 0]
		// - final output: 4 coins of value 2^0=1 and 1 coin of value 2^1=2
		let mut k = 0i8;
		let (input_value, pieces, max_fee) = loop {
			// 1. Find the smallest exponent offset `k` that can fund `d` outputs and the fee
			//    reserve.
			let total_units = (a as u64).saturating_mul(1u64 << (k as u32));
			let input_value = min_exp.saturating_add(k);
			if input_value > max_exp {
				return Err(BenchmarkError::Skip);
			}
			if total_units <= (d as u64).saturating_add(u64::from(min_fee_units)) {
				k = k.saturating_add(1);
				continue;
			}
			let max_fee_units = total_units.saturating_sub(d as u64);
			// `Prepaid` reserves nothing for the fee, so only fee_units == 0 is admissible.
			let fee_units_end = match mode {
				UnloadFeeBenchMode::Prepaid => 0,
				UnloadFeeBenchMode::FromOutput => max_fee_units,
			};
			let mut found = None;
			for fee_units in u64::from(min_fee_units)..=fee_units_end {
				let available_units = total_units.saturating_sub(fee_units);
				let Some(pieces) = split_units_into_exact_output_pieces(available_units, d) else {
					continue;
				};

				let highest_bit = *pieces.last().ok_or(BenchmarkError::Skip)?;
				if min_exp.saturating_add(highest_bit) > max_exp {
					continue;
				}

				let max_fee: FungiblesBalanceOf<T> =
					(u128::from(fee_units).saturating_mul(amount_per_unit_u128)).saturated_into();
				found = Some((input_value, pieces, max_fee));
				break;
			}
			if let Some(found) = found {
				break found;
			}
			k = k.saturating_add(1);
		};

		// 4. Group pieces by denomination and assign destination accounts.
		// Result: Vec of (denomination, destinations) for the split_into parameter.
		let mut dest_idx = 0u32;
		let mut split_into: Vec<(Denomination, BoundedVec<T::AccountId, T::MaxSplitOutputs>)> =
			Vec::new();

		let mut current_val = pieces[0];
		let mut current_dests: Vec<T::AccountId> = Vec::new();

		for val in pieces {
			if val == current_val {
				current_dests.push(account("dest", dest_idx, 0));
				dest_idx += 1;
			} else {
				split_into
					.push((min_exp.saturating_add(current_val), current_dests.try_into().unwrap()));
				current_val = val;
				current_dests = vec![account("dest", dest_idx, 0)];
				dest_idx += 1;
			}
		}
		if !current_dests.is_empty() {
			split_into
				.push((min_exp.saturating_add(current_val), current_dests.try_into().unwrap()));
		}
		let split_into: BoundedVec<_, T::MaxSplitOutputs> = split_into.try_into().unwrap();

		let (index, revision, members) = setup_built_unload_recycler::<T>(input_value, 50_000);
		let asset_amount =
			Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), input_value)
				.expect("denomination should be in range");
		fund_pallet_account::<T>(asset_amount.saturating_mul(a.into()));

		let msg: [u8; 32] = [0u8; 32];
		let members_only: Vec<MemberOf<T>> =
			members.iter().map(|(_, member)| member.clone()).collect();
		let aliases: BoundedAliasesOf<T> = members[..a as usize]
			.iter()
			.map(|(secret, _)| {
				CryptoOf::<T>::alias_in_context(secret, UNLOADING_RECYCLER_CONTEXT.as_ref())
					.expect("alias should be valid")
			})
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();
		let bounded_proofs: BoundedProofsOf<T> = members[..a as usize]
			.iter()
			.map(|(secret, _)| generate_alias_proof::<T>(secret, &members_only, &msg).0)
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();

		Ok((aliases, bounded_proofs, input_value, index, revision, split_into, max_fee))
	}

	/// Splits the value of `alias_count` coins at the maximum denomination into the cheapest
	/// `output_count` loaded coins over `denomination_count` denominations and the external
	/// remainder, in minimum-denomination units. `exponent_span` is the maximum exponent minus the
	/// minimum. Returns `None` if the loaded coins exceed the input value or
	/// `denomination_count > output_count`.
	fn mixed_output_units(
		exponent_span: u32,
		alias_count: u32,
		denomination_count: u32,
		output_count: u32,
	) -> Option<(u128, u128)> {
		let total = 1u128.checked_shl(exponent_span)?.checked_mul(u128::from(alias_count))?;
		let loaded = 1u128
			.checked_shl(denomination_count)?
			.checked_sub(1)?
			.checked_add(u128::from(output_count.checked_sub(denomination_count)?))?;
		Some((loaded, total.checked_sub(loaded)?))
	}

	/// Finds the largest denomination count that funds `output_count` outputs and the external
	/// reserve.
	fn max_mixed_output_denominations(
		exponent_span: u32,
		alias_count: u32,
		output_count: u32,
		min_external_units: u128,
	) -> Option<u32> {
		let limit = output_count.min(exponent_span.checked_add(1)?);
		(1..=limit).rev().find(|denomination_count| {
			mixed_output_units(exponent_span, alias_count, *denomination_count, output_count)
				.is_some_and(|(_, external)| external >= min_external_units)
		})
	}

	/// Maximum exponent minus the minimum.
	fn exponent_span<T: Config>() -> Result<u32, BenchmarkError> {
		Pallet::<T>::denomination_count()
			.checked_sub(1)
			.ok_or("invalid exponent range".into())
	}

	/// Asset amount of one minimum-denomination unit.
	fn minimum_unit_amount<T: Config>() -> Result<FungiblesBalanceOf<T>, BenchmarkError> {
		Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), T::MinimumExponent::get())
			.map_err(|_| "invalid minimum denomination".into())
	}

	/// Minimum-denomination units that the external output reserves for the unload fee.
	/// `FromOutput` reserves one unit more than the fee, so the remainder-burn branch runs.
	/// `Prepaid` reserves nothing.
	fn mixed_output_external_reserve<T: Config>(
		mode: UnloadFeeBenchMode,
	) -> Result<u128, BenchmarkError> {
		if mode == UnloadFeeBenchMode::Prepaid {
			return Ok(0);
		}
		let unit: u128 = minimum_unit_amount::<T>()?.saturated_into();
		let fee: u128 = Pallet::<T>::quote_paid_unload_token_fee_in_asset(INSTANCE_ID)
			.map_err(|_| "benchmark unload fee is unavailable")?
			.saturated_into();
		if unit == 0 {
			return Err("minimum denomination has no asset value".into());
		}
		Ok(fee.div_ceil(unit).saturating_add(1))
	}

	/// Largest denomination count that `alias_count` inputs fund at `MaxSplitOutputs` outputs,
	/// or `None` if the configuration funds none. Benchmark metadata can request bounds before
	/// setup, so the pool and instance are rolled back.
	fn fundable_group_bound<T: Config>(alias_count: u32, mode: UnloadFeeBenchMode) -> Option<u32> {
		let reserve = frame_support::storage::with_transaction(|| {
			T::BenchmarkHelper::setup_assets();
			T::BenchmarkHelper::setup_fee_conversion();
			frame_support::storage::TransactionOutcome::Rollback(
				Ok::<_, sp_runtime::DispatchError>(mixed_output_external_reserve::<T>(mode).ok()),
			)
		})
		.ok()
		.flatten()?;
		max_mixed_output_denominations(
			exponent_span::<T>().ok()?,
			alias_count,
			T::MaxSplitOutputs::get(),
			reserve,
		)
	}

	/// Upper bound of `g` and lower bound of `n`. An unfundable configuration yields 1, and
	/// [`prepare_unload_recycler_into_external_asset_and_loaded_coins`] skips the benchmark.
	fn mixed_output_group_bound<T: Config>(alias_count: u32, mode: UnloadFeeBenchMode) -> u32 {
		fundable_group_bound::<T>(alias_count, mode).unwrap_or(1)
	}

	/// Returns the exponent offsets of `denomination_count` minimum-cost distinct denominations,
	/// followed by minimum-denomination repeats up to `output_count` outputs.
	fn loaded_coin_offsets(
		denomination_count: u32,
		output_count: u32,
	) -> Result<Vec<i8>, BenchmarkError> {
		if denomination_count == 0 {
			return Err("mixed outputs need at least one denomination".into());
		}
		if output_count < denomination_count {
			return Err("mixed outputs need an output per denomination".into());
		}
		let mut offsets = (0..denomination_count)
			.map(|offset| {
				i8::try_from(offset)
					.map_err(|_| BenchmarkError::from("denomination offset overflows"))
			})
			.collect::<Result<Vec<_>, _>>()?;
		offsets.resize(output_count as usize, 0);
		Ok(offsets)
	}

	/// Builds output values without a recycler ring, for dispatch and extension benchmarks.
	fn setup_mixed_output_validation<T: Config>(
		alias_count: u32,
		denomination_count: u32,
		output_count: u32,
		mode: UnloadFeeBenchMode,
	) -> Result<
		(
			Denomination,
			FungiblesBalanceOf<T>,
			BoundedVec<(Denomination, MemberOf<T>), T::MaxSplitOutputs>,
		),
		BenchmarkError,
	> {
		if denomination_count > Pallet::<T>::denomination_count() {
			return Err("mixed outputs exceed the configured denominations".into());
		}
		let offsets = loaded_coin_offsets(denomination_count, output_count)?;
		let (_, external_units) = mixed_output_units(
			exponent_span::<T>()?,
			alias_count,
			denomination_count,
			output_count,
		)
		.ok_or("outputs exceed input value")?;
		if external_units < mixed_output_external_reserve::<T>(mode)? {
			return Err("external output does not cover the fee reserve".into());
		}
		assert!(external_units > 0, "external output must be non-zero");
		let loaded_coins = offsets
			.into_iter()
			.enumerate()
			.map(|(i, offset)| {
				let (_, member) = new_member_from::<T>(i as u32, 10_000);
				(T::MinimumExponent::get() + offset, member)
			})
			.collect::<Vec<_>>();
		let units: FungiblesBalanceOf<T> =
			external_units.try_into().map_err(|_| "external units overflow")?;
		let external_asset_amount = minimum_unit_amount::<T>()?
			.checked_mul(&units)
			.ok_or("external asset amount overflows")?;
		Ok((
			T::MaximumExponent::get(),
			external_asset_amount,
			loaded_coins.try_into().map_err(|_| "too many loaded outputs")?,
		))
	}

	fn setup_unload_recycler_into_external_asset_and_loaded_coins<T: Config>(
		a: u32,
		g: u32,
		n: u32,
		mode: UnloadFeeBenchMode,
	) -> Result<MixedOutputScenario<T>, BenchmarkError> {
		common_setup::<T>();

		let (input_value, external_asset_amount, loaded_coins) =
			setup_mixed_output_validation::<T>(a, g, n, mode)?;

		let (index, revision, members) = setup_built_unload_recycler::<T>(input_value, 60_000);
		let asset_amount =
			Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), input_value)
				.expect("denomination should be in range");
		fund_pallet_account::<T>(asset_amount.saturating_mul(a.into()));

		let msg: [u8; 32] = [0u8; 32];
		let members_only: Vec<MemberOf<T>> =
			members.iter().map(|(_, member)| member.clone()).collect();
		let aliases: BoundedAliasesOf<T> = members[..a as usize]
			.iter()
			.map(|(secret, _)| {
				CryptoOf::<T>::alias_in_context(secret, UNLOADING_RECYCLER_CONTEXT.as_ref())
					.expect("alias should be valid")
			})
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();
		let bounded_proofs: BoundedProofsOf<T> = members[..a as usize]
			.iter()
			.map(|(secret, _)| generate_alias_proof::<T>(secret, &members_only, &msg).0)
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();

		let dest: T::AccountId = account("dest", 0, 0);

		// `FromOutput` pre-marks the first alias in the extension before dispatch.
		if mode == UnloadFeeBenchMode::FromOutput {
			RecyclerManager::<T>::mark_alias_unloaded(INSTANCE_ID, input_value, index, aliases[0]);
		}

		Ok(MixedOutputScenario {
			aliases,
			alias_proofs: bounded_proofs,
			input_value,
			index,
			revision,
			dest,
			external_asset_amount,
			loaded_coins,
		})
	}

	// ==================== Coin-origin extrinsics ====================

	#[benchmark]
	fn split(n: Linear<1, { T::MaxSplitOutputs::get() }>) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// Create a coin with value that can be split into n coins
		// We need to find a value such that n coins of minimum value sum to that value
		// n = 2^k means value = min_exp + k
		let min_exp = T::MinimumExponent::get();
		// ceil(log2(n)) using integer math (no_std compatible)
		let k = if n <= 1 { 0i8 } else { (32 - (n - 1).leading_zeros()) as i8 };
		let value = min_exp.saturating_add(k);

		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);

		// Create n destinations
		let mut destinations: Vec<T::AccountId> = Vec::new();
		for i in 0..n {
			destinations.push(account("dest", i, 0));
		}

		// Build split_into: all coins go to minimum value
		let split_into = vec![(min_exp, destinations.try_into().unwrap())].try_into().unwrap();

		#[extrinsic_call]
		_(
			Origin::Coin {
				coin_id: coin_owner.clone(),
				coin: Coin { instance_id: INSTANCE_ID, value, age },
			},
			split_into,
		);

		// Verify coins were created at destinations
		for i in 0..n {
			let dest: T::AccountId = account("dest", i, 0);
			assert!(CoinsByOwner::<T>::contains_key(&dest));
		}

		Ok(())
	}

	#[benchmark]
	fn transfer() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);
		let dest: T::AccountId = account("dest", 0, 0);

		#[extrinsic_call]
		_(
			Origin::Coin {
				coin_id: coin_owner.clone(),
				coin: Coin { instance_id: INSTANCE_ID, value, age },
			},
			dest.clone(),
		);

		assert!(CoinsByOwner::<T>::contains_key(&dest));

		Ok(())
	}

	#[benchmark]
	fn load_recycler_with_coin() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &coin_owner);

		// Fund pallet account for holding
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");
		fund_pallet_account::<T>(asset_amount);

		#[extrinsic_call]
		_(
			Origin::Coin {
				coin_id: coin_owner.clone(),
				coin: Coin { instance_id: INSTANCE_ID, value, age },
			},
			member_key.clone(),
			proof_of_ownership,
		);

		assert!(RecyclersCoinToRecycler::<T>::contains_key(&member_key));

		Ok(())
	}

	#[benchmark]
	fn pay_for_recycler_unload_fee_token_with_coin() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// Create a coin with value >= fee
		let fee = Pallet::<T>::quote_paid_unload_token_fee_in_asset(INSTANCE_ID)
			.expect("fee should be available after setup");
		let mut value = T::MinimumExponent::get();
		while Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.unwrap_or_default() <
			fee
		{
			value = value.saturating_add(1);
		}

		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &coin_owner);

		// Fund pallet account
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");
		fund_pallet_account::<T>(asset_amount);

		// Fund fee destination with minimum balance
		let fee_dest = T::FeeDestination::get();
		T::Fungibles::mint_into(asset_id::<T>(), &fee_dest, fee).expect("should mint to fee dest");

		#[extrinsic_call]
		_(
			Origin::Coin {
				coin_id: coin_owner.clone(),
				coin: Coin { instance_id: INSTANCE_ID, value, age },
			},
			member_key.clone(),
			proof_of_ownership,
		);

		assert!(PaidUnloadTokenMembers::<T>::contains_key(&member_key));

		Ok(())
	}

	// ==================== Signed-origin extrinsics ====================

	#[benchmark]
	fn load_recycler_with_external_asset() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let caller: T::AccountId = account("caller", 0, 0);
		let value = T::MinimumExponent::get();
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");

		// Fund caller with the asset
		T::BenchmarkHelper::fund_account(&caller, asset_amount * 2u32.into());

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &caller);

		#[extrinsic_call]
		_(
			SystemOrigin::Signed(caller.clone()),
			INSTANCE_ID,
			CodecPreservation::Protect,
			value,
			member_key.clone(),
			proof_of_ownership,
		);

		assert!(RecyclersCoinToRecycler::<T>::contains_key(&member_key));

		Ok(())
	}

	#[benchmark]
	fn pay_for_recycler_unload_fee_token_with_native() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let caller: T::AccountId = account("caller", 0, 0);

		// Fund caller with native asset_id (fee + ED so account survives the transfer)
		let fee_native = Pallet::<T>::paid_unload_token_fee_in_native();
		let ed = T::NativeFungible::minimum_balance();
		T::NativeFungible::mint_into(&caller, fee_native + ed).expect("should mint native");

		// Fund fee destination with ED so it exists before receiving the fee
		let fee_dest = T::FeeDestination::get();
		T::NativeFungible::mint_into(&fee_dest, ed).expect("should mint to fee dest");

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &caller);

		#[extrinsic_call]
		_(SystemOrigin::Signed(caller.clone()), member_key.clone(), proof_of_ownership);

		assert!(PaidUnloadTokenMembers::<T>::contains_key(&member_key));

		Ok(())
	}

	#[benchmark]
	fn pay_for_recycler_unload_fee_token_with_external_asset() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let caller: T::AccountId = account("caller", 0, 0);

		// Fund caller with external asset
		let fee = Pallet::<T>::quote_paid_unload_token_fee_in_asset(INSTANCE_ID)
			.expect("fee should be available after setup");
		T::BenchmarkHelper::fund_account(&caller, fee * 2u32.into());

		// Fund fee destination
		let fee_dest = T::FeeDestination::get();
		T::BenchmarkHelper::fund_account(&fee_dest, fee);

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &caller);
		let max_fee = Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, 1)
			.expect("fee conversion is set up by `common_setup`");

		#[extrinsic_call]
		_(
			SystemOrigin::Signed(caller.clone()),
			INSTANCE_ID,
			member_key.clone(),
			proof_of_ownership,
			max_fee,
		);

		assert!(PaidUnloadTokenMembers::<T>::contains_key(&member_key));

		Ok(())
	}

	// ==================== Root/OCW extrinsics ====================

	/// The cost scales with the number of denominations, since each gets a recycler collection,
	/// but that count comes from [`Config::MinimumExponent`] and [`Config::MaximumExponent`], so
	/// it needs no component.
	#[benchmark]
	fn create_sufficient_instance() -> Result<(), BenchmarkError> {
		// `common_setup` would create the instance, so set up only the asset.
		let asset_id = T::BenchmarkHelper::setup_asset_without_instance();

		// `2^|MinimumExponent|`, which converts losslessly at every denomination in the range.
		// Its magnitude does not affect the weight.
		let asset_unit: FungiblesBalanceOf<T> =
			(1u32 << T::MinimumExponent::get().unsigned_abs() as u32).into();

		let origin = T::AdminOrigin::try_successful_origin().unwrap();

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, asset_id.clone(), asset_unit);

		assert_eq!(Pallet::<T>::get_instance_ids(asset_id.clone()), vec![INSTANCE_ID]);
		for value in T::MinimumExponent::get()..=T::MaximumExponent::get() {
			assert!(RecyclerCollectionCreated::<T>::contains_key(INSTANCE_ID, value));
		}

		Ok(())
	}

	/// The cost scales with the number of denominations, since each gets a recycler collection,
	/// but that count comes from [`Config::MinimumExponent`] and [`Config::MaximumExponent`], so
	/// it needs no component.
	#[benchmark]
	fn create_sponsored_instance() -> Result<(), BenchmarkError> {
		let (origin, creator) = funded_sponsor::<T>();
		let asset_id = T::BenchmarkHelper::create_extra_asset(SPONSORED_ASSET_SEED, &creator);
		let asset_unit: FungiblesBalanceOf<T> =
			(1u32 << T::MinimumExponent::get().unsigned_abs() as u32).into();

		T::BenchmarkHelper::create_extra_asset(0, &creator);
		let deposit_asset_id = T::BenchmarkHelper::extra_asset_id(0);
		let funding: FungiblesBalanceOf<T> = 1_000u32.into();

		#[extrinsic_call]
		_(
			origin as T::RuntimeOrigin,
			asset_id.clone(),
			asset_unit,
			// Some initial funding is the most expensive path.
			Some((deposit_asset_id.clone(), funding)),
		);

		let instance_id =
			*Pallet::<T>::get_instance_ids(asset_id).first().expect("instance was created");
		assert_eq!(
			Instances::<T>::get(instance_id).expect("instance exists").mode,
			InstanceMode::Sponsored
		);
		assert_eq!(PotContributions::<T>::get((instance_id, &creator, &deposit_asset_id)), funding);
		Ok(())
	}

	/// The worst case funds a pot with no account for the asset_id yet: the call touches it
	/// before the transfer, in an asset asset_id (the more expensive side of the union). Only
	/// an instance switched to sponsored has such a pot, one created sponsored can be funded
	/// at creation.
	#[benchmark]
	fn fund_pot() -> Result<(), BenchmarkError> {
		common_setup::<T>();
		let admin = T::AdminOrigin::try_successful_origin().unwrap();
		Pallet::<T>::make_instance_sponsored(admin, INSTANCE_ID).unwrap();

		let (_, funder) = funded_sponsor::<T>();
		T::BenchmarkHelper::create_extra_asset(0, &funder);
		let asset_id = T::BenchmarkHelper::extra_asset_id(0);
		let amount: FungiblesBalanceOf<T> = 1_000u32.into();

		#[extrinsic_call]
		_(SystemOrigin::Signed(funder.clone()), INSTANCE_ID, asset_id.clone(), amount);

		assert_eq!(PotContributions::<T>::get((INSTANCE_ID, &funder, &asset_id)), amount);
		Ok(())
	}

	/// Worst case: the withdrawal leaves a record behind rather than removing it, the pot's
	/// account for the asset_id survives and the funder's account for it does not, so the
	/// transfer has to create it.
	#[benchmark]
	fn withdraw_pot_funds() -> Result<(), BenchmarkError> {
		let (instance_id, creator) = setup_sponsored_instance::<T>();
		T::BenchmarkHelper::create_extra_asset(0, &creator);
		let asset_id = T::BenchmarkHelper::extra_asset_id(0);
		let amount: FungiblesBalanceOf<T> = 1_000u32.into();
		Pallet::<T>::do_fund_pot(
			&creator,
			instance_id,
			asset_id.clone(),
			amount.saturating_mul(2u32.into()),
		)
		.unwrap();

		// Reap the creator's account for the currency, so the withdrawal has to create it back.
		T::Fungibles::burn_from(
			asset_id.clone(),
			&creator,
			T::Fungibles::balance(asset_id.clone(), &creator),
			Preservation::Expendable,
			Precision::Exact,
			Fortitude::Polite,
		)
		.unwrap();
		assert!(T::Fungibles::balance(asset_id.clone(), &creator).is_zero());

		#[extrinsic_call]
		_(SystemOrigin::Signed(creator.clone()), instance_id, asset_id.clone(), amount);

		assert_eq!(PotContributions::<T>::get((instance_id, &creator, &asset_id)), amount);
		assert_eq!(T::Fungibles::balance(asset_id, &creator), amount);
		Ok(())
	}

	/// Worst case: the load rotates, which writes both ledger slots instead of bumping one count.
	#[benchmark]
	fn charge_load_deposit() -> Result<(), BenchmarkError> {
		let (instance_id, creator) = setup_sponsored_instance::<T>();
		let (asset_id, price) = T::LoadDeposit::get();
		fund_load_deposit_asset::<T>(&creator);
		// Twice the price so the hold leaves the pot's account above its minimum balance.
		Pallet::<T>::do_fund_pot(
			&creator,
			instance_id,
			asset_id.clone(),
			price.saturating_mul(2u32.into()),
		)
		.unwrap();
		// A tier the configured price has superseded, with the old slot free for it to rotate
		// into. Its collateral is not held, which the charge does not look at.
		set_load_deposit_ledger::<T>(
			instance_id,
			Some(DepositTier {
				asset_id: asset_id.clone(),
				price: price.saturating_add(One::one()),
				count: 1,
			}),
			None,
		);

		#[block]
		{
			Pallet::<T>::charge_load_deposit(instance_id, 1)
				.expect("pot funded and the old slot is free");
		}

		let record = Instances::<T>::get(instance_id).expect("instance exists");
		assert_eq!(record.current_load_deposit.map(|tier| tier.count), Some(1));
		assert!(record.old_load_deposit.is_some());
		Ok(())
	}

	/// Worst case: both tiers are walked, in distinct currencies, so the settlement releases
	/// twice and drops both slots.
	#[benchmark]
	fn settle_load_deposits() -> Result<(), BenchmarkError> {
		let (instance_id, _creator) = setup_sponsored_instance::<T>();
		let old = funded_held_tier::<T>(instance_id, 0);
		let current = funded_held_tier::<T>(instance_id, 1);
		set_load_deposit_ledger::<T>(instance_id, Some(current), Some(old));

		#[block]
		{
			Pallet::<T>::settle_load_deposits(instance_id, 2);
		}

		let record = Instances::<T>::get(instance_id).expect("instance exists");
		assert!(record.old_load_deposit.is_none());
		assert!(record.current_load_deposit.is_none());
		Ok(())
	}

	/// The benchmark of reading the storage item `Instances`.
	#[benchmark]
	fn read_instance() -> Result<(), BenchmarkError> {
		let (instance_id, _creator) = setup_sponsored_instance::<T>();
		set_load_deposit_ledger::<T>(
			instance_id,
			Some(deposit_tier::<T>(1)),
			Some(deposit_tier::<T>(0)),
		);

		#[block]
		{
			Instances::<T>::get(instance_id);
		}

		Ok(())
	}

	/// Worst case: both tiers are in distinct currencies, neither of them the new one, so the
	/// collapse releases twice and takes the whole new requirement fresh (the top-up branch).
	#[benchmark]
	fn collapse_load_deposits() -> Result<(), BenchmarkError> {
		let (instance_id, creator) = setup_sponsored_instance::<T>();
		let old = funded_held_tier::<T>(instance_id, 0);
		let current = funded_held_tier::<T>(instance_id, 1);
		set_load_deposit_ledger::<T>(instance_id, Some(current), Some(old));

		// The configured deposit is in yet another asset_id, so the collapse releases both tiers
		// and takes the whole new requirement fresh out of the pot's free balance.
		let (new_asset_id, new_price) = T::LoadDeposit::get();
		let pot = Pallet::<T>::pot_account(instance_id);
		fund_load_deposit_asset::<T>(&pot);
		let _ = &creator;

		let caller: T::AccountId = account("collapser", 0, 0);

		#[extrinsic_call]
		_(SystemOrigin::Signed(caller), instance_id);

		let record = Instances::<T>::get(instance_id).expect("instance exists");
		let collapsed = record.current_load_deposit.expect("ledger collapsed");
		assert_eq!(collapsed.asset_id, new_asset_id);
		assert_eq!(collapsed.price, new_price);
		assert_eq!(collapsed.count, 2);
		assert!(record.old_load_deposit.is_none());
		Ok(())
	}

	/// Worst case: both tiers are in distinct currencies, so the release walks two of them.
	#[benchmark]
	fn make_instance_sufficient() -> Result<(), BenchmarkError> {
		let (instance_id, _creator) = setup_sponsored_instance::<T>();
		let old = funded_held_tier::<T>(instance_id, 0);
		let current = funded_held_tier::<T>(instance_id, 1);
		set_load_deposit_ledger::<T>(instance_id, Some(current), Some(old));
		let origin = T::AdminOrigin::try_successful_origin().unwrap();

		assert!(
			Instances::<T>::get(instance_id).expect("instance exists").creator.is_some(),
			"the measured worst case releases a creation deposit"
		);

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, instance_id);

		let record = Instances::<T>::get(instance_id).expect("instance exists");
		assert_eq!(record.mode, InstanceMode::Sufficient);
		assert!(record.current_load_deposit.is_none());
		assert!(record.old_load_deposit.is_none());
		// The creation deposit is returned, which is what the measured worst case includes.
		assert!(record.creator.is_none());
		Ok(())
	}

	#[benchmark]
	fn make_instance_sponsored() -> Result<(), BenchmarkError> {
		let asset_id = T::BenchmarkHelper::setup_asset_without_instance();
		let asset_unit: FungiblesBalanceOf<T> =
			(1u32 << T::MinimumExponent::get().unsigned_abs() as u32).into();
		let create_origin = T::AdminOrigin::try_successful_origin().unwrap();
		Pallet::<T>::create_sufficient_instance(create_origin.clone(), asset_id, asset_unit)
			.unwrap();

		#[extrinsic_call]
		_(create_origin as T::RuntimeOrigin, INSTANCE_ID);

		assert_eq!(
			Instances::<T>::get(INSTANCE_ID).expect("instance exists").mode,
			InstanceMode::Sponsored
		);
		Ok(())
	}

	#[benchmark]
	fn clean_recycler(
		// Number of members in the ring.
		n: Linear<1, { T::RecyclerRingExponent::get().ring_capacity() }>,
		// Number of unloaded aliases.
		m: Linear<0, { T::RecyclerRingExponent::get().ring_capacity() }>,
	) -> Result<(), BenchmarkError> {
		// Note: m > n is impossible in practice (can't have more unloaded than members), but the
		// benchmark is still valid because the cost depends on iterating over the unloaded
		// entries and, whenever coins remain recoverable, building the unloaded-aliases trie
		// root over the m entries and recording the archival commitment, independent of the
		// actual member count. The setup pads the ring to full capacity, so the archival branch
		// (including `unloaded_aliases_root`) runs for every point of the `m` sweep except
		// m == capacity (where nothing remains recoverable and it is legitimately skipped), and
		// its cost is captured by the `m` slope.
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		// Fill ring 0 with n members. This advances CurrentRingIndex to 1 and sets
		// immutable_since on ring 0.
		let (_index, _revision, _members) = setup_built_recycler::<T>(value, n, 0);
		let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);

		// Insert m unloaded alias-state entries to simulate consumed aliases.
		// This captures the cost of iterating over unloaded entries in `clean_unchecked`.
		let ring_index: RingIndex = 0;
		for i in 0..m {
			let mut alias: Alias = [0u8; 32];
			alias[0..4].copy_from_slice(&i.to_le_bytes());
			RecyclerAliasStates::<T>::insert(
				(INSTANCE_ID, value, ring_index, alias),
				AliasState::Unloaded,
			);
		}
		// Keep the counter in step with the entries written above; `clean_unchecked` compares the
		// two.
		RecyclersUnloadedCount::<T>::insert((INSTANCE_ID, value, ring_index), m);

		// Advance time past expiration
		let status = T::MemberService::ring_status(&identifier, 0).expect("ring exists");
		let immutable_since = status.immutable_since.expect("ring should be immutable") as u32;
		let expiration = T::RecyclerExpirationTime::get();
		T::BenchmarkHelper::set_time(core::time::Duration::from_secs(
			(immutable_since + expiration + 1) as u64,
		));

		#[extrinsic_call]
		_(SystemOrigin::Authorized, INSTANCE_ID, value);

		assert_eq!(RecyclersLastRemovedRingIndex::<T>::get(INSTANCE_ID, value), Some(0));
		// If some coins weren't unloaded, the recycler is archived.
		assert_eq!(
			RecyclersArchives::<T>::contains_key((INSTANCE_ID, value, ring_index)),
			m < status.total,
		);

		Ok(())
	}

	#[benchmark]
	fn clean_consumed_free_token(
		n: Linear<0, { pallet::CLEAN_CONSUMED_FREE_TOKEN_LIMIT }>,
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// Compute an expired period (period 0 is expired when time is set to 3600 by common_setup)
		let expired_period = 0u32;

		// Insert n consumed tokens for the expired period
		for i in 0..n {
			// Create unique aliases by encoding i into different positions
			let mut alias: Alias = [0u8; 32];
			alias[0..4].copy_from_slice(&i.to_le_bytes());
			ConsumedFreeUnloadTokens::<T>::insert(expired_period, alias, ());
		}

		// Verify tokens are to be removed
		assert_eq!(ConsumedFreeUnloadTokens::<T>::iter_prefix(expired_period).count(), n as usize);

		#[extrinsic_call]
		_(SystemOrigin::Authorized, expired_period);

		// Verify tokens were cleaned
		assert!(ConsumedFreeUnloadTokens::<T>::iter_prefix(expired_period).next().is_none());

		Ok(())
	}

	#[benchmark]
	fn clean_paid_unload_token_ring(
		n: Linear<1, { T::PaidUnloadTokenRingExponent::get().ring_capacity() }>,
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// Setup and build a paid token ring with n members
		let (period, _index, _members) = setup_built_paid_token_ring::<T>(n, 0);

		// Advance time past expiration
		let expiration_time = (period + 1)
			.saturating_mul(T::PaidUnloadTokenTimePeriod::get())
			.saturating_add(T::PaidUnloadTokenRingExpirationTime::get());
		T::BenchmarkHelper::set_time(core::time::Duration::from_secs(expiration_time as u64 + 1));

		let ring_index: RingIndex = 0;

		#[extrinsic_call]
		_(SystemOrigin::Authorized, period, ring_index);

		assert_eq!(
			PaidUnloadTokenNextRingToClean::<T>::get(BigEndianPeriod::from(period)),
			Some(ring_index + 1)
		);

		Ok(())
	}

	#[benchmark]
	fn delete_expired_paid_unload_token_collection() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// Setup and build a paid token ring
		let (period, _index, _members) = setup_built_paid_token_ring::<T>(4, 0);

		// Advance time past expiration
		let expiration_time = (period + 1)
			.saturating_mul(T::PaidUnloadTokenTimePeriod::get())
			.saturating_add(T::PaidUnloadTokenRingExpirationTime::get());
		T::BenchmarkHelper::set_time(core::time::Duration::from_secs(expiration_time as u64 + 1));

		let ring_index: RingIndex = 0;
		let alias: Alias = [1u8; 32];
		// Insert a consumed token to trigger the worst case: the dusting path.
		PaidUnloadTokenConsumed::<T>::insert(
			(BigEndianPeriod::from(period), ring_index, alias),
			(),
		);

		Pallet::<T>::clean_paid_unload_token_ring(
			SystemOrigin::Authorized.into(),
			period,
			ring_index,
		)?;

		#[extrinsic_call]
		_(SystemOrigin::Authorized, period);

		assert!(!PaidTokenCollectionsCreated::<T>::contains_key(BigEndianPeriod::from(period)));
		// Verify the dusting flag was set (worst case)
		assert!(PaidUnloadTokenDusting::<T>::contains_key(BigEndianPeriod::from(period)));

		Ok(())
	}

	#[benchmark]
	fn clean_recycler_dust(
		n: Linear<0, { pallet::DUST_CLEANUP_BATCH_SIZE }>,
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let ring_index: RingIndex = 0;

		// Insert n unloaded alias-state entries for this (value, ring_index)
		for i in 0..n {
			let mut alias: Alias = [0u8; 32];
			alias[0..4].copy_from_slice(&i.to_le_bytes());
			RecyclerAliasStates::<T>::insert(
				(INSTANCE_ID, value, ring_index, alias),
				AliasState::Unloaded,
			);
		}

		// Set the dusting flag so the extrinsic's authorize check passes
		RecyclersDusting::<T>::insert((INSTANCE_ID, value, ring_index), ());

		#[extrinsic_call]
		_(SystemOrigin::Authorized);

		// All entries should be removed (n <= DUST_CLEANUP_BATCH_SIZE)
		assert_eq!(
			RecyclerAliasStates::<T>::iter_prefix((INSTANCE_ID, value, ring_index))
				.filter(|(_, state)| matches!(state, AliasState::Unloaded))
				.count(),
			0
		);

		Ok(())
	}

	#[benchmark]
	fn clean_paid_unload_token_dust(
		n: Linear<0, { pallet::DUST_CLEANUP_BATCH_SIZE }>,
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let period: Period = 0;
		let ring_index: RingIndex = 0;

		// Insert n entries into PaidUnloadTokenConsumed for this (period, ring_index)
		for i in 0..n {
			let mut alias: Alias = [0u8; 32];
			alias[0..4].copy_from_slice(&i.to_le_bytes());
			PaidUnloadTokenConsumed::<T>::insert(
				(BigEndianPeriod::from(period), ring_index, alias),
				(),
			);
		}

		// Set the dusting flag so the extrinsic's authorize check passes
		PaidUnloadTokenDusting::<T>::insert(BigEndianPeriod::from(period), ());

		#[extrinsic_call]
		_(SystemOrigin::Authorized);

		// All entries should be removed (n <= DUST_CLEANUP_BATCH_SIZE)
		assert_eq!(
			PaidUnloadTokenConsumed::<T>::iter_prefix((BigEndianPeriod::from(period),)).count(),
			0
		);

		Ok(())
	}

	// ==================== UnloadToken-origin extrinsics ====================

	/// Each unload call is benchmarked at the fixed alias counts 1, 2, 4, 8, 16, 32 and its
	/// maximum, with no `Linear` component for the count. Ring-VRF batch verification is sublinear
	/// in the proof count, so a linear fit over the whole range misprices small batches; the
	/// pallet interpolates between the samples instead, see `crate::weight_interpolation`.
	///
	/// `unload_recycler_into_coin` accepts a power of two aliases, so its maximum is the largest
	/// power of two within the per-ring alias limit.
	fn prepare_unload_recycler_into_coin<T: Config>(
		n: u32,
	) -> (impl FnOnce() -> Result<(), BenchmarkError>, T::AccountId) {
		let (aliases, bounded_proofs, value, index, revision, dest, _asset_amount) =
			setup_single_recycler_unload::<T>(n, 1, UnloadFeeBenchMode::Prepaid);
		let to = dest.clone();
		let call = move || -> Result<(), BenchmarkError> {
			Pallet::<T>::unload_recycler_into_coin(
				Origin::UnloadToken {
					alias_proofs: bounded_proofs,
					proven_msg: [0u8; 32],
					fee: UnloadFee::Prepaid,
				}
				.into(),
				INSTANCE_ID,
				aliases,
				value,
				index,
				revision,
				to,
			)?;
			Ok(())
		};
		(call, dest)
	}

	#[benchmark]
	fn unload_recycler_into_coin_1() -> Result<(), BenchmarkError> {
		let (call, dest) = prepare_unload_recycler_into_coin::<T>(1);

		#[block]
		{
			call()?;
		}

		assert!(CoinsByOwner::<T>::contains_key(&dest));
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coin_2() -> Result<(), BenchmarkError> {
		let (call, dest) = prepare_unload_recycler_into_coin::<T>(2);

		#[block]
		{
			call()?;
		}

		assert!(CoinsByOwner::<T>::contains_key(&dest));
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coin_4() -> Result<(), BenchmarkError> {
		let (call, dest) = prepare_unload_recycler_into_coin::<T>(4);

		#[block]
		{
			call()?;
		}

		assert!(CoinsByOwner::<T>::contains_key(&dest));
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coin_8() -> Result<(), BenchmarkError> {
		let (call, dest) = prepare_unload_recycler_into_coin::<T>(8);

		#[block]
		{
			call()?;
		}

		assert!(CoinsByOwner::<T>::contains_key(&dest));
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coin_16() -> Result<(), BenchmarkError> {
		if 16 > Pallet::<T>::max_aliases_per_coin_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, dest) = prepare_unload_recycler_into_coin::<T>(16);
		#[block]
		{
			call()?;
		}
		assert!(CoinsByOwner::<T>::contains_key(&dest));
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coin_32() -> Result<(), BenchmarkError> {
		if 32 > Pallet::<T>::max_aliases_per_coin_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, dest) = prepare_unload_recycler_into_coin::<T>(32);
		#[block]
		{
			call()?;
		}
		assert!(CoinsByOwner::<T>::contains_key(&dest));
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coin_max() -> Result<(), BenchmarkError> {
		let (call, dest) =
			prepare_unload_recycler_into_coin::<T>(Pallet::<T>::max_aliases_per_coin_unload());

		#[block]
		{
			call()?;
		}

		assert!(CoinsByOwner::<T>::contains_key(&dest));
		Ok(())
	}

	/// Sets up a `Prepaid` unload of `n` aliases into the external asset. Returns the call, the
	/// destination and the amount it must receive.
	fn prepare_unload_recycler_into_external_asset_prepaid<T: Config>(
		n: u32,
	) -> (impl FnOnce() -> Result<(), BenchmarkError>, T::AccountId, FungiblesBalanceOf<T>) {
		let (aliases, bounded_proofs, value, index, revision, dest, asset_amount) =
			setup_single_recycler_unload::<T>(n, 2, UnloadFeeBenchMode::Prepaid);
		let to = dest.clone();
		let call = move || -> Result<(), BenchmarkError> {
			Pallet::<T>::unload_recycler_into_external_asset(
				Origin::UnloadToken {
					alias_proofs: bounded_proofs,
					proven_msg: [0u8; 32],
					fee: UnloadFee::Prepaid,
				}
				.into(),
				INSTANCE_ID,
				aliases,
				value,
				index,
				revision,
				to,
				Zero::zero(),
			)?;
			Ok(())
		};
		(call, dest, asset_amount.saturating_mul(n.into()))
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_prepaid_1() -> Result<(), BenchmarkError> {
		let (call, dest, expected) = prepare_unload_recycler_into_external_asset_prepaid::<T>(1);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_prepaid_2() -> Result<(), BenchmarkError> {
		let (call, dest, expected) = prepare_unload_recycler_into_external_asset_prepaid::<T>(2);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_prepaid_4() -> Result<(), BenchmarkError> {
		let (call, dest, expected) = prepare_unload_recycler_into_external_asset_prepaid::<T>(4);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_prepaid_8() -> Result<(), BenchmarkError> {
		let (call, dest, expected) = prepare_unload_recycler_into_external_asset_prepaid::<T>(8);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_prepaid_16() -> Result<(), BenchmarkError> {
		if 16 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, dest, expected) = prepare_unload_recycler_into_external_asset_prepaid::<T>(16);
		#[block]
		{
			call()?;
		}
		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_prepaid_32() -> Result<(), BenchmarkError> {
		if 32 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, dest, expected) = prepare_unload_recycler_into_external_asset_prepaid::<T>(32);
		#[block]
		{
			call()?;
		}
		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_prepaid_max() -> Result<(), BenchmarkError> {
		let (call, dest, expected) = prepare_unload_recycler_into_external_asset_prepaid::<T>(
			Pallet::<T>::max_aliases_per_unload(),
		);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	/// The balances a `FromOutput` unload moves: the destination gains the output net of the fee
	/// and the fee destination gains the fee.
	struct FromOutputBalances<T: Config> {
		dest: T::AccountId,
		dest_before: FungiblesBalanceOf<T>,
		fee_dest: T::AccountId,
		fee_dest_before: NativeBalanceOf<T>,
	}

	impl<T: Config> FromOutputBalances<T> {
		fn record(dest: T::AccountId) -> Self {
			let fee_dest = T::FeeDestination::get();
			Self {
				dest_before: T::Fungibles::balance(asset_id::<T>(), &dest),
				fee_dest_before: T::NativeFungible::balance(&fee_dest),
				dest,
				fee_dest,
			}
		}

		/// Both balances grew; the destination by less than `output` when given, since the fee
		/// came out of it.
		fn assert_moved(&self, output: Option<FungiblesBalanceOf<T>>) {
			let dest_balance = T::Fungibles::balance(asset_id::<T>(), &self.dest);
			assert!(dest_balance > self.dest_before);
			if let Some(output) = output {
				assert!(dest_balance < output);
			}
			assert!(T::NativeFungible::balance(&self.fee_dest) > self.fee_dest_before);
		}
	}

	/// Sets up a `FromOutput` unload of `n` aliases into the external asset. The extension
	/// pre-marks the first alias, so the call verifies `n - 1` proofs and moves the fee.
	///
	/// At `n = 1` the single alias is the pre-marked one: the call unloads no ring and touches no
	/// ring-unload storage, so the `_1` sample is much cheaper than `_2`. The same holds for the
	/// `FromOutput` samples of the other unload calls.
	fn prepare_unload_recycler_into_external_asset_from_output<T: Config>(
		n: u32,
	) -> (impl FnOnce() -> Result<(), BenchmarkError>, FromOutputBalances<T>) {
		let (aliases, bounded_proofs, value, index, revision, dest, _asset_amount) =
			setup_single_recycler_unload::<T>(n, 2, UnloadFeeBenchMode::FromOutput);
		let balances = FromOutputBalances::<T>::record(dest.clone());
		let max_fee = Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, 1)
			.expect("fee conversion is set up by `common_setup`");
		let call = move || -> Result<(), BenchmarkError> {
			Pallet::<T>::unload_recycler_into_external_asset(
				Origin::UnloadToken {
					alias_proofs: bounded_proofs,
					proven_msg: [0u8; 32],
					fee: UnloadFee::FromOutput {
						fee_recycler_value: value,
						fee_recycler_index: index,
					},
				}
				.into(),
				INSTANCE_ID,
				aliases,
				value,
				index,
				revision,
				dest,
				max_fee,
			)?;
			Ok(())
		};
		(call, balances)
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_from_output_1() -> Result<(), BenchmarkError> {
		let (call, balances) = prepare_unload_recycler_into_external_asset_from_output::<T>(1);

		#[block]
		{
			call()?;
		}

		balances.assert_moved(None);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_from_output_2() -> Result<(), BenchmarkError> {
		let (call, balances) = prepare_unload_recycler_into_external_asset_from_output::<T>(2);

		#[block]
		{
			call()?;
		}

		balances.assert_moved(None);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_from_output_4() -> Result<(), BenchmarkError> {
		let (call, balances) = prepare_unload_recycler_into_external_asset_from_output::<T>(4);

		#[block]
		{
			call()?;
		}

		balances.assert_moved(None);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_from_output_8() -> Result<(), BenchmarkError> {
		let (call, balances) = prepare_unload_recycler_into_external_asset_from_output::<T>(8);

		#[block]
		{
			call()?;
		}

		balances.assert_moved(None);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_from_output_16() -> Result<(), BenchmarkError> {
		if 16 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, balances) = prepare_unload_recycler_into_external_asset_from_output::<T>(16);
		#[block]
		{
			call()?;
		}
		balances.assert_moved(None);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_from_output_32() -> Result<(), BenchmarkError> {
		if 32 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, balances) = prepare_unload_recycler_into_external_asset_from_output::<T>(32);
		#[block]
		{
			call()?;
		}
		balances.assert_moved(None);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_from_output_max() -> Result<(), BenchmarkError> {
		let (call, balances) = prepare_unload_recycler_into_external_asset_from_output::<T>(
			Pallet::<T>::max_aliases_per_unload(),
		);

		#[block]
		{
			call()?;
		}

		balances.assert_moved(None);
		Ok(())
	}

	/// What a mixed-output unload leaves behind: the aliases unloaded, the loaded coins
	/// registered and the external portion at the destination, net of the fee in `FromOutput`
	/// mode.
	struct MixedOutputExpectation<T: Config> {
		aliases: BoundedAliasesOf<T>,
		loaded_coins: BoundedVec<(Denomination, MemberOf<T>), T::MaxSplitOutputs>,
		input_value: Denomination,
		index: RingIndex,
		external_asset_amount: FungiblesBalanceOf<T>,
		balances: FromOutputBalances<T>,
	}

	impl<T: Config> MixedOutputExpectation<T> {
		fn assert_unloaded(&self, mode: UnloadFeeBenchMode) {
			match mode {
				UnloadFeeBenchMode::Prepaid => assert_eq!(
					T::Fungibles::balance(asset_id::<T>(), &self.balances.dest),
					self.external_asset_amount,
				),
				UnloadFeeBenchMode::FromOutput =>
					self.balances.assert_moved(Some(self.external_asset_amount)),
			}
			for alias in &self.aliases {
				assert!(matches!(
					RecyclerAliasStates::<T>::get((
						INSTANCE_ID,
						self.input_value,
						self.index,
						alias
					)),
					Some(AliasState::Unloaded),
				));
			}
			for (value, member_key) in &self.loaded_coins {
				assert_eq!(
					RecyclersCoinToRecycler::<T>::get(member_key),
					Some((INSTANCE_ID, *value))
				);
			}
		}
	}

	/// Sets up an unload of `a` aliases into `n` loaded coins of `g` denominations. In
	/// `FromOutput` mode the fee comes out of the external-asset portion and the remainder is
	/// burnt.
	fn prepare_unload_recycler_into_external_asset_and_loaded_coins<T: Config>(
		a: u32,
		g: u32,
		n: u32,
		mode: UnloadFeeBenchMode,
	) -> Result<
		(impl FnOnce() -> Result<(), BenchmarkError>, MixedOutputExpectation<T>),
		BenchmarkError,
	> {
		if fundable_group_bound::<T>(a, mode).is_none() {
			return Err(BenchmarkError::Skip);
		}
		let scenario =
			setup_unload_recycler_into_external_asset_and_loaded_coins::<T>(a, g, n, mode)?;
		let expectation = MixedOutputExpectation {
			aliases: scenario.aliases.clone(),
			loaded_coins: scenario.loaded_coins.clone(),
			input_value: scenario.input_value,
			index: scenario.index,
			external_asset_amount: scenario.external_asset_amount,
			balances: FromOutputBalances::<T>::record(scenario.dest.clone()),
		};
		let (fee, max_fee) = match mode {
			UnloadFeeBenchMode::Prepaid => (UnloadFee::Prepaid, Zero::zero()),
			UnloadFeeBenchMode::FromOutput => (
				UnloadFee::FromOutput {
					fee_recycler_value: scenario.input_value,
					fee_recycler_index: scenario.index,
				},
				Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, 1)
					.expect("fee conversion is set up by `common_setup`"),
			),
		};
		let call = move || -> Result<(), BenchmarkError> {
			Pallet::<T>::unload_recycler_into_external_asset_and_loaded_coins(
				Origin::UnloadToken {
					alias_proofs: scenario.alias_proofs,
					proven_msg: [0u8; 32],
					fee,
				}
				.into(),
				INSTANCE_ID,
				scenario.aliases,
				scenario.input_value,
				scenario.index,
				scenario.revision,
				scenario.dest,
				scenario.external_asset_amount,
				scenario.loaded_coins,
				max_fee,
			)?;
			Ok(())
		};
		Ok((call, expectation))
	}

	/// `g` counts distinct denominations and `n` counts all loaded coins. The range of `n` starts
	/// at the largest `g`, so every sample has an output per denomination.
	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_prepaid_1(
		g: Linear<1, { mixed_output_group_bound::<T>(1, UnloadFeeBenchMode::Prepaid) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(1, UnloadFeeBenchMode::Prepaid) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			1,
			g,
			n,
			UnloadFeeBenchMode::Prepaid,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_prepaid_2(
		g: Linear<1, { mixed_output_group_bound::<T>(2, UnloadFeeBenchMode::Prepaid) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(2, UnloadFeeBenchMode::Prepaid) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			2,
			g,
			n,
			UnloadFeeBenchMode::Prepaid,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_prepaid_4(
		g: Linear<1, { mixed_output_group_bound::<T>(4, UnloadFeeBenchMode::Prepaid) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(4, UnloadFeeBenchMode::Prepaid) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			4,
			g,
			n,
			UnloadFeeBenchMode::Prepaid,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_prepaid_8(
		g: Linear<1, { mixed_output_group_bound::<T>(8, UnloadFeeBenchMode::Prepaid) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(8, UnloadFeeBenchMode::Prepaid) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			8,
			g,
			n,
			UnloadFeeBenchMode::Prepaid,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_prepaid_16(
		g: Linear<1, { mixed_output_group_bound::<T>(16, UnloadFeeBenchMode::Prepaid) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(16, UnloadFeeBenchMode::Prepaid) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		if 16 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			16,
			g,
			n,
			UnloadFeeBenchMode::Prepaid,
		)?;
		#[block]
		{
			call()?;
		}
		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_prepaid_32(
		g: Linear<1, { mixed_output_group_bound::<T>(32, UnloadFeeBenchMode::Prepaid) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(32, UnloadFeeBenchMode::Prepaid) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		if 32 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			32,
			g,
			n,
			UnloadFeeBenchMode::Prepaid,
		)?;
		#[block]
		{
			call()?;
		}
		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_prepaid_max(
		g: Linear<
			1,
			{
				mixed_output_group_bound::<T>(
					Pallet::<T>::max_aliases_per_unload(),
					UnloadFeeBenchMode::Prepaid,
				)
			},
		>,
		n: Linear<
			{
				mixed_output_group_bound::<T>(
					Pallet::<T>::max_aliases_per_unload(),
					UnloadFeeBenchMode::Prepaid,
				)
			},
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			Pallet::<T>::max_aliases_per_unload(),
			g,
			n,
			UnloadFeeBenchMode::Prepaid,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_from_output_1(
		g: Linear<1, { mixed_output_group_bound::<T>(1, UnloadFeeBenchMode::FromOutput) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(1, UnloadFeeBenchMode::FromOutput) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			1,
			g,
			n,
			UnloadFeeBenchMode::FromOutput,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_from_output_2(
		g: Linear<1, { mixed_output_group_bound::<T>(2, UnloadFeeBenchMode::FromOutput) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(2, UnloadFeeBenchMode::FromOutput) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			2,
			g,
			n,
			UnloadFeeBenchMode::FromOutput,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_from_output_4(
		g: Linear<1, { mixed_output_group_bound::<T>(4, UnloadFeeBenchMode::FromOutput) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(4, UnloadFeeBenchMode::FromOutput) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			4,
			g,
			n,
			UnloadFeeBenchMode::FromOutput,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_from_output_8(
		g: Linear<1, { mixed_output_group_bound::<T>(8, UnloadFeeBenchMode::FromOutput) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(8, UnloadFeeBenchMode::FromOutput) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			8,
			g,
			n,
			UnloadFeeBenchMode::FromOutput,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_from_output_16(
		g: Linear<1, { mixed_output_group_bound::<T>(16, UnloadFeeBenchMode::FromOutput) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(16, UnloadFeeBenchMode::FromOutput) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		if 16 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			16,
			g,
			n,
			UnloadFeeBenchMode::FromOutput,
		)?;
		#[block]
		{
			call()?;
		}
		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_from_output_32(
		g: Linear<1, { mixed_output_group_bound::<T>(32, UnloadFeeBenchMode::FromOutput) }>,
		n: Linear<
			{ mixed_output_group_bound::<T>(32, UnloadFeeBenchMode::FromOutput) },
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		if 32 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			32,
			g,
			n,
			UnloadFeeBenchMode::FromOutput,
		)?;
		#[block]
		{
			call()?;
		}
		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_and_loaded_coins_from_output_max(
		g: Linear<
			1,
			{
				mixed_output_group_bound::<T>(
					Pallet::<T>::max_aliases_per_unload(),
					UnloadFeeBenchMode::FromOutput,
				)
			},
		>,
		n: Linear<
			{
				mixed_output_group_bound::<T>(
					Pallet::<T>::max_aliases_per_unload(),
					UnloadFeeBenchMode::FromOutput,
				)
			},
			{ T::MaxSplitOutputs::get() },
		>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_external_asset_and_loaded_coins::<T>(
			Pallet::<T>::max_aliases_per_unload(),
			g,
			n,
			UnloadFeeBenchMode::FromOutput,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	/// Sets up a signed unload of `n` aliases from one recycler. Returns the call, the
	/// destination and the amount it must receive.
	fn prepare_unload_recycler_into_external_asset_non_anonymous<T: Config>(
		n: u32,
	) -> (impl FnOnce() -> Result<(), BenchmarkError>, T::AccountId, FungiblesBalanceOf<T>) {
		let (input, bounded_proofs, caller, dest, asset_amount) =
			setup_single_recycler_unload_non_anonymous::<T>(n);
		let max_fee = Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, 1)
			.expect("fee conversion is set up by `common_setup`");
		let to = dest.clone();
		let call = move || -> Result<(), BenchmarkError> {
			Pallet::<T>::unload_recycler_into_external_asset_non_anonymous(
				frame_system::RawOrigin::Signed(caller).into(),
				INSTANCE_ID,
				input,
				bounded_proofs,
				to,
				FeeCurrency::ExternalAsset,
				max_fee,
			)?;
			Ok(())
		};
		(call, dest, asset_amount.saturating_mul(n.into()))
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_non_anonymous_1() -> Result<(), BenchmarkError> {
		let (call, dest, expected) =
			prepare_unload_recycler_into_external_asset_non_anonymous::<T>(1);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_non_anonymous_2() -> Result<(), BenchmarkError> {
		let (call, dest, expected) =
			prepare_unload_recycler_into_external_asset_non_anonymous::<T>(2);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_non_anonymous_4() -> Result<(), BenchmarkError> {
		let (call, dest, expected) =
			prepare_unload_recycler_into_external_asset_non_anonymous::<T>(4);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_non_anonymous_8() -> Result<(), BenchmarkError> {
		let (call, dest, expected) =
			prepare_unload_recycler_into_external_asset_non_anonymous::<T>(8);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_non_anonymous_16() -> Result<(), BenchmarkError> {
		if 16 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, dest, expected) =
			prepare_unload_recycler_into_external_asset_non_anonymous::<T>(16);
		#[block]
		{
			call()?;
		}
		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_non_anonymous_32() -> Result<(), BenchmarkError> {
		if 32 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, dest, expected) =
			prepare_unload_recycler_into_external_asset_non_anonymous::<T>(32);
		#[block]
		{
			call()?;
		}
		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_external_asset_non_anonymous_max() -> Result<(), BenchmarkError> {
		let (call, dest, expected) = prepare_unload_recycler_into_external_asset_non_anonymous::<T>(
			Pallet::<T>::max_aliases_per_unload(),
		);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	/// Sets up a signed unload of one alias from each of `n` distinct recycler rings.
	/// Returns the call, the destination and the amount it must receive.
	///
	/// One alias per recycler is the worst case per alias: aliases sharing a recycler share its
	/// ring verification. The pallet samples through `MaxConsolidation`, the dispatch input bound.
	fn prepare_unload_recyclers_into_external_asset_non_anonymous<T: Config>(
		n: u32,
	) -> (impl FnOnce() -> Result<(), BenchmarkError>, T::AccountId, FungiblesBalanceOf<T>) {
		let (inputs, bounded_proofs, caller, dest, total_asset_amount) =
			setup_multi_recycler_unload_non_anonymous::<T>(n);
		let max_fee = Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, n)
			.expect("fee conversion is set up by `common_setup`");
		let to = dest.clone();
		let call = move || -> Result<(), BenchmarkError> {
			Pallet::<T>::unload_recyclers_into_external_asset_non_anonymous(
				frame_system::RawOrigin::Signed(caller).into(),
				INSTANCE_ID,
				inputs,
				bounded_proofs,
				to,
				FeeCurrency::ExternalAsset,
				max_fee,
			)?;
			Ok(())
		};
		(call, dest, total_asset_amount)
	}

	#[benchmark]
	fn unload_recyclers_into_external_asset_non_anonymous_1() -> Result<(), BenchmarkError> {
		let (call, dest, expected) =
			prepare_unload_recyclers_into_external_asset_non_anonymous::<T>(1);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recyclers_into_external_asset_non_anonymous_2() -> Result<(), BenchmarkError> {
		let (call, dest, expected) =
			prepare_unload_recyclers_into_external_asset_non_anonymous::<T>(2);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recyclers_into_external_asset_non_anonymous_4() -> Result<(), BenchmarkError> {
		let (call, dest, expected) =
			prepare_unload_recyclers_into_external_asset_non_anonymous::<T>(4);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recyclers_into_external_asset_non_anonymous_8() -> Result<(), BenchmarkError> {
		let (call, dest, expected) =
			prepare_unload_recyclers_into_external_asset_non_anonymous::<T>(8);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recyclers_into_external_asset_non_anonymous_16() -> Result<(), BenchmarkError> {
		if 16 > T::MaxConsolidation::get() {
			return Err(BenchmarkError::Skip);
		}
		let (call, dest, expected) =
			prepare_unload_recyclers_into_external_asset_non_anonymous::<T>(16);
		#[block]
		{
			call()?;
		}
		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recyclers_into_external_asset_non_anonymous_32() -> Result<(), BenchmarkError> {
		if 32 > T::MaxConsolidation::get() {
			return Err(BenchmarkError::Skip);
		}
		let (call, dest, expected) =
			prepare_unload_recyclers_into_external_asset_non_anonymous::<T>(32);
		#[block]
		{
			call()?;
		}
		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	#[benchmark]
	fn unload_recyclers_into_external_asset_non_anonymous_max() -> Result<(), BenchmarkError> {
		let (call, dest, expected) = prepare_unload_recyclers_into_external_asset_non_anonymous::<T>(
			T::MaxConsolidation::get(),
		);

		#[block]
		{
			call()?;
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), expected);
		Ok(())
	}

	/// Sets up a fresh signer that holds exactly the fee for `count` recyclers, and returns it with
	/// a `max_fee` equal to that fee.
	///
	/// The fee check passes and the withdrawal fails, because it must keep the signer alive. No fee
	/// failure occurs later in the call, so this path upper-bounds every fee failure. The quote is
	/// outside the measured block because the call quotes again.
	fn set_up_signer_holding_only_the_fee<T: Config>(
		count: u32,
	) -> (T::AccountId, FungiblesBalanceOf<T>) {
		let fee = Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, count)
			.expect("fee conversion is set up by `common_setup`");
		let signer: T::AccountId = account("only_the_fee", 0, 0);
		T::BenchmarkHelper::fund_account(&signer, fee);
		(signer, fee)
	}

	/// The early exit `unload_recyclers_into_external_asset_non_anonymous` takes when the signer
	/// cannot pay the fee, which it refunds down to.
	///
	/// The signer differs from the account that the proofs bind. The call charges the fee before
	/// it verifies a proof, so the measured path is the same.
	///
	/// One constant weight covers 1 to `MaxConsolidation` inputs, so the benchmark measures the
	/// largest. The call iterates `inputs` before it charges the fee.
	#[benchmark]
	fn unload_recyclers_into_external_asset_non_anonymous_fee_fail() -> Result<(), BenchmarkError> {
		let count = T::MaxConsolidation::get();
		let (inputs, bounded_proofs, _caller, dest, _total_asset_amount) =
			setup_multi_recycler_unload_non_anonymous::<T>(count);
		let (caller, max_fee) = set_up_signer_holding_only_the_fee::<T>(count);

		let result;
		#[block]
		{
			result = Pallet::<T>::unload_recyclers_into_external_asset_non_anonymous(
				frame_system::RawOrigin::Signed(caller).into(),
				INSTANCE_ID,
				inputs,
				bounded_proofs,
				dest,
				FeeCurrency::ExternalAsset,
				max_fee,
			);
		}

		assert_eq!(
			result.map(|_| ()).map_err(|e| e.error),
			Err(TokenError::NotExpendable.into()),
			"the call must be rejected on the fee withdrawal",
		);

		Ok(())
	}

	/// The early exit `unload_archived_recycler_into_external_asset` takes when the signer cannot
	/// pay the fee, which it refunds down to.
	///
	/// The signer differs from the account that the proofs bind. The call charges the fee before
	/// it verifies a proof, so the measured path is the same.
	#[benchmark]
	fn unload_archived_recycler_into_external_asset_fee_fail() -> Result<(), BenchmarkError> {
		let (input, bounded_proofs, _caller, dest, _asset_amount) =
			setup_single_recycler_unload_non_anonymous::<T>(1);
		let recycler_root = Pallet::<T>::recycler_ring_root(INSTANCE_ID, input.value, input.index)
			.expect("the ring root exists");
		let alias_proof = bounded_proofs.into_iter().next().expect("one proof was generated");
		let (caller, max_fee) = set_up_signer_holding_only_the_fee::<T>(1);

		let result;
		#[block]
		{
			result = Pallet::<T>::unload_archived_recycler_into_external_asset(
				frame_system::RawOrigin::Signed(caller).into(),
				INSTANCE_ID,
				input.value,
				input.index,
				recycler_root,
				H256::zero(),
				alias_proof,
				Default::default(),
				dest,
				FeeCurrency::ExternalAsset,
				max_fee,
			);
		}

		assert_eq!(
			result.map(|_| ()).map_err(|e| e.error),
			Err(TokenError::NotExpendable.into()),
			"the call must be rejected on the fee withdrawal",
		);

		Ok(())
	}

	/// A trie proof padded to the bounds a dispatch accepts.
	///
	/// `into_memory_db` hashes every supplied node before validation and tolerates extraneous
	/// nodes, so an accepted proof can carry `MAX_TRIE_PROOF_NODES` nodes of `MAX_TRIE_NODE_LEN`
	/// bytes. Hashing one upper-bounds that cost for any accepted proof.
	fn worst_case_trie_proof() -> Vec<Vec<u8>> {
		(0..crate::MAX_TRIE_PROOF_NODES)
			.map(|i| {
				let mut node = alloc::vec![0u8; crate::MAX_TRIE_NODE_LEN as usize];
				node[..4].copy_from_slice(&i.to_le_bytes());
				node
			})
			.collect::<Vec<_>>()
	}

	/// An archived recycler ring and the arguments that recover one coin from it.
	struct ArchivedRecyclerUnload<T: Config> {
		value: Denomination,
		index: RingIndex,
		recycler_root: MembersOf<T>,
		unloaded_root: H256,
		alias_proof: ProofOf<T>,
		non_inclusion_proof: crate::testing_utils::BoundedTrieProof,
		caller: T::AccountId,
		dest: T::AccountId,
		/// The asset amount `dest` receives. The pallet account is funded with it.
		asset_amount: FungiblesBalanceOf<T>,
		/// The archive's recoverable count before the unload.
		member_count: u32,
	}

	/// Archive a full-capacity ring with every member but one already unloaded, and build the
	/// proofs that recover the remaining one.
	///
	/// The signer's fee is not funded here, it differs per [`FeeCurrency`].
	fn setup_archived_recycler_unload<T: Config>() -> ArchivedRecyclerUnload<T> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		// Build a ring; member 0 will recover, the rest form the committed unloaded set.
		let (index, _revision, members) = setup_built_recycler::<T>(value, 1, 0);
		let recycler_root =
			Pallet::<T>::recycler_ring_root(INSTANCE_ID, value, index).expect("ring root exists");

		let member_keys: Vec<MemberOf<T>> = members.iter().map(|(_, m)| m.clone()).collect();
		let unloaded: Vec<Alias> = members[1..]
			.iter()
			.map(|(s, _)| {
				CryptoOf::<T>::alias_in_context(s, pallet::UNLOADING_RECYCLER_CONTEXT.as_ref())
					.expect("alias")
			})
			.collect();

		let caller: T::AccountId = account("caller", 0, 0);
		let dest: T::AccountId = account("dest", 1, 0);
		let proven_msg = Pallet::<T>::unload_archived_proof_message(&caller);
		let (alias_proof, alias) =
			generate_alias_proof::<T>(&members[0].0, &member_keys, &proven_msg);

		// Build the unloaded-aliases trie and a recovery proof for `alias` (see the helper for why
		// the insert path is recorded rather than a plain lookup proof).
		let (unloaded_root, proof_nodes) =
			crate::testing_utils::unloaded_root_and_non_inclusion_proof(&unloaded, &alias);
		let non_inclusion_proof = crate::testing_utils::to_bounded_proof(proof_nodes);

		// Archive the ring with all members recoverable.
		let commitment = archive_commitment(unloaded_root, &recycler_root);
		let member_count = members.len() as u32;
		RecyclersArchives::<T>::insert(
			(INSTANCE_ID, value, index),
			ArchivedRecycler { commitment, remaining: member_count },
		);

		// Back the recoverable value.
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");
		fund_pallet_account::<T>(asset_amount);

		ArchivedRecyclerUnload {
			value,
			index,
			recycler_root,
			unloaded_root,
			alias_proof,
			non_inclusion_proof,
			caller,
			dest,
			asset_amount,
			member_count,
		}
	}

	/// Worst-case notes, shared with `unload_archived_recycler_into_external_asset_fee_native`:
	/// - Ring at full capacity; unloaded trie holds all members but one (the max for a ring);
	///   `dest` is a fresh account (asset-account creation). Ring-VRF validation is constant-cost
	///   and invalid proofs cost no more than the valid one benchmarked here. The trie traversal is
	///   hash-addressed from the committed root, so its depth cannot be inflated beyond the real
	///   trie's.
	/// - The measured block dispatches with the honest proof and then hashes a padded one, see
	///   `worst_case_trie_proof`.
	///
	/// This is the heavier fee branch: it quotes the asset and converts it into the native fee.
	#[benchmark]
	fn unload_archived_recycler_into_external_asset_fee_external_asset(
	) -> Result<(), BenchmarkError> {
		let ArchivedRecyclerUnload {
			value,
			index,
			recycler_root,
			unloaded_root,
			alias_proof,
			non_inclusion_proof,
			caller,
			dest,
			asset_amount,
			member_count,
		} = setup_archived_recycler_unload::<T>();

		let fee = Pallet::<T>::quote_paid_unload_token_fee_in_asset(INSTANCE_ID).expect("fee");
		T::BenchmarkHelper::fund_account(&caller, fee.saturating_mul(2u32.into()));
		T::BenchmarkHelper::fund_account(&T::FeeDestination::get(), fee);

		let max_fee = Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, 1)
			.expect("fee conversion is set up by `common_setup`");
		let worst_case_proof = worst_case_trie_proof();

		#[block]
		{
			Pallet::<T>::unload_archived_recycler_into_external_asset(
				frame_system::RawOrigin::Signed(caller).into(),
				INSTANCE_ID,
				value,
				index,
				recycler_root,
				unloaded_root,
				alias_proof,
				non_inclusion_proof,
				dest.clone(),
				FeeCurrency::ExternalAsset,
				max_fee,
			)?;

			// Additionally benchmark the worst-case proof hashing.
			let db = sp_trie::StorageProof::new(worst_case_proof)
				.into_memory_db::<sp_runtime::traits::BlakeTwo256>();
			core::hint::black_box(&db);
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), asset_amount);
		assert_eq!(
			RecyclersArchives::<T>::get((INSTANCE_ID, value, index))
				.expect("still archived")
				.remaining,
			member_count - 1,
		);

		Ok(())
	}

	/// The [`FeeCurrency::Native`] branch of
	/// [`Pallet::unload_archived_recycler_into_external_asset`].
	///
	/// Worst-case notes match `unload_archived_recycler_into_external_asset_fee_external_asset`.
	/// This branch charges the native fee directly, so it skips the asset quote and the
	/// asset-to-native conversion.
	#[benchmark]
	fn unload_archived_recycler_into_external_asset_fee_native() -> Result<(), BenchmarkError> {
		let ArchivedRecyclerUnload {
			value,
			index,
			recycler_root,
			unloaded_root,
			alias_proof,
			non_inclusion_proof,
			caller,
			dest,
			asset_amount,
			member_count,
		} = setup_archived_recycler_unload::<T>();

		// The signer keeps the existential deposit on top of the fee, because the transfer
		// preserves its account.
		let fee_native = Pallet::<T>::paid_unload_token_fees_in_native(1);
		let ed = T::NativeFungible::minimum_balance();
		T::NativeFungible::mint_into(&caller, fee_native.saturating_add(ed))
			.expect("should mint native");
		T::NativeFungible::mint_into(&T::FeeDestination::get(), ed)
			.expect("should mint to fee destination");

		let worst_case_proof = worst_case_trie_proof();

		#[block]
		{
			Pallet::<T>::unload_archived_recycler_into_external_asset(
				frame_system::RawOrigin::Signed(caller).into(),
				INSTANCE_ID,
				value,
				index,
				recycler_root,
				unloaded_root,
				alias_proof,
				non_inclusion_proof,
				dest.clone(),
				FeeCurrency::Native,
				fee_native,
			)?;

			// Additionally benchmark the worst-case proof hashing.
			let db = sp_trie::StorageProof::new(worst_case_proof)
				.into_memory_db::<sp_runtime::traits::BlakeTwo256>();
			core::hint::black_box(&db);
		}

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &dest), asset_amount);
		assert_eq!(
			RecyclersArchives::<T>::get((INSTANCE_ID, value, index))
				.expect("still archived")
				.remaining,
			member_count - 1,
		);

		Ok(())
	}

	/// What an unload into coins leaves behind: the aliases unloaded and each destination
	/// holding its coin. `FromOutput` also moves the fee and burns the remainder; `Prepaid`
	/// does neither.
	struct CoinsUnloadExpectation<T: Config> {
		aliases: BoundedAliasesOf<T>,
		split_into: BoundedVec<
			(Denomination, BoundedVec<T::AccountId, T::MaxSplitOutputs>),
			T::MaxSplitOutputs,
		>,
		input_value: Denomination,
		index: RingIndex,
		fee_dest: T::AccountId,
		fee_dest_before: NativeBalanceOf<T>,
		destroyed_before: FungiblesBalanceOf<T>,
	}

	impl<T: Config> CoinsUnloadExpectation<T> {
		fn assert_unloaded(&self, mode: UnloadFeeBenchMode) {
			for (value, dests) in &self.split_into {
				for dest in dests {
					let coin =
						CoinsByOwner::<T>::get(dest).expect("destination should have a coin");
					assert_eq!(coin.value, *value);
					assert_eq!(coin.age, 1);
				}
			}
			for alias in &self.aliases {
				assert!(matches!(
					RecyclerAliasStates::<T>::get((
						INSTANCE_ID,
						self.input_value,
						self.index,
						alias
					)),
					Some(AliasState::Unloaded),
				));
			}
			let fee_dest_after = T::NativeFungible::balance(&self.fee_dest);
			let destroyed_after = TotalValueOfDestroyedCoins::<T>::get(INSTANCE_ID);
			match mode {
				UnloadFeeBenchMode::Prepaid => {
					assert_eq!(fee_dest_after, self.fee_dest_before);
					assert_eq!(destroyed_after, self.destroyed_before);
				},
				UnloadFeeBenchMode::FromOutput => {
					assert!(fee_dest_after > self.fee_dest_before);
					assert!(destroyed_after > self.destroyed_before);
				},
			}
		}
	}

	/// Sets up an unload of `a` aliases into `d` coins. In `FromOutput` mode the fee comes out of
	/// the output and the remainder is burnt.
	fn prepare_unload_recycler_into_coins<T: Config>(
		a: u32,
		d: u32,
		mode: UnloadFeeBenchMode,
	) -> Result<
		(impl FnOnce() -> Result<(), BenchmarkError>, CoinsUnloadExpectation<T>),
		BenchmarkError,
	> {
		let (aliases, bounded_proofs, input_value, index, revision, split_into, max_fee) =
			setup_unload_recycler_into_coins::<T>(a, d, mode)?;
		// `FromOutput` pre-marks the first alias in the extension before dispatch.
		if mode == UnloadFeeBenchMode::FromOutput {
			RecyclerManager::<T>::mark_alias_unloaded(INSTANCE_ID, input_value, index, aliases[0]);
		}
		let fee_dest = T::FeeDestination::get();
		let expectation = CoinsUnloadExpectation {
			aliases: aliases.clone(),
			split_into: split_into.clone(),
			input_value,
			index,
			fee_dest_before: T::NativeFungible::balance(&fee_dest),
			fee_dest,
			destroyed_before: TotalValueOfDestroyedCoins::<T>::get(INSTANCE_ID),
		};
		let fee = match mode {
			UnloadFeeBenchMode::Prepaid => UnloadFee::Prepaid,
			UnloadFeeBenchMode::FromOutput =>
				UnloadFee::FromOutput { fee_recycler_value: input_value, fee_recycler_index: index },
		};
		let call = move || -> Result<(), BenchmarkError> {
			Pallet::<T>::unload_recycler_into_coins(
				Origin::UnloadToken { alias_proofs: bounded_proofs, proven_msg: [0u8; 32], fee }
					.into(),
				INSTANCE_ID,
				aliases,
				input_value,
				index,
				revision,
				split_into,
				max_fee,
			)?;
			Ok(())
		};
		Ok((call, expectation))
	}

	/// `d` scales the output coin count over the full `MaxSplitOutputs` range.
	#[benchmark]
	fn unload_recycler_into_coins_from_output_1(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(1, d, UnloadFeeBenchMode::FromOutput)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_from_output_2(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(2, d, UnloadFeeBenchMode::FromOutput)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_from_output_4(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(4, d, UnloadFeeBenchMode::FromOutput)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_from_output_8(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(8, d, UnloadFeeBenchMode::FromOutput)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_from_output_16(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		if 16 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(16, d, UnloadFeeBenchMode::FromOutput)?;
		#[block]
		{
			call()?;
		}
		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_from_output_32(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		if 32 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(32, d, UnloadFeeBenchMode::FromOutput)?;
		#[block]
		{
			call()?;
		}
		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_from_output_max(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_coins::<T>(
			Pallet::<T>::max_aliases_per_unload(),
			d,
			UnloadFeeBenchMode::FromOutput,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::FromOutput);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_prepaid_1(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(1, d, UnloadFeeBenchMode::Prepaid)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_prepaid_2(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(2, d, UnloadFeeBenchMode::Prepaid)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_prepaid_4(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(4, d, UnloadFeeBenchMode::Prepaid)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_prepaid_8(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(8, d, UnloadFeeBenchMode::Prepaid)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_prepaid_16(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		if 16 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(16, d, UnloadFeeBenchMode::Prepaid)?;
		#[block]
		{
			call()?;
		}
		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_prepaid_32(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		if 32 > Pallet::<T>::max_aliases_per_unload() {
			return Err(BenchmarkError::Skip);
		}
		let (call, expectation) =
			prepare_unload_recycler_into_coins::<T>(32, d, UnloadFeeBenchMode::Prepaid)?;
		#[block]
		{
			call()?;
		}
		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	#[benchmark]
	fn unload_recycler_into_coins_prepaid_max(
		d: Linear<1, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		let (call, expectation) = prepare_unload_recycler_into_coins::<T>(
			Pallet::<T>::max_aliases_per_unload(),
			d,
			UnloadFeeBenchMode::Prepaid,
		)?;

		#[block]
		{
			call()?;
		}

		expectation.assert_unloaded(UnloadFeeBenchMode::Prepaid);
		Ok(())
	}

	// ==================== Batch verification proof-count bucket benchmarks ====================
	//
	// These benchmarks encode piecewise proof-count buckets for batch verification
	// weight modeling. The intended fit is:
	//   time ~= K1 + K2*n + K3*sqrt(n)
	// and for n > 8 we can approximate with:
	//   time ~= M1 + M2*n
	//
	// Buckets:
	//   exact:    1        — isolate fixed setup/amortization effects
	//   low:      2..4     — low-n transitional range
	//   medium:   4..8     — still curved, but closer to linear
	//   high:     8..max   — approximately linear region

	#[benchmark(extra)]
	fn batch_verify_recycler_single() -> Result<(), BenchmarkError> {
		let (value, ring_index, _aliases, proofs, proven_msg) =
			T::BenchmarkHelper::setup_batch_verify(1)?;
		let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);
		let items: Vec<RingMembershipProof<ProofOf<T>>> = proofs
			.iter()
			.map(|proof| RingMembershipProof {
				proof: proof.clone(),
				message: proven_msg.to_vec(),
				context: UNLOADING_RECYCLER_CONTEXT.to_vec(),
			})
			.collect();
		let revision = T::MemberService::ring_revision(&identifier, ring_index)
			.expect("benchmark ring must have a current revision");

		#[block]
		{
			let results = T::MemberService::verify_memberships_in_ring(
				&identifier,
				ring_index,
				revision,
				&items,
			)
			.expect("batch verify: single proof failed");
			assert_eq!(results.len(), items.len());
		}

		Ok(())
	}

	// Benchmark with two independent parameters:
	// - `a`: number of aliases (alias proofs to verify)
	// - `d`: number of destinations (output coins to create)
	#[benchmark(extra)]
	fn batch_verify_recycler_small(n: Linear<2, 4>) -> Result<(), BenchmarkError> {
		let (value, ring_index, _aliases, proofs, proven_msg) =
			T::BenchmarkHelper::setup_batch_verify(n)?;
		let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);
		let items: Vec<RingMembershipProof<ProofOf<T>>> = proofs
			.iter()
			.map(|proof| RingMembershipProof {
				proof: proof.clone(),
				message: proven_msg.to_vec(),
				context: UNLOADING_RECYCLER_CONTEXT.to_vec(),
			})
			.collect();
		let revision = T::MemberService::ring_revision(&identifier, ring_index)
			.expect("benchmark ring must have a current revision");

		#[block]
		{
			let results = T::MemberService::verify_memberships_in_ring(
				&identifier,
				ring_index,
				revision,
				&items,
			)
			.expect("batch verify: small batch failed");
			assert_eq!(results.len(), items.len());
		}

		Ok(())
	}

	#[benchmark(extra)]
	fn batch_verify_recycler_medium(n: Linear<4, 8>) -> Result<(), BenchmarkError> {
		let (value, ring_index, _aliases, proofs, proven_msg) =
			T::BenchmarkHelper::setup_batch_verify(n)?;
		let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);
		let items: Vec<RingMembershipProof<ProofOf<T>>> = proofs
			.iter()
			.map(|proof| RingMembershipProof {
				proof: proof.clone(),
				message: proven_msg.to_vec(),
				context: UNLOADING_RECYCLER_CONTEXT.to_vec(),
			})
			.collect();
		let revision = T::MemberService::ring_revision(&identifier, ring_index)
			.expect("benchmark ring must have a current revision");

		#[block]
		{
			let results = T::MemberService::verify_memberships_in_ring(
				&identifier,
				ring_index,
				revision,
				&items,
			)
			.expect("batch verify: medium batch failed");
			assert_eq!(results.len(), items.len());
		}

		Ok(())
	}

	#[benchmark(extra)]
	fn batch_verify_recycler_large(
		n: Linear<8, { Pallet::<T>::max_aliases_per_unload() }>,
	) -> Result<(), BenchmarkError> {
		let (value, ring_index, _aliases, proofs, proven_msg) =
			T::BenchmarkHelper::setup_batch_verify(n)?;
		let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);
		let items: Vec<RingMembershipProof<ProofOf<T>>> = proofs
			.iter()
			.map(|proof| RingMembershipProof {
				proof: proof.clone(),
				message: proven_msg.to_vec(),
				context: UNLOADING_RECYCLER_CONTEXT.to_vec(),
			})
			.collect();
		let revision = T::MemberService::ring_revision(&identifier, ring_index)
			.expect("benchmark ring must have a current revision");

		#[block]
		{
			let results = T::MemberService::verify_memberships_in_ring(
				&identifier,
				ring_index,
				revision,
				&items,
			)
			.expect("batch verify: large batch failed");
			assert_eq!(results.len(), items.len());
		}

		Ok(())
	}
	// ==================== Transaction extension benchmarks ====================

	/// Benchmark for AsCoinage(None) with calls outside the specifically weighted signed unload
	/// calls.
	///
	/// Uses `load_recycler_with_external_asset` on a sponsored instance in the worst validation
	/// state, the heaviest check `validate_signed_unload_calls` performs on this branch (the
	/// load-deposit pre-flight); the resulting weight conservatively covers the cheaper calls
	/// that also land here.
	#[benchmark]
	fn as_none_tx_ext_others() -> Result<(), BenchmarkError> {
		common_setup::<T>();
		worst_case_sponsored_validation::<T>(INSTANCE_ID);

		let caller: T::AccountId = account("caller", 0, 0);
		let value = T::MinimumExponent::get();
		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &caller);

		let call = Call::<T>::load_recycler_with_external_asset {
			instance_id: INSTANCE_ID,
			preservation: CodecPreservation::Protect,
			value,
			member_key,
			proof_of_ownership,
		};

		let tx_ext = AsCoinage::<T>::new(None);
		let origin = SystemOrigin::Signed(caller);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for AsCoinage(None) with unload_recycler_into_external_asset_non_anonymous
	/// (single input, validates 1 recycler revision).
	#[benchmark]
	fn as_none_tx_ext_unload_recycler_into_external_asset_non_anonymous(
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let (index, revision, members) = setup_built_recycler::<T>(value, 1, 0);

		// Generate alias proof
		let msg: [u8; 32] = [0u8; 32];
		let members_only: Vec<MemberOf<T>> = members.iter().map(|(_, m)| m.clone()).collect();
		let (secret, _) = &members[0];
		let (proof, alias) = generate_alias_proof::<T>(secret, &members_only, &msg);

		let input = UnloadRecyclerInput {
			value,
			index,
			revision,
			aliases: vec![alias].try_into().unwrap(),
		};
		let alias_proofs: BoundedVec<ProofOf<T>, T::MaxConsolidation> =
			vec![proof].try_into().unwrap();

		let call = Call::<T>::unload_recycler_into_external_asset_non_anonymous {
			instance_id: INSTANCE_ID,
			input,
			alias_proofs,
			to: account("dest", 0, 0),
			fee_currency: FeeCurrency::ExternalAsset,
			max_fee: Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, 1)
				.expect("fee conversion is set up by `common_setup`"),
		};

		let caller: T::AccountId = whitelisted_caller();
		let tx_ext = AsCoinage::<T>::new(None);
		let origin = SystemOrigin::Signed(caller);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for AsCoinage(None) with unload_recyclers_into_external_asset_non_anonymous
	/// (multiple inputs, validates n recycler revisions).
	#[benchmark]
	fn as_none_tx_ext_unload_recyclers_into_external_asset_non_anonymous(
		n: Linear<1, { T::MaxConsolidation::get() }>,
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let (inputs, sign_data, _total_asset_amount) = setup_multi_recyclers::<T>(n, 0);

		let msg: [u8; 32] = [0u8; 32];
		let mut alias_proofs = Vec::new();

		for (secret, actual_ring_members) in &sign_data {
			let (proof, _) = generate_alias_proof::<T>(secret, actual_ring_members, &msg);
			alias_proofs.push(proof);
		}

		let bounded_proofs: BoundedVec<ProofOf<T>, T::MaxConsolidation> =
			alias_proofs.try_into().unwrap();

		let call = Call::<T>::unload_recyclers_into_external_asset_non_anonymous {
			instance_id: INSTANCE_ID,
			inputs: inputs.try_into().unwrap(),
			alias_proofs: bounded_proofs,
			to: account("dest", 0, 0),
			fee_currency: FeeCurrency::ExternalAsset,
			max_fee: Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, n)
				.expect("fee conversion is set up by `common_setup`"),
		};

		let caller: T::AccountId = whitelisted_caller();
		let tx_ext = AsCoinage::<T>::new(None);
		let origin = SystemOrigin::Signed(caller);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for AsCoinage(None) with unload_archived_recycler_into_external_asset
	/// (validates the supplied roots against the archive's stored commitment).
	#[benchmark]
	fn as_none_tx_ext_unload_archived_recycler_into_external_asset() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		// Build a ring; member 0 recovers, the rest form the committed unloaded set.
		let (index, _revision, members) = setup_built_recycler::<T>(value, 1, 0);
		let recycler_root =
			Pallet::<T>::recycler_ring_root(INSTANCE_ID, value, index).expect("ring root exists");

		let member_keys: Vec<MemberOf<T>> = members.iter().map(|(_, m)| m.clone()).collect();
		let unloaded: Vec<Alias> = members[1..]
			.iter()
			.map(|(s, _)| {
				CryptoOf::<T>::alias_in_context(s, pallet::UNLOADING_RECYCLER_CONTEXT.as_ref())
					.expect("alias")
			})
			.collect();

		let caller: T::AccountId = account("caller", 0, 0);
		let proven_msg = Pallet::<T>::unload_archived_proof_message(&caller);
		let (alias_proof, alias) =
			generate_alias_proof::<T>(&members[0].0, &member_keys, &proven_msg);
		let (unloaded_root, proof_nodes) =
			crate::testing_utils::unloaded_root_and_non_inclusion_proof(&unloaded, &alias);

		// Archive the ring; the call's roots must match this commitment at validation.
		let commitment = archive_commitment(unloaded_root, &recycler_root);
		let remaining = members.len() as u32;
		RecyclersArchives::<T>::insert(
			(INSTANCE_ID, value, index),
			ArchivedRecycler { commitment, remaining },
		);

		let call = Call::<T>::unload_archived_recycler_into_external_asset {
			instance_id: INSTANCE_ID,
			value,
			index,
			recycler_root,
			unloaded_root,
			alias_proof,
			non_inclusion_proof: crate::testing_utils::to_bounded_proof(proof_nodes),
			to: account("dest", 1, 0),
			fee_currency: FeeCurrency::ExternalAsset,
			max_fee: Pallet::<T>::quote_paid_unload_token_fees_in_asset(INSTANCE_ID, 1)
				.expect("fee conversion is set up by `common_setup`"),
		};

		let tx_ext = AsCoinage::<T>::new(None);
		let origin = SystemOrigin::Signed(caller);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for AsCoin extension with split call.
	#[benchmark]
	fn as_coin_split(
		n: Linear<1, { Pallet::<T>::denomination_count() }>,
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let min_exp = T::MinimumExponent::get();

		// Create a coin and split into multiple distinct value groups to exercise the outer loop.
		// For n >= 2: 2 destinations at min_exp, 1 destination at each of min_exp+1..min_exp+n-2
		// This gives n destinations total and (n-1) value groups.
		// Denomination = 2^(min_exp + n - 1)
		let value = min_exp.saturating_add((n as i8 - 1).max(0));
		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);

		// Build split_into with multiple value groups (must be strictly ascending)
		let mut split_into: Vec<(Denomination, BoundedVec<T::AccountId, T::MaxSplitOutputs>)> =
			Vec::new();
		let mut dest_idx = 0u32;

		if n == 1 {
			split_into.push((min_exp, vec![account("dest", 0, 0)].try_into().unwrap()));
		} else {
			// 2 at min_exp
			split_into.push((
				min_exp,
				vec![account("dest", dest_idx, 0), account("dest", dest_idx + 1, 0)]
					.try_into()
					.unwrap(),
			));
			dest_idx += 2;

			// 1 at each of min_exp+1 to min_exp+n-2
			for i in 1..(n - 1) {
				let denom = min_exp.saturating_add(i as i8);
				split_into.push((denom, vec![account("dest", dest_idx, 0)].try_into().unwrap()));
				dest_idx += 1;
			}
		}

		let split_into = split_into.try_into().unwrap();
		let call = Call::<T>::split { split_into };
		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::AsCoin));
		let origin = SystemOrigin::Signed(coin_owner);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for AsCoin extension with transfer call.
	#[benchmark]
	fn as_coin_transfer() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);
		let to: T::AccountId = account("dest", 0, 0);

		let call = Call::<T>::transfer { to };
		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::AsCoin));
		let origin = SystemOrigin::Signed(coin_owner);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for AsCoin extension with load_recycler_with_coin call.
	#[benchmark]
	fn as_coin_load_recycler_with_coin() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);
		// The validation's load-deposit pre-flight is heaviest on a sponsored instance.
		worst_case_sponsored_validation::<T>(INSTANCE_ID);

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &coin_owner);

		let call = Call::<T>::load_recycler_with_coin { member_key, proof_of_ownership };
		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::AsCoin));
		let origin = SystemOrigin::Signed(coin_owner);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for AsCoin extension with pay_for_recycler_unload_fee_token_with_coin call.
	#[benchmark]
	fn as_coin_pay_for_recycler_unload_fee_token_with_coin() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// Need a coin with value >= paid unload token fee
		let fee = Pallet::<T>::quote_paid_unload_token_fee_in_asset(INSTANCE_ID)
			.expect("fee should be available after setup");
		let mut value = T::MinimumExponent::get();
		while Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.unwrap_or_default() <
			fee
		{
			value = value.saturating_add(1);
		}

		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &coin_owner);

		let call = Call::<T>::pay_for_recycler_unload_fee_token_with_coin {
			member_key,
			proof_of_ownership,
		};
		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::AsCoin));
		let origin = SystemOrigin::Signed(coin_owner);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	#[benchmark]
	fn as_unload_token_people_tx_ext() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let (index, revision, members) = setup_built_recycler::<T>(value, 1, 0);

		let period = T::UnixTime::now()
			.as_secs()
			.checked_div(T::UnloadTokenTimePeriodPeopleLitePeople::get() as u64)
			.unwrap_or(0) as u32;
		let counter = 0u32;

		// Get alias from secret
		let members_only: Vec<MemberOf<T>> = members.iter().map(|(_, m)| m.clone()).collect();
		let (secret, _) = &members[0];
		let alias =
			CryptoOf::<T>::alias_in_context(secret, pallet::UNLOADING_RECYCLER_CONTEXT.as_ref())
				.expect("alias should be valid");

		// Create the call first to compute inherited_implication
		let call = Call::<T>::unload_recycler_into_external_asset {
			instance_id: INSTANCE_ID,
			aliases: vec![alias].try_into().unwrap(),
			value,
			index,
			revision,
			to: account("dest", 0, 0),
			max_fee: Zero::zero(),
		};

		let runtime_call: <T as frame_system::Config>::RuntimeCall = call.clone().into();
		let inherited_implication = ((0u8, &runtime_call), (), ());
		let proven_msg = sp_crypto_hashing::blake2_256(&inherited_implication.encode());

		// Generate alias proof with proven_msg
		let (alias_proof, _) = generate_alias_proof::<T>(secret, &members_only, &proven_msg);
		let alias_proofs: BoundedVec<ProofOf<T>, T::MaxConsolidation> =
			vec![alias_proof].try_into().unwrap();

		// Create a people proof with intent message (alias_proofs ++ inherited_implication)
		let context = pallet::free_unload_token_context(period, counter);
		let intent_msg = sp_crypto_hashing::blake2_256(
			&[alias_proofs.encode(), inherited_implication.encode()].concat(),
		);
		let proof = T::BenchmarkHelper::create_people_proof(&context, &intent_msg, alias);

		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::AsUnloadTokenPeople {
			proof,
			period,
			counter,
			alias_proofs,
		}));
		let origin = SystemOrigin::None;
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	#[benchmark]
	fn as_unload_token_lite_people_tx_ext() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let (index, revision, members) = setup_built_recycler::<T>(value, 1, 0);

		let period = T::UnixTime::now()
			.as_secs()
			.checked_div(T::UnloadTokenTimePeriodPeopleLitePeople::get() as u64)
			.unwrap_or(0) as u32;
		let counter = 0u32;

		// Get alias from secret
		let members_only: Vec<MemberOf<T>> = members.iter().map(|(_, m)| m.clone()).collect();
		let (secret, _) = &members[0];
		let alias =
			CryptoOf::<T>::alias_in_context(secret, pallet::UNLOADING_RECYCLER_CONTEXT.as_ref())
				.expect("alias should be valid");

		// Create the call first to compute inherited_implication
		let call = Call::<T>::unload_recycler_into_external_asset {
			instance_id: INSTANCE_ID,
			aliases: vec![alias].try_into().unwrap(),
			value,
			index,
			revision,
			to: account("dest", 0, 0),
			max_fee: Zero::zero(),
		};

		let runtime_call: <T as frame_system::Config>::RuntimeCall = call.clone().into();
		let inherited_implication = ((0u8, &runtime_call), (), ());
		let proven_msg = sp_crypto_hashing::blake2_256(&inherited_implication.encode());

		// Generate alias proof with proven_msg
		let (alias_proof, _) = generate_alias_proof::<T>(secret, &members_only, &proven_msg);
		let alias_proofs: BoundedVec<ProofOf<T>, T::MaxConsolidation> =
			vec![alias_proof].try_into().unwrap();

		// Create a lite people proof with intent message (alias_proofs ++ inherited_implication)
		let context = pallet::free_unload_token_context(period, counter);
		let intent_msg = sp_crypto_hashing::blake2_256(
			&[alias_proofs.encode(), inherited_implication.encode()].concat(),
		);
		let proof = T::BenchmarkHelper::create_lite_people_proof(&context, &intent_msg, alias);

		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::AsUnloadTokenLitePeople {
			proof,
			period,
			counter,
			alias_proofs,
		}));
		let origin = SystemOrigin::None;
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	#[benchmark]
	fn as_unload_token_paid_tx_ext() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// Setup recycler for unloading
		let value = T::MinimumExponent::get();
		let (recycler_index, recycler_revision, recycler_members) =
			setup_built_recycler::<T>(value, 1, 0);

		// Setup paid token ring
		let (period, paid_ring_index, paid_members) = setup_built_paid_token_ring::<T>(4, 100);
		let identifier = Pallet::<T>::paid_token_collection_identifier(period);
		let paid_ring_revision =
			T::MemberService::ring_revision(&identifier, paid_ring_index).expect("ring built");

		// Get alias from recycler secret
		let recycler_members_only: Vec<MemberOf<T>> =
			recycler_members.iter().map(|(_, m)| m.clone()).collect();
		let (recycler_secret, _) = &recycler_members[0];
		let alias = CryptoOf::<T>::alias_in_context(
			recycler_secret,
			pallet::UNLOADING_RECYCLER_CONTEXT.as_ref(),
		)
		.expect("alias should be valid");

		// Create the call first to compute inherited_implication
		let call = Call::<T>::unload_recycler_into_external_asset {
			instance_id: INSTANCE_ID,
			aliases: vec![alias].try_into().unwrap(),
			value,
			index: recycler_index,
			revision: recycler_revision,
			to: account("dest", 0, 0),
			max_fee: Zero::zero(),
		};

		let runtime_call: <T as frame_system::Config>::RuntimeCall = call.clone().into();
		let inherited_implication = ((0u8, &runtime_call), (), ());
		let proven_msg = sp_crypto_hashing::blake2_256(&inherited_implication.encode());

		// Generate alias proof with proven_msg
		let (alias_proof, _) =
			generate_alias_proof::<T>(recycler_secret, &recycler_members_only, &proven_msg);
		let alias_proofs: BoundedVec<ProofOf<T>, T::MaxConsolidation> =
			vec![alias_proof].try_into().unwrap();

		// Generate paid token proof with intent message (alias_proofs ++ inherited_implication)
		let intent_msg = sp_crypto_hashing::blake2_256(
			&[alias_proofs.encode(), inherited_implication.encode()].concat(),
		);
		let (paid_secret, _) = &paid_members[0];
		let paid_members_only: Vec<MemberOf<T>> =
			paid_members.iter().map(|(_, m)| m.clone()).collect();
		let member = CryptoOf::<T>::member_from_secret(paid_secret);
		let domain_size: <CryptoOf<T> as GenerateVerifiable>::Config =
			T::PaidUnloadTokenRingExponent::get()
				.try_into()
				.ok()
				.expect("valid ring exponent");
		let commitment =
			CryptoOf::<T>::open(domain_size, &member, paid_members_only.iter().cloned())
				.expect("should open");
		let context = {
			let mut c = [0u8; 32];
			c[..28].copy_from_slice(pallet::PAID_UNLOAD_TOKEN_CONTEXT_BASE.as_ref());
			c[28..32].copy_from_slice(&period.to_le_bytes());
			c
		};
		let (proof, _) =
			CryptoOf::<T>::create(commitment, paid_secret, context.as_ref(), intent_msg.as_ref())
				.expect("should create proof");

		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::AsUnloadTokenPaid {
			proof,
			period,
			paid_token_ring_index: paid_ring_index,
			paid_token_ring_revision: paid_ring_revision,
			alias_proofs,
		}));
		let origin = SystemOrigin::None;
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	#[benchmark]
	fn as_unload_token_from_output_tx_ext() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// The signed denomination stays fixed when regenerated weights change the fee.
		// The helper still rejects a configuration whose largest coin cannot cover that fee.
		let value = denomination_covering_unload_fee::<T>(T::MaximumExponent::get());

		let (index, revision, members) = setup_built_recycler::<T>(value, 1, 0);

		// Get alias from secret
		let members_only: Vec<MemberOf<T>> = members.iter().map(|(_, m)| m.clone()).collect();
		let (secret, _) = &members[0];
		let alias =
			CryptoOf::<T>::alias_in_context(secret, pallet::UNLOADING_RECYCLER_CONTEXT.as_ref())
				.expect("alias should be valid");

		// Create the call first to compute inherited_implication. The alias proof signs the call,
		// so `max_fee` must not depend on the weights: a quoted fee would change with every
		// weights regeneration and stale the cached proof. Validation only compares `max_fee`
		// against the required fee, so the maximum costs the same as any sufficient value.
		let call = Call::<T>::unload_recycler_into_external_asset {
			instance_id: INSTANCE_ID,
			aliases: vec![alias].try_into().unwrap(),
			value,
			index,
			revision,
			to: account("dest", 0, 0),
			max_fee: FungiblesBalanceOf::<T>::max_value(),
		};

		let runtime_call: <T as frame_system::Config>::RuntimeCall = call.clone().into();
		let inherited_implication = ((0u8, &runtime_call), (), ());

		// No other alias proofs (single alias benchmark)
		let other_proofs = Vec::<ProofOf<T>>::new();

		// Generate first alias proof signing the other proofs, retry counter, and inherited
		// implication.
		let retry_counter = 0u8;
		let intent_msg = (&other_proofs, retry_counter, &inherited_implication)
			.using_encoded(sp_crypto_hashing::blake2_256);
		let (first_alias_proof, _) = generate_alias_proof::<T>(secret, &members_only, &intent_msg);
		let alias_proofs: BoundedVec<ProofOf<T>, T::MaxConsolidation> =
			vec![first_alias_proof].try_into().unwrap();

		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::AsUnloadTokenFromOutput {
			fee_recycler_value: value,
			fee_recycler_index: index,
			fee_recycler_revision: revision,
			retry_counter,
			alias_proofs,
		}));
		let origin = SystemOrigin::None;
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for the `load_recycler_with_external_asset_unpaid` call dispatch.
	#[benchmark]
	fn load_recycler_with_external_asset_unpaid() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let caller: T::AccountId = account("caller", 0, 0);
		let value = T::MinimumExponent::get();
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");

		T::BenchmarkHelper::fund_account(&caller, asset_amount * 2u32.into());

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &caller);

		let origin: T::RuntimeOrigin = Origin::<T>::InfallibleUnpaidSigned { who: caller }.into();

		#[extrinsic_call]
		_(
			origin as T::RuntimeOrigin,
			INSTANCE_ID,
			CodecPreservation::Protect,
			value,
			member_key.clone(),
			proof_of_ownership,
		);

		assert!(RecyclersCoinToRecycler::<T>::contains_key(&member_key));

		Ok(())
	}

	/// Benchmark for the `InfallibleUnpaidSigned` extension.
	#[benchmark]
	fn as_infallible_unpaid_tx_ext() -> Result<(), BenchmarkError> {
		common_setup::<T>();
		// The validation's load-deposit pre-flight is heaviest on a sponsored instance.
		worst_case_sponsored_validation::<T>(INSTANCE_ID);

		let caller: T::AccountId = account("caller", 0, 0);
		let value = T::MinimumExponent::get();
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");

		// Fund caller with the external asset.
		T::BenchmarkHelper::fund_account(&caller, asset_amount * 2u32.into());

		let (secret, member_key) = new_member_from::<T>(0, 0);
		let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &caller);

		let call = Call::<T>::load_recycler_with_external_asset_unpaid {
			instance_id: INSTANCE_ID,
			preservation: CodecPreservation::Protect,
			value,
			member_key,
			proof_of_ownership,
		};

		let nonce = frame_system::Pallet::<T>::account_nonce(&caller);
		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::InfallibleUnpaidSigned { nonce }));
		let origin = SystemOrigin::Signed(caller);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	/// Benchmark for the `InfallibleUnpaidSigned` extension validating a batch of `n` items.
	///
	/// Sweeping `n` separates the once-per-transaction cost (the `reducible_balance` reads and the
	/// `CheckNonce` read/write) from the per-item cost (the member-key lookup and signature
	/// verification), so the weight can be modelled as `base + n * per_item` instead of the
	/// conservative `n * as_infallible_unpaid_tx_ext()` over-estimate.
	#[benchmark]
	fn as_infallible_unpaid_tx_ext_batch(
		n: Linear<1, { T::MaxBatchUnpaidLoad::get() }>,
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();
		// The validation's load-deposit pre-flight is heaviest on a sponsored instance.
		worst_case_sponsored_validation::<T>(INSTANCE_ID);

		let caller: T::AccountId = account("caller", 0, 0);
		let value = T::MinimumExponent::get();
		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");

		// Fund the caller for the whole batch, with a buffer above the aggregate cost.
		T::BenchmarkHelper::fund_account(&caller, asset_amount * (n + 1).into());

		let items = (0..n)
			.map(|i| {
				let (secret, member_key) = new_member_from::<T>(i, 0);
				let proof_of_ownership = create_proof_of_ownership::<T>(&secret, &caller);
				UnpaidLoadInput {
					preservation: CodecPreservation::Protect,
					value,
					member_key,
					proof_of_ownership,
				}
			})
			.collect::<Vec<_>>()
			.try_into()
			.unwrap();

		let call = Call::<T>::load_recycler_with_external_asset_unpaid_batch {
			instance_id: INSTANCE_ID,
			items,
		};

		let nonce = frame_system::Pallet::<T>::account_nonce(&caller);
		let tx_ext = AsCoinage::<T>::new(Some(AsCoinageInfo::InfallibleUnpaidSigned { nonce }));
		let origin = SystemOrigin::Signed(caller);
		let len = call.encode().len();

		#[block]
		{
			tx_ext
				.test_run(origin.into(), &call.into(), &Default::default(), len, 0, |_| {
					Ok(Default::default())
				})
				.unwrap()?;
		}

		Ok(())
	}

	// ==================== Validation benchmarks ====================

	/// Benchmark `validate_unload_calls` operations.
	/// - `r`: number of recycler revision checks
	/// - `d`: number of output validations (coin destinations and loaded-coin outputs)
	// The benchmark-only helper seals small rings, so every revision check uses a distinct ring.
	#[benchmark]
	fn validate_unload_calls(
		r: Linear<1, { T::MaxConsolidation::get() }>,
		d: Linear<0, { T::MaxSplitOutputs::get() }>,
	) -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let mixed_output_validation = if d > 0 {
			let (input_value, external_asset_amount, loaded_coins) =
				setup_mixed_output_validation::<T>(1, 1, d, UnloadFeeBenchMode::Prepaid)?;
			Some((input_value, external_asset_amount, loaded_coins))
		} else {
			None
		};
		// Output validation does not need a recycler ring, so it is independent of the distinct
		// recycler rings below.
		let (inputs, _, _) = setup_multi_recyclers::<T>(r, 0);

		// Setup `d` destination accounts (that don't have coins)
		let mut destinations: Vec<T::AccountId> = Vec::new();
		for i in 0..d {
			destinations.push(account("dest", i, 0));
		}

		// The mixed-output branch also pre-flights the voucher keys' load deposits, heaviest
		// on a sponsored instance. The conversion comes after the recycler setup, whose loads
		// must run while the instance is still privileged.
		worst_case_sponsored_validation::<T>(INSTANCE_ID);

		#[block]
		{
			// Revision checks (what validate_unload_calls does for each input)
			for input in &inputs {
				let _ = RecyclerManager::<T>::validate_recycler_revision(
					INSTANCE_ID,
					input.value,
					input.index,
					input.revision,
				);
			}
			// Destination checks (what validate_unload_calls does for coin unloads)
			for dest in &destinations {
				let _ = CoinsByOwner::<T>::contains_key(dest);
			}
			if let Some((value, external_asset_amount, loaded_coins)) = &mixed_output_validation {
				if Pallet::<T>::validate_mixed_output_outputs(
					asset_unit::<T>(),
					*value,
					1,
					*external_asset_amount,
					loaded_coins.as_slice(),
				)
				.is_err()
				{
					return Err(BenchmarkError::Skip);
				}
				if Pallet::<T>::ensure_can_charge_load_deposit(
					INSTANCE_ID,
					loaded_coins.len() as u32,
				)
				.is_err()
				{
					return Err(BenchmarkError::Skip);
				}
			}
		}

		Ok(())
	}

	#[benchmark]
	fn direct_offboard_coin_into_external_asset() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let age = 0u16;
		let coin_owner = create_coin::<T>(value, age, 0);

		let asset_amount = Pallet::<T>::denomination_to_asset_amount(asset_unit::<T>(), value)
			.expect("denomination should be in range");
		fund_pallet_account::<T>(asset_amount);

		let to: T::AccountId = account("dest", 0, 0);

		#[extrinsic_call]
		_(
			Origin::Coin {
				coin_id: coin_owner,
				coin: Coin { instance_id: INSTANCE_ID, value, age },
			},
			to.clone(),
		);

		assert_eq!(T::Fungibles::balance(asset_id::<T>(), &to), asset_amount);

		Ok(())
	}

	// ==================== Authorize benchmarks ====================

	#[benchmark]
	fn authorize_clean_recycler() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let (_index, _revision, _members) = setup_built_recycler::<T>(value, 1, 0);

		// Advance time past expiration
		let identifier = Pallet::<T>::recycler_collection_identifier(INSTANCE_ID, value);
		let status = T::MemberService::ring_status(&identifier, 0).expect("ring exists");
		let immutable_since = status.immutable_since.expect("ring should be immutable") as u32;
		let expiration = T::RecyclerExpirationTime::get();
		T::BenchmarkHelper::set_time(core::time::Duration::from_secs(
			(immutable_since + expiration + 1) as u64,
		));

		let call = Call::<T>::clean_recycler { instance_id: INSTANCE_ID, value };

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.ok_or("Call must give some authorization")??;
		}

		Ok(())
	}

	#[benchmark]
	fn authorize_clean_consumed_free_token() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// Advance time so period 0 is fully expired (past the grace window).
		let period_length = T::UnloadTokenTimePeriodPeopleLitePeople::get();
		let grace = pallet::FREE_UNLOAD_TOKEN_GRACE_WINDOW;
		T::BenchmarkHelper::set_time(core::time::Duration::from_secs(
			(period_length + grace + 1) as u64,
		));

		let expired_period = 0u32;
		let alias: Alias = [1u8; 32];
		ConsumedFreeUnloadTokens::<T>::insert(expired_period, alias, ());

		let call = Call::<T>::clean_consumed_free_token { period: expired_period };

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.ok_or("Call must give some authorization")??;
		}

		Ok(())
	}

	#[benchmark]
	fn authorize_clean_paid_unload_token_ring() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let (period, _index, _members) = setup_built_paid_token_ring::<T>(4, 0);

		// Advance time past expiration
		let expiration_time = (period + 1)
			.saturating_mul(T::PaidUnloadTokenTimePeriod::get())
			.saturating_add(T::PaidUnloadTokenRingExpirationTime::get());
		T::BenchmarkHelper::set_time(core::time::Duration::from_secs(expiration_time as u64 + 1));

		let ring_index: RingIndex = 0;

		let call = Call::<T>::clean_paid_unload_token_ring { period, ring_index };

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.ok_or("Call must give some authorization")??;
		}

		Ok(())
	}

	#[benchmark]
	fn authorize_clean_recycler_dust() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let value = T::MinimumExponent::get();
		let ring_index: RingIndex = 0;
		RecyclersDusting::<T>::insert((INSTANCE_ID, value, ring_index), ());

		let call = Call::<T>::clean_recycler_dust {};

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.ok_or("Call must give some authorization")??;
		}

		Ok(())
	}

	#[benchmark]
	fn authorize_clean_paid_unload_token_dust() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let period: Period = 0;
		PaidUnloadTokenDusting::<T>::insert(BigEndianPeriod::from(period), ());

		let call = Call::<T>::clean_paid_unload_token_dust {};

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.ok_or("Call must give some authorization")??;
		}

		Ok(())
	}

	#[benchmark]
	fn authorize_delete_expired_paid_unload_token_collection() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		let (period, _index, _members) = setup_built_paid_token_ring::<T>(4, 0);

		// Advance time past expiration
		let expiration_time = (period + 1)
			.saturating_mul(T::PaidUnloadTokenTimePeriod::get())
			.saturating_add(T::PaidUnloadTokenRingExpirationTime::get());
		T::BenchmarkHelper::set_time(core::time::Duration::from_secs(expiration_time as u64 + 1));

		// Clean the ring first (required before deleting collection)
		let ring_index: RingIndex = 0;
		Pallet::<T>::clean_paid_unload_token_ring(
			SystemOrigin::Authorized.into(),
			period,
			ring_index,
		)?;

		let call = Call::<T>::delete_expired_paid_unload_token_collection { period };

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.ok_or("Call must give some authorization")??;
		}

		Ok(())
	}

	// ==================== on_poll benchmarks ====================

	/// Benchmark creating a paid token collection for a new period.
	#[benchmark]
	fn on_poll_create_paid_token_collection() -> Result<(), BenchmarkError> {
		common_setup::<T>();

		// common_setup created collection for period at time=3600. Advance to the next period
		// so the benchmark measures actual collection creation, not the no-op path.
		let period_duration = T::PaidUnloadTokenTimePeriod::get();
		let new_time = 3600u64 + period_duration as u64;
		T::BenchmarkHelper::set_time(core::time::Duration::from_secs(new_time));

		// Compute the new period and verify no collection exists yet.
		let period = (new_time as u32) / period_duration;
		assert!(!PaidTokenCollectionsCreated::<T>::contains_key(BigEndianPeriod::from(period)));

		#[block]
		{
			PaidTknManager::<T>::ensure_current_period_collection_exists()
				.expect("should create collection");
		}

		assert!(PaidTokenCollectionsCreated::<T>::contains_key(BigEndianPeriod::from(period)));

		Ok(())
	}

	#[cfg(test)]
	mod fixed_sample_tests {
		use super::*;
		use crate::mock::{new_test_ext_bench, Test};
		use frame_benchmarking::{BenchmarkParameter, BenchmarkingSetup};
		use frame_support::assert_ok;

		#[test]
		fn fixed_samples_run_at_the_limit_and_skip_above_it() {
			assert_eq!(Pallet::<Test>::max_aliases_per_unload(), 16);
			let samples: [(_, _, &[(BenchmarkParameter, u32)]); 9] = [
				(
					SelectedBenchmark::unload_recycler_into_coin_16,
					SelectedBenchmark::unload_recycler_into_coin_32,
					&[],
				),
				(
					SelectedBenchmark::unload_recycler_into_external_asset_prepaid_16,
					SelectedBenchmark::unload_recycler_into_external_asset_prepaid_32,
					&[],
				),
				(
					SelectedBenchmark::unload_recycler_into_external_asset_from_output_16,
					SelectedBenchmark::unload_recycler_into_external_asset_from_output_32,
					&[],
				),
				(
					SelectedBenchmark::unload_recycler_into_external_asset_non_anonymous_16,
					SelectedBenchmark::unload_recycler_into_external_asset_non_anonymous_32,
					&[],
				),
				(
					SelectedBenchmark::unload_recycler_into_external_asset_and_loaded_coins_prepaid_16,
					SelectedBenchmark::unload_recycler_into_external_asset_and_loaded_coins_prepaid_32,
					&[(BenchmarkParameter::g, 1), (BenchmarkParameter::n, 1)],
				),
				(
					SelectedBenchmark::unload_recycler_into_external_asset_and_loaded_coins_from_output_16,
					SelectedBenchmark::unload_recycler_into_external_asset_and_loaded_coins_from_output_32,
					&[(BenchmarkParameter::g, 1), (BenchmarkParameter::n, 1)],
				),
				(
					SelectedBenchmark::unload_recycler_into_coins_prepaid_16,
					SelectedBenchmark::unload_recycler_into_coins_prepaid_32,
					&[(BenchmarkParameter::d, 1)],
				),
				(
					SelectedBenchmark::unload_recycler_into_coins_from_output_16,
					SelectedBenchmark::unload_recycler_into_coins_from_output_32,
					&[(BenchmarkParameter::d, 1)],
				),
				(
					SelectedBenchmark::unload_recyclers_into_external_asset_non_anonymous_16,
					SelectedBenchmark::unload_recyclers_into_external_asset_non_anonymous_32,
					&[],
				),
			];

			for (at_limit, above_limit, components) in samples {
				new_test_ext_bench().execute_with(|| {
					assert_ok!(<SelectedBenchmark as BenchmarkingSetup<Test>>::unit_test_instance(
						&at_limit, components
					));
				});
				new_test_ext_bench().execute_with(|| {
					assert!(matches!(
						<SelectedBenchmark as BenchmarkingSetup<Test>>::unit_test_instance(
							&above_limit,
							components
						),
						Err(BenchmarkError::Skip)
					));
				});
			}
		}
	}

	#[cfg(test)]
	mod mixed_output_setup_tests {
		use super::*;
		use crate::mock::{new_test_ext_bench, MockPaidUnloadTokenFeeOverride, Test};
		use alloc::collections::BTreeSet;
		use frame_benchmarking::{BenchmarkParameter, BenchmarkingSetup};

		#[test]
		fn group_bound_is_the_largest_funded_diversity() {
			// `g` distinct denominations and `n - g` repeats cost `2^g - 1 + n - g` minimum units.
			// `a` inputs of the maximum denomination provide `a * 2^(maximum - minimum)` units.
			for (span, a, n, reserve, expected) in [
				// Runtime: 15 denominations, 16_384 units per input.
				(14, 1, 1, 0, 1),
				// g = 14 costs 16_383.
				(14, 1, 14, 0, 14),
				// The reserve makes g = 14 cost 16_385.
				(14, 1, 14, 2, 13),
				(14, 1, 15, 0, 14),
				(14, 1, 15, 2, 13),
				// The denomination count caps g below n.
				(14, 4, 16, 0, 15),
				// g = 14 costs 16_401.
				(14, 1, 32, 0, 13),
				(14, 2, 32, 0, 14),
				(14, 4, 32, 0, 15),
				// Mock: 10 denominations, 512 units per input.
				(9, 1, 32, 0, 8),
				(9, 2, 32, 0, 9),
				(9, 4, 11, 0, 10),
			] {
				assert_eq!(
					max_mixed_output_denominations(span, a, n, reserve),
					Some(expected),
					"span = {span}, a = {a}, n = {n}, reserve = {reserve}",
				);
			}
			// The reserve alone uses the whole input.
			assert_eq!(max_mixed_output_denominations(14, 1, 32, 16_384), None);
			// The input value does not fit `u128`.
			assert_eq!(max_mixed_output_denominations(255, 1, 1, 0), None);

			assert_eq!(mixed_output_units(9, 1, 2, 1), None);
			assert_eq!(loaded_coin_offsets(3, 5).unwrap(), vec![0, 1, 2, 0, 0]);
			assert!(loaded_coin_offsets(0, 1).is_err());
			assert!(loaded_coin_offsets(2, 1).is_err());
		}

		#[test]
		fn mixed_setup_preserves_diversity_value_and_fee_coverage() {
			let max_outputs = <<Test as Config>::MaxSplitOutputs as Get<u32>>::get();
			for mode in [UnloadFeeBenchMode::Prepaid, UnloadFeeBenchMode::FromOutput] {
				new_test_ext_bench().execute_with(|| {
					common_setup::<Test>();
					for (fee, output_reserve) in [(2, 2), (250, 2), (251, 3), (10_000, 41)] {
						MockPaidUnloadTokenFeeOverride::set(&Some(fee));
						let reserve = mixed_output_external_reserve::<Test>(mode).unwrap();
						assert_eq!(
							reserve,
							match mode {
								UnloadFeeBenchMode::Prepaid => 0,
								UnloadFeeBenchMode::FromOutput => output_reserve,
							}
						);
						for a in [1, 2, 4, 8, 16] {
							let bound = mixed_output_group_bound::<Test>(a, mode);
							for g in 1..=bound {
								for n in bound..=max_outputs {
									let (input, external, coins) =
										setup_mixed_output_validation::<Test>(a, g, n, mode)
											.unwrap();
									assert_eq!(input, 7);
									assert_eq!(coins.len(), n as usize);
									let values = coins
										.iter()
										.map(|(value, _)| *value)
										.collect::<BTreeSet<_>>();
									assert_eq!(values.len(), g as usize);
									assert!(values.iter().all(|value| (-2..=7).contains(value)));
									// Each minimum-denomination unit is 250 asset units.
									assert!(u128::from(external) >= reserve * 250);
									let loaded_asset = coins
										.iter()
										.map(|(value, _)| 250 * 2u64.pow((*value + 2) as u32))
										.sum::<u64>();
									assert_eq!(external + loaded_asset, u64::from(a) * 128_000);
								}
							}
						}
					}
				});
			}
		}

		#[test]
		fn bounds_leave_benchmark_storage_unchanged() {
			new_test_ext_bench().execute_with(|| {
				let before = sp_io::storage::root(sp_runtime::StateVersion::V1);
				for mode in [UnloadFeeBenchMode::Prepaid, UnloadFeeBenchMode::FromOutput] {
					assert!(mixed_output_group_bound::<Test>(1, mode) > 1);
				}
				assert_eq!(sp_io::storage::root(sp_runtime::StateVersion::V1), before);
			});
		}

		#[test]
		fn unfundable_bound_skips_the_benchmark() {
			new_test_ext_bench().execute_with(|| {
				// A fee reserve of 4_001 minimum units exceeds the 512 units of one input.
				MockPaidUnloadTokenFeeOverride::set(&Some(1_000_000));
				assert_eq!(fundable_group_bound::<Test>(1, UnloadFeeBenchMode::FromOutput), None);
				assert_eq!(mixed_output_group_bound::<Test>(1, UnloadFeeBenchMode::FromOutput), 1);
				assert!(matches!(
					<SelectedBenchmark as BenchmarkingSetup<Test>>::unit_test_instance(
						&SelectedBenchmark::unload_recycler_into_external_asset_and_loaded_coins_from_output_1,
						&[(BenchmarkParameter::g, 1), (BenchmarkParameter::n, 1)],
					),
					Err(BenchmarkError::Skip)
				));
			});
		}
	}

	#[cfg(test)]
	mod fee_proof_tests {
		use super::*;
		use crate::mock::{new_test_ext_bench, MockPaidUnloadTokenFeeOverride, Test};
		use frame_benchmarking::BenchmarkingSetup;
		use frame_support::assert_ok;

		#[test]
		fn output_fee_benchmark_keeps_its_signed_denomination_when_fees_change() {
			for fee in [2, 10_000] {
				new_test_ext_bench().execute_with(|| {
					MockPaidUnloadTokenFeeOverride::set(&Some(fee));
					assert_ok!(<SelectedBenchmark as BenchmarkingSetup<Test>>::unit_test_instance(
						&SelectedBenchmark::as_unload_token_from_output_tx_ext,
						&[]
					));
					assert_eq!(Pallet::<Test>::get_paid_unload_token_fee_in_native(), fee);
					let identifier = Pallet::<Test>::recycler_collection_identifier(
						INSTANCE_ID,
						<Test as Config>::MaximumExponent::get(),
					);
					assert!(
						<Test as Config>::MemberService::ring_revision(&identifier, 0).is_some()
					);
				});
			}
		}
	}

	impl_benchmark_test_suite!(Pallet, crate::mock::new_test_ext_bench(), crate::mock::Test);
}

#[cfg(all(
	test,
	feature = "runtime-benchmarks",
	feature = "benchmark-proof-cache-check",
	not(feature = "benchmark-proof-cache-regenerate")
))]
mod cache_check_tests {
	use super::*;

	#[test]
	#[should_panic(expected = "alias proof cache miss")]
	fn check_proof_cache_miss_panics() {
		let (secret, member) = new_member_from::<crate::mock::Test>(u32::MAX, u32::MAX);
		let members = [member];
		let msg = [u8::MAX; 32];

		let _ = generate_alias_proof::<crate::mock::Test>(&secret, &members, &msg);
	}
}

#[cfg(test)]
mod setup_tests {
	use super::*;
	use crate::mock::{new_test_ext_bench, Test};
	use frame_support::assert_ok;
	use indiv_support::traits::{AppendOnlyMembers, MembershipProver};

	#[test]
	fn unload_ring_preserves_sealed_revision_and_proofs_after_later_onboarding() {
		new_test_ext_bench().execute_with(|| {
			common_setup::<Test>();
			let value = <Test as Config>::MinimumExponent::get();
			let (index, revision, members) = setup_built_unload_recycler::<Test>(value, 50_000);
			let identifier = Pallet::<Test>::recycler_collection_identifier(INSTANCE_ID, value);
			let count = Pallet::<Test>::max_aliases_per_unload();
			assert_eq!(members.len(), count as usize);
			assert!(count < <Test as Config>::RecyclerRingExponent::get().ring_capacity());
			let status = <Test as Config>::MemberService::ring_status(&identifier, index).unwrap();
			assert_eq!(status.total, count);
			assert_eq!(status.included, count);
			assert_eq!(status.immutable_since, Some(3600));
			let keys = members.iter().map(|(_, member)| *member).collect::<Vec<_>>();
			let (proof, alias) = generate_alias_proof::<Test>(&members[0].0, &keys, &[0; 32]);
			setup_recycler_with_pending::<Test>(value, pallet::RECYCLER_ONBOARDING_SIZE, 80_000);
			assert_ok!(<Test as Config>::MemberService::onboard_all_and_build_ring(&identifier, 1));
			assert_eq!(<Test as Config>::MemberService::ring_members(&identifier, index), keys);
			assert_eq!(
				<Test as Config>::MemberService::ring_revision(&identifier, index),
				Some(revision)
			);
			assert!(<Test as Config>::MemberService::ring_revision(&identifier, 1).is_some());
			assert_ok!(RecyclerManager::<Test>::unload(
				INSTANCE_ID,
				value,
				index,
				revision,
				&[alias],
				&[proof],
				&[0; 32]
			));
			<Test as Config>::BenchmarkHelper::set_time(core::time::Duration::from_secs(
				3600 + u64::from(<<Test as Config>::RecyclerExpirationTime as Get<u32>>::get()),
			));
			assert!(!RecyclerManager::<Test>::validate_recycler_revision(
				INSTANCE_ID,
				value,
				index,
				revision
			));
		});
	}
}
