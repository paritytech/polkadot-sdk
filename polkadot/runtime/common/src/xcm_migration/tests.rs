// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Polkadot.

// Polkadot is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Polkadot is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Polkadot.  If not, see <http://www.gnu.org/licenses/>.

//! Tests of [`MigrateXcmToLatest`].

use super::*;
#[cfg(feature = "runtime-benchmarks")]
use crate::impls::benchmarks::{AssetRateArguments, TreasuryArguments};
use frame_support::{
	derive_impl, parameter_types,
	storage::unhashed,
	traits::{
		tokens::{Pay, PayWithSource, PaymentStatus, UnityAssetBalanceConversion},
		NeverEnsureOrigin,
	},
	weights::Weight,
	PalletId, StorageHasher,
};
use pallet_asset_rate::ConversionRateToNative;
use pallet_multi_asset_bounties::{Bounties, Bounty, BountyStatus};
use pallet_treasury::{PaymentState, SpendStatus, Spends};
use sp_runtime::{
	traits::{IdentityLookup, TryConvert},
	BuildStorage, FixedU128,
};
use xcm::{latest::prelude::*, v3::Junctions as V3Junctions};

type Block = frame_system::mocking::MockBlock<Test>;
type AccountId = u64;
type Balance = u64;

frame_support::construct_runtime!(
	pub enum Test {
		System: frame_system,
		Balances: pallet_balances,
		Preimage: pallet_preimage,
		AssetRate: pallet_asset_rate,
		Treasury: pallet_treasury,
		MultiAssetBounties: pallet_multi_asset_bounties,
	}
);

#[derive_impl(frame_system::config_preludes::TestDefaultConfig)]
impl frame_system::Config for Test {
	type Block = Block;
	type AccountData = pallet_balances::AccountData<Balance>;
}

#[derive_impl(pallet_balances::config_preludes::TestDefaultConfig)]
impl pallet_balances::Config for Test {
	type AccountStore = System;
}

impl pallet_preimage::Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type WeightInfo = ();
	type Currency = Balances;
	type ManagerOrigin = frame_system::EnsureRoot<AccountId>;
	type Consideration = ();
}

impl pallet_asset_rate::Config for Test {
	type WeightInfo = ();
	type RuntimeEvent = RuntimeEvent;
	type CreateOrigin = frame_system::EnsureRoot<AccountId>;
	type RemoveOrigin = frame_system::EnsureRoot<AccountId>;
	type UpdateOrigin = frame_system::EnsureRoot<AccountId>;
	type Currency = Balances;
	type AssetKind = VersionedLocatableAsset;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = AssetRateArguments;
}

/// A paymaster that is never meant to be called.
pub struct NoPay;
impl Pay for NoPay {
	type Balance = Balance;
	type Beneficiary = VersionedLocation;
	type AssetKind = VersionedLocatableAsset;
	type Id = u64;
	type Error = ();
	fn pay(_: &VersionedLocation, _: VersionedLocatableAsset, _: Balance) -> Result<u64, ()> {
		Err(())
	}
	fn check_payment(_: u64) -> PaymentStatus {
		PaymentStatus::Unknown
	}
	#[cfg(feature = "runtime-benchmarks")]
	fn ensure_successful(_: &VersionedLocation, _: VersionedLocatableAsset, _: Balance) {}
	#[cfg(feature = "runtime-benchmarks")]
	fn ensure_concluded(_: u64) {}
}
impl PayWithSource for NoPay {
	type Balance = Balance;
	type Source = VersionedLocation;
	type Beneficiary = VersionedLocation;
	type AssetKind = VersionedLocatableAsset;
	type Id = u64;
	type Error = ();
	fn pay(
		_: &VersionedLocation,
		_: &VersionedLocation,
		_: VersionedLocatableAsset,
		_: Balance,
	) -> Result<u64, ()> {
		Err(())
	}
	fn check_payment(_: u64) -> PaymentStatus {
		PaymentStatus::Unknown
	}
	#[cfg(feature = "runtime-benchmarks")]
	fn ensure_successful(
		_: &VersionedLocation,
		_: &VersionedLocation,
		_: VersionedLocatableAsset,
		_: Balance,
	) {
	}
	#[cfg(feature = "runtime-benchmarks")]
	fn ensure_concluded(_: u64) {}
}

parameter_types! {
	pub const TreasuryPalletId: PalletId = PalletId(*b"py/trsry");
}

impl pallet_treasury::Config for Test {
	type Currency = Balances;
	type RejectOrigin = frame_system::EnsureRoot<AccountId>;
	type RuntimeEvent = RuntimeEvent;
	type SpendPeriod = ();
	type Burn = ();
	type BurnDestination = ();
	type PalletId = TreasuryPalletId;
	type SpendFunds = ();
	type MaxApprovals = ConstU32<100>;
	type WeightInfo = ();
	type SpendOrigin = NeverEnsureOrigin<Balance>;
	type AssetKind = VersionedLocatableAsset;
	type Beneficiary = VersionedLocation;
	type BeneficiaryLookup = IdentityLookup<Self::Beneficiary>;
	type Paymaster = NoPay;
	type BalanceConverter = UnityAssetBalanceConversion;
	type PayoutPeriod = ();
	type BlockNumberProvider = System;
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = TreasuryArguments;
}

/// Converts nothing, as no payment is ever made.
pub struct NoSource;
impl<T> TryConvert<T, VersionedLocation> for NoSource {
	fn try_convert(value: T) -> Result<VersionedLocation, T> {
		Err(value)
	}
}

#[cfg(feature = "runtime-benchmarks")]
pub struct BountiesArguments;
#[cfg(feature = "runtime-benchmarks")]
impl
	pallet_multi_asset_bounties::ArgumentsFactory<
		VersionedLocatableAsset,
		VersionedLocation,
		Balance,
	> for BountiesArguments
{
	fn create_asset_kind(seed: u32) -> VersionedLocatableAsset {
		<TreasuryArguments as pallet_treasury::ArgumentsFactory<_, _>>::create_asset_kind(seed)
	}
	fn create_beneficiary(seed: [u8; 32]) -> VersionedLocation {
		<TreasuryArguments as pallet_treasury::ArgumentsFactory<_, _>>::create_beneficiary(seed)
	}
}

impl pallet_multi_asset_bounties::Config for Test {
	type Balance = Balance;
	type RejectOrigin = frame_system::EnsureRoot<AccountId>;
	type SpendOrigin = NeverEnsureOrigin<Balance>;
	type AssetKind = VersionedLocatableAsset;
	type Beneficiary = VersionedLocation;
	type BeneficiaryLookup = IdentityLookup<Self::Beneficiary>;
	type BountyValueMinimum = ();
	type ChildBountyValueMinimum = ();
	type MaxActiveChildBountyCount = ();
	type WeightInfo = ();
	type FundingSource = NoSource;
	type BountySource = NoSource;
	type ChildBountySource = NoSource;
	type Paymaster = NoPay;
	type BalanceConverter = UnityAssetBalanceConversion;
	type Preimages = Preimage;
	type Consideration = ();
	#[cfg(feature = "runtime-benchmarks")]
	type BenchmarkHelper = BountiesArguments;
}

/// Weights that make the number of entries upgraded per step easy to control.
pub struct TestWeights;
impl WeightInfo for TestWeights {
	fn step_base() -> Weight {
		Weight::from_parts(10, 10)
	}
	fn step_item() -> Weight {
		Weight::from_parts(100, 100)
	}
}

pub(crate) type AssetRateMigration =
	AssetRateStage<Test, VersionedLocatableAssetToLatest, TestWeights>;
type TreasuryMigration = TreasurySpendsStage<
	Test,
	(),
	VersionedLocatableAssetToLatest,
	VersionedLocationToLatest,
	TestWeights,
>;
type BountiesMigration = BountiesStage<Test, (), VersionedLocatableAssetToLatest, TestWeights>;
type Migration = MigrateXcmToLatest<(AssetRateMigration, TreasuryMigration, BountiesMigration)>;

pub fn new_test_ext() -> sp_io::TestExternalities {
	let storage = frame_system::GenesisConfig::<Test>::default().build_storage().unwrap();
	let mut ext = sp_io::TestExternalities::new(storage);
	ext.execute_with(|| System::set_block_number(1));
	ext
}

fn v3_asset(para_id: u32, general_index: u128) -> legacy::VersionedLocatableAsset {
	use xcm::v3::Junction::*;
	legacy::VersionedLocatableAsset::V3 {
		location: xcm::v3::Location::new(0, V3Junctions::X1(Parachain(para_id))),
		asset_id: xcm::v3::AssetId::Concrete(xcm::v3::Location::new(
			0,
			V3Junctions::X2(PalletInstance(50), GeneralIndex(general_index)),
		)),
	}
}

fn v4_asset(para_id: u32, general_index: u128) -> legacy::VersionedLocatableAsset {
	use xcm::v4::{AssetId, Junction::*, Location};
	legacy::VersionedLocatableAsset::V4 {
		location: Location::new(0, [Parachain(para_id)]),
		asset_id: AssetId(Location::new(0, [PalletInstance(50), GeneralIndex(general_index)])),
	}
}

fn latest_asset(para_id: u32, general_index: u128) -> VersionedLocatableAsset {
	(
		Location::new(0, [Parachain(para_id)]),
		AssetId(Location::new(0, [PalletInstance(50), GeneralIndex(general_index)])),
	)
		.into()
}

/// Can't be upgraded, as abstract asset ids don't exist after XCM v3.
fn abstract_asset() -> legacy::VersionedLocatableAsset {
	legacy::VersionedLocatableAsset::V3 {
		location: xcm::v3::Location::here(),
		asset_id: xcm::v3::AssetId::Abstract([1; 32]),
	}
}

fn v3_beneficiary(account: u8) -> VersionedLocation {
	VersionedLocation::V3(xcm::v3::Location::new(
		0,
		V3Junctions::X1(xcm::v3::Junction::AccountId32 { network: None, id: [account; 32] }),
	))
}

fn latest_beneficiary(account: u8) -> VersionedLocation {
	Location::new(0, [AccountId32 { network: None, id: [account; 32] }]).into()
}

fn spend<AssetKind>(
	asset_kind: AssetKind,
	beneficiary: VersionedLocation,
) -> SpendStatus<AssetKind, Balance, VersionedLocation, u64, u64> {
	SpendStatus {
		asset_kind,
		amount: 10,
		beneficiary,
		valid_from: 1,
		expire_at: 10,
		status: PaymentState::Pending,
	}
}

fn bounty<AssetKind>(
	asset_kind: AssetKind,
) -> Bounty<
	AccountId,
	Balance,
	AssetKind,
	<Test as frame_system::Config>::Hash,
	u64,
	VersionedLocation,
> {
	Bounty {
		asset_kind,
		value: 10,
		metadata: Default::default(),
		status: BountyStatus::Funded { curator: 4 },
	}
}

/// Inserts a conversion rate, with an asset kind of any version, as it was stored before the
/// migration.
fn insert_rate(asset_kind: impl Encode, rate: FixedU128) {
	unhashed::put(&old_key::<ConversionRateToNative<Test>, _, _>(&asset_kind), &rate);
}

/// Inserts a spend, with an asset kind of any version, as it was stored before the migration.
fn insert_spend(index: u32, spend: impl Encode) {
	unhashed::put(&Spends::<Test>::hashed_key_for(index), &spend);
}

/// Inserts a bounty, with an asset kind of any version, as it was stored before the migration.
fn insert_bounty(index: u32, bounty: impl Encode) {
	unhashed::put(&Bounties::<Test>::hashed_key_for(index), &bounty);
}

/// Fills storage with entries covering every case, returning a check of the expected result.
fn setup() -> impl Fn() {
	let rate = FixedU128::from_u32;
	// Moved to a new key.
	insert_rate(v3_asset(1000, 1), rate(1));
	// Collides with an entry already at the new key, which is kept.
	insert_rate(v3_asset(1000, 2), rate(2));
	insert_rate(latest_asset(1000, 2), rate(20));
	// Can't be upgraded, so it's removed.
	insert_rate(abstract_asset(), rate(3));
	// Already up to date.
	insert_rate(latest_asset(1000, 4), rate(4));

	insert_spend(0, spend(v3_asset(1000, 1), v3_beneficiary(1)));
	// Only the beneficiary needs upgrading.
	insert_spend(1, spend(latest_asset(1000, 1), v3_beneficiary(2)));
	// The asset kind can't be upgraded, so the whole spend is removed.
	insert_spend(2, spend(abstract_asset(), v3_beneficiary(3)));
	// Already up to date.
	insert_spend(3, spend(latest_asset(1000, 4), latest_beneficiary(4)));

	insert_bounty(0, bounty(v3_asset(1000, 1)));
	insert_bounty(1, bounty(abstract_asset()));
	insert_bounty(2, bounty(latest_asset(1000, 2)));

	move || {
		let mut rates: Vec<_> = ConversionRateToNative::<Test>::iter().collect();
		rates.sort_by_key(|(asset_kind, _)| asset_kind.encode());
		let mut expected = vec![
			(latest_asset(1000, 1), rate(1)),
			(latest_asset(1000, 2), rate(20)),
			(latest_asset(1000, 4), rate(4)),
		];
		expected.sort_by_key(|(asset_kind, _)| asset_kind.encode());
		assert_eq!(rates, expected);
		// No entry is left that can't be decoded.
		assert_eq!(count_entries::<ConversionRateToNative<Test>, _>(), 3);

		assert_eq!(
			Spends::<Test>::get(0),
			Some(spend(latest_asset(1000, 1), latest_beneficiary(1)))
		);
		assert_eq!(
			Spends::<Test>::get(1),
			Some(spend(latest_asset(1000, 1), latest_beneficiary(2)))
		);
		assert_eq!(unhashed::get_raw(&Spends::<Test>::hashed_key_for(2)), None);
		assert_eq!(
			Spends::<Test>::get(3),
			Some(spend(latest_asset(1000, 4), latest_beneficiary(4)))
		);
		assert_eq!(Spends::<Test>::iter().count(), 3);

		assert_eq!(Bounties::<Test>::get(0), Some(bounty(latest_asset(1000, 1))));
		assert_eq!(unhashed::get_raw(&Bounties::<Test>::hashed_key_for(1)), None);
		assert_eq!(Bounties::<Test>::get(2), Some(bounty(latest_asset(1000, 2))));
		assert_eq!(Bounties::<Test>::iter().count(), 2);
	}
}

/// Runs the migration with `meter_limit` per step. Returns the number of steps taken.
fn run_stepped(meter_limit: Weight) -> u32 {
	let mut cursor = None;
	let mut steps = 0;
	loop {
		let mut meter = WeightMeter::with_limit(meter_limit);
		cursor = Migration::step(cursor, &mut meter).unwrap();
		steps += 1;
		if cursor.is_none() {
			return steps;
		}
		assert!(steps < 100, "migration doesn't terminate");
	}
}

/// Runs the migration to completion with a single, unlimited meter. Returns the weight consumed.
fn run_all() -> Weight {
	let mut meter = WeightMeter::new();
	let mut cursor = None;
	loop {
		cursor = Migration::step(cursor, &mut meter).unwrap();
		if cursor.is_none() {
			return meter.consumed();
		}
	}
}

#[test]
fn upgrades_all_stages() {
	new_test_ext().execute_with(|| {
		let check = setup();
		let weight = run_all();
		check();
		// At least the base weight once per stage plus one item for each of the 12 entries.
		assert!(weight.all_gte(Weight::from_parts(3 * 10 + 12 * 100, 3 * 10 + 12 * 100)));

		// Running it again changes nothing.
		run_all();
		check();
	});
}

#[test]
fn stepped_upgrades_one_entry_per_step() {
	new_test_ext().execute_with(|| {
		let check = setup();
		// Fits the base weight and a single entry.
		let steps = run_stepped(Weight::from_parts(110, 110));
		check();
		// At least one step per entry, plus one to end each stage and one to end the migration.
		let minimum_steps = 12 + 3 + 1;
		assert!(steps >= minimum_steps, "only {steps} steps");
	});
}

#[test]
fn step_size_does_not_change_the_result() {
	let state_root = || sp_io::storage::root(sp_runtime::StateVersion::V1);
	let small_steps = new_test_ext().execute_with(|| {
		let _ = setup();
		run_stepped(Weight::from_parts(250, 250));
		state_root()
	});
	let one_go = new_test_ext().execute_with(|| {
		let _ = setup();
		run_all();
		state_root()
	});
	assert_eq!(small_steps, one_go);
}

#[test]
fn step_needs_room_for_one_entry() {
	new_test_ext().execute_with(|| {
		let _ = setup();
		let mut meter = WeightMeter::with_limit(Weight::from_parts(109, 109));
		assert_eq!(
			Migration::step(None, &mut meter),
			Err(SteppedMigrationError::InsufficientWeight {
				required: Weight::from_parts(110, 110)
			})
		);
		assert_eq!(meter.consumed(), Weight::zero());
	});
}

#[test]
fn empty_storage_finishes_right_away() {
	new_test_ext().execute_with(|| {
		assert_eq!(run_stepped(Weight::from_parts(110, 110)), 4);
	});
}

#[test]
fn identity_leaves_values_as_they_are() {
	assert_eq!(
		<sp_runtime::traits::Identity as UpgradeToLatest<_>>::upgrade(v3_beneficiary(1)),
		Ok(Upgraded::Unchanged(v3_beneficiary(1)))
	);
}

#[test]
fn converters_upgrade_older_values() {
	type Converter = VersionedLocatableAssetToLatest;
	let latest = latest_asset(1000, 1);
	assert_eq!(Converter::upgrade(v3_asset(1000, 1)), Ok(Upgraded::Changed(latest.clone())));
	assert_eq!(Converter::upgrade(v4_asset(1000, 1)), Ok(Upgraded::Changed(latest.clone())));
	assert_eq!(Converter::upgrade(latest.clone().into()), Ok(Upgraded::Unchanged(latest)));
	assert_eq!(Converter::upgrade(abstract_asset()), Err(abstract_asset()));

	assert_eq!(
		VersionedLocationToLatest::upgrade(v3_beneficiary(1)),
		Ok(Upgraded::Changed(latest_beneficiary(1)))
	);
	assert_eq!(
		VersionedLocationToLatest::upgrade(latest_beneficiary(1)),
		Ok(Upgraded::Unchanged(latest_beneficiary(1)))
	);
}

#[test]
fn legacy_asset_decodes_the_current_one() {
	let v4: VersionedLocatableAsset = VersionedLocatableAsset::V4 {
		location: xcm::v4::Location::new(0, [xcm::v4::Junction::Parachain(1000)]),
		asset_id: xcm::v4::AssetId(xcm::v4::Location::here()),
	};
	for (current, version) in [(v4, 4), (latest_asset(1000, 1), 5)] {
		let legacy = legacy::VersionedLocatableAsset::decode(&mut &current.encode()[..]).unwrap();
		assert_eq!(legacy, current.clone().into());
		let legacy_version = match legacy {
			legacy::VersionedLocatableAsset::V3 { .. } => 3,
			legacy::VersionedLocatableAsset::V4 { .. } => 4,
			legacy::VersionedLocatableAsset::V5 { .. } => 5,
		};
		assert_eq!(legacy_version, version);
		assert_eq!(legacy.encode(), current.encode());
	}
}

#[cfg(feature = "runtime-benchmarks")]
#[test]
fn worst_cases_can_be_upgraded() {
	let location = VersionedLocationToLatest::worst_case_outdated().unwrap();
	assert!(matches!(VersionedLocationToLatest::upgrade(location), Ok(Upgraded::Changed(_))));
	let asset = VersionedLocatableAssetToLatest::worst_case_outdated().unwrap();
	assert!(matches!(VersionedLocatableAssetToLatest::upgrade(asset), Ok(Upgraded::Changed(_))));
}

#[test]
fn raw_keys_fit_the_cursor() {
	// The largest key migrated: `ConversionRateToNative`, hashed with `Blake2_128Concat`.
	let max_key_len = 32 +
		<frame_support::Blake2_128Concat as StorageHasher>::max_len::<
			legacy::VersionedLocatableAsset,
		>();
	assert!(max_key_len <= MAX_RAW_KEY_LEN as usize, "{max_key_len} > {MAX_RAW_KEY_LEN}");
}

#[cfg(feature = "runtime-benchmarks")]
#[test]
fn worst_case_entries_are_upgraded() {
	new_test_ext().execute_with(|| {
		AssetRateMigration::setup_worst_case_entry();
		TreasuryMigration::setup_worst_case_entry();
		BountiesMigration::setup_worst_case_entry();

		// The worst cases are outdated, so they can't be decoded before the migration.
		assert_eq!(ConversionRateToNative::<Test>::iter().count(), 0);
		assert_eq!(Spends::<Test>::get(0), None);
		assert_eq!(Bounties::<Test>::get(0), None);
		run_all();

		let rates: Vec<_> = ConversionRateToNative::<Test>::iter_keys().collect();
		assert!(matches!(rates[..], [VersionedLocatableAsset::V5 { .. }]));
		let spend = Spends::<Test>::get(0).unwrap();
		assert!(matches!(spend.asset_kind, VersionedLocatableAsset::V5 { .. }));
		assert!(matches!(spend.beneficiary, VersionedLocation::V5(_)));
		assert_eq!(spend.amount, Balance::max_value());
		let bounty = Bounties::<Test>::get(0).unwrap();
		assert!(matches!(bounty.asset_kind, VersionedLocatableAsset::V5 { .. }));
	});
}

#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_checks_pass() {
	new_test_ext().execute_with(|| {
		let _ = setup();
		let state = Migration::pre_upgrade().unwrap();
		run_all();
		Migration::post_upgrade(state).unwrap();
	});
}

#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_post_upgrade_fails_on_leftovers() {
	new_test_ext().execute_with(|| {
		let _ = setup();
		let state = Migration::pre_upgrade().unwrap();
		assert!(Migration::post_upgrade(state).is_err());
	});
}

/// Tests of [`AssetTrapsStage`], with asset traps taken from Polkadot.
mod asset_traps {
	use super::*;
	use frame_support::traits::{CrateVersion, PalletInfoAccess};
	use hex_literal::hex;
	use sp_core::H256;
	use sp_runtime::traits::{BlakeTwo256, Hash};
	use stages::AssetTraps;
	use xcm::v3::{
		AssetId as V3AssetId, Fungibility as V3Fungibility, Junction as V3Junction,
		Location as V3Location, MultiAsset as V3Asset, NetworkId as V3NetworkId,
	};

	/// Stands in for the `pallet_xcm` instance holding the asset traps.
	pub struct XcmPallet;
	impl PalletInfoAccess for XcmPallet {
		fn index() -> usize {
			99
		}
		fn name() -> &'static str {
			"XcmPallet"
		}
		fn name_hash() -> [u8; 16] {
			sp_io::hashing::twox_128(Self::name().as_bytes())
		}
		fn module_name() -> &'static str {
			"pallet_xcm"
		}
		fn crate_version() -> CrateVersion {
			CrateVersion::new(1, 0, 0)
		}
	}

	const RELAY_ACCOUNT: [u8; 32] =
		hex!("b6a4eea9cde6e8ece0a6da0f19a467b7451d9a8951c95c9dc7c9c40f16339556");

	fn v3_native_assets(amount: u128) -> xcm::v3::MultiAssets {
		vec![V3Asset::from((V3Location::here(), amount))].into()
	}

	/// An XCM v1 trap of a parachain, Polkadot trap
	/// `0xc48a34abfb48775d99e53666b3911dad9e72e8c2ed71e51dae40a3aed10b3efe`.
	fn v1_parachain_trap() -> LegacyTrap {
		LegacyTrap {
			claimer: V3Location::new(0, V3Junction::Parachain(2030)),
			assets: legacy::VersionedAssets::V1(v3_native_assets(999_612_730_602)),
		}
	}

	/// An XCM v3 trap of a parachain, Polkadot trap
	/// `0xe07e3efa2a79bbe5060c5919af00cb6e94c50c808595912d2868c5d464dbd52e`.
	fn v3_parachain_trap() -> LegacyTrap {
		LegacyTrap {
			claimer: V3Location::new(0, V3Junction::Parachain(2037)),
			assets: legacy::VersionedAssets::V3(v3_native_assets(99_988_406_760)),
		}
	}

	/// An XCM v3 trap of a relay chain account, Polkadot trap
	/// `0x4f809373513e43e8b923c21bc417e03ef7f6a2597f69a1135d036f04753c49e6`.
	fn v3_account_trap() -> LegacyTrap {
		LegacyTrap {
			claimer: V3Location::new(
				0,
				V3Junction::AccountId32 { network: Some(V3NetworkId::Polkadot), id: RELAY_ACCOUNT },
			),
			assets: legacy::VersionedAssets::V3(v3_native_assets(1_270_000_000_000)),
		}
	}

	/// A trap of an abstract asset, which the latest XCM version can't represent.
	fn abstract_trap() -> LegacyTrap {
		LegacyTrap {
			claimer: V3Location::new(0, V3Junction::Parachain(2000)),
			assets: legacy::VersionedAssets::V3(
				vec![V3Asset { id: V3AssetId::Abstract([1; 32]), fun: V3Fungibility::Fungible(1) }]
					.into(),
			),
		}
	}

	parameter_types! {
		pub TestTraps: Vec<LegacyTrap> =
			vec![v1_parachain_trap(), v3_parachain_trap(), v3_account_trap(), abstract_trap()];
	}

	type TrapsMigration = AssetTrapsStage<XcmPallet, TestTraps, TestWeights>;
	type Migration = MigrateXcmToLatest<(TrapsMigration,)>;

	fn run(meter_limit: Weight) -> u32 {
		let mut cursor = None;
		let mut steps = 0;
		loop {
			let mut meter = WeightMeter::with_limit(meter_limit);
			cursor = Migration::step(cursor, &mut meter).unwrap();
			steps += 1;
			if cursor.is_none() {
				return steps;
			}
			assert!(steps < 100, "migration doesn't terminate");
		}
	}

	fn run_all() {
		run(Weight::MAX);
	}

	fn count(hash: H256) -> u32 {
		AssetTraps::<XcmPallet>::get(hash)
	}

	fn latest_hash(trap: &LegacyTrap) -> H256 {
		trap.latest_hash().unwrap()
	}

	/// Traps 2 v1 traps, 1 v3 parachain trap on top of 3 existing ones in the latest version, and 1
	/// abstract trap. The relay account trap isn't in storage.
	fn setup() -> impl Fn() {
		AssetTraps::<XcmPallet>::insert(v1_parachain_trap().hash(), 2);
		AssetTraps::<XcmPallet>::insert(v3_parachain_trap().hash(), 1);
		AssetTraps::<XcmPallet>::insert(latest_hash(&v3_parachain_trap()), 3);
		AssetTraps::<XcmPallet>::insert(abstract_trap().hash(), 1);

		|| {
			assert_eq!(count(v1_parachain_trap().hash()), 0);
			assert_eq!(count(latest_hash(&v1_parachain_trap())), 2);
			assert_eq!(count(v3_parachain_trap().hash()), 0);
			assert_eq!(count(latest_hash(&v3_parachain_trap())), 4);
			assert_eq!(count(v3_account_trap().hash()), 0);
			assert_eq!(count(latest_hash(&v3_account_trap())), 0);
			// Left as it is, as it can't be upgraded.
			assert_eq!(count(abstract_trap().hash()), 1);
			assert_eq!(AssetTraps::<XcmPallet>::iter().count(), 3);
		}
	}

	#[test]
	fn legacy_traps_have_the_keys_of_polkadot() {
		let cases = [
			(
				v1_parachain_trap(),
				&hex!("000100b91f01040000000007eacc8fbde8")[..],
				hex!("c48a34abfb48775d99e53666b3911dad9e72e8c2ed71e51dae40a3aed10b3efe"),
			),
			(
				v3_parachain_trap(),
				&hex!("000100d51f03040000000007e801c64717")[..],
				hex!("e07e3efa2a79bbe5060c5919af00cb6e94c50c808595912d2868c5d464dbd52e"),
			),
			(
				v3_account_trap(),
				&hex!(
					"0001010102b6a4eea9cde6e8ece0a6da0f19a467b7451d9a8951c95c9dc7c9c40f163395560304"
					"000000000b001ce6b12701"
				)[..],
				hex!("4f809373513e43e8b923c21bc417e03ef7f6a2597f69a1135d036f04753c49e6"),
			),
		];
		for (trap, preimage, hash) in cases {
			assert_eq!(trap.encode(), preimage);
			assert_eq!(LegacyTrap::decode(&mut &preimage[..]).unwrap(), trap);
			assert_eq!(trap.hash(), H256(hash));
		}
	}

	#[test]
	fn latest_hash_is_the_key_pallet_xcm_claims_from() {
		// As `pallet_xcm::Pallet::claim_assets` hashes a claim of these assets by this origin.
		let claim_hash = |origin: Location, amount: u128| {
			let assets: Assets = vec![Asset::from((Location::here(), amount))].into();
			BlakeTwo256::hash_of(&(origin, xcm::VersionedAssets::from(assets)))
		};
		assert_eq!(
			v1_parachain_trap().latest_hash(),
			Some(claim_hash(Location::new(0, [Parachain(2030)]), 999_612_730_602))
		);
		assert_eq!(
			v3_parachain_trap().latest_hash(),
			Some(claim_hash(Location::new(0, [Parachain(2037)]), 99_988_406_760))
		);
		let account = AccountId32 { network: Some(NetworkId::Polkadot), id: RELAY_ACCOUNT };
		assert_eq!(
			v3_account_trap().latest_hash(),
			Some(claim_hash(Location::new(0, [account]), 1_270_000_000_000))
		);
		assert_eq!(abstract_trap().latest_hash(), None);
	}

	#[test]
	fn moves_traps_to_their_latest_keys() {
		new_test_ext().execute_with(|| {
			let check = setup();
			run_all();
			check();

			// Running it again changes nothing.
			run_all();
			check();
		});
	}

	#[test]
	fn stepped_moves_one_trap_per_step() {
		new_test_ext().execute_with(|| {
			let check = setup();
			// One step per trap, plus one to end the migration.
			assert_eq!(run(Weight::from_parts(110, 110)), 5);
			check();
		});
	}

	#[test]
	fn step_size_does_not_change_the_result() {
		let state_root = || sp_io::storage::root(sp_runtime::StateVersion::V1);
		let small_steps = new_test_ext().execute_with(|| {
			let _ = setup();
			run(Weight::from_parts(210, 210));
			state_root()
		});
		let one_go = new_test_ext().execute_with(|| {
			let _ = setup();
			run_all();
			state_root()
		});
		assert_eq!(small_steps, one_go);
	}

	#[test]
	fn step_needs_room_for_one_trap() {
		new_test_ext().execute_with(|| {
			let _ = setup();
			let mut meter = WeightMeter::with_limit(Weight::from_parts(109, 109));
			assert_eq!(
				TrapsMigration::step(None, &mut meter),
				Err(SteppedMigrationError::InsufficientWeight {
					required: Weight::from_parts(110, 110)
				})
			);
			assert_eq!(meter.consumed(), Weight::zero());
		});
	}

	#[test]
	fn invalid_cursor_fails() {
		new_test_ext().execute_with(|| {
			let mut meter = WeightMeter::new();
			let cursor = RawKey::try_from(vec![1]).unwrap();
			assert_eq!(
				TrapsMigration::step(Some(cursor), &mut meter),
				Err(SteppedMigrationError::Failed)
			);
		});
	}

	#[cfg(feature = "runtime-benchmarks")]
	#[test]
	fn worst_case_entry_is_moved() {
		new_test_ext().execute_with(|| {
			TrapsMigration::setup_worst_case_entry();
			let trap = v1_parachain_trap();
			assert_eq!(count(trap.hash()), 1);
			assert_eq!(count(latest_hash(&trap)), 1);
			run_all();
			assert_eq!(count(trap.hash()), 0);
			assert_eq!(count(latest_hash(&trap)), 2);
		});
	}

	#[cfg(feature = "try-runtime")]
	#[test]
	fn try_runtime_checks_pass() {
		new_test_ext().execute_with(|| {
			let _ = setup();
			let state = Migration::pre_upgrade().unwrap();
			run_all();
			Migration::post_upgrade(state).unwrap();
		});
	}

	#[cfg(feature = "try-runtime")]
	#[test]
	fn try_runtime_post_upgrade_fails_on_leftovers() {
		new_test_ext().execute_with(|| {
			let _ = setup();
			let state = Migration::pre_upgrade().unwrap();
			assert!(Migration::post_upgrade(state).is_err());
		});
	}
}
