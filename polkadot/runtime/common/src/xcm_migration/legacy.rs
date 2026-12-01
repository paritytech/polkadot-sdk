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

//! Types as they were encoded in storage before [`super::MigrateXcmToLatest`], used only to
//! decode the data it upgrades.

use codec::{Decode, Encode, MaxEncodedLen};
use sp_core::H256;
use sp_runtime::traits::{BlakeTwo256, Hash};

/// [`crate::impls::VersionedLocatableAsset`] before its XCM v3 variant was removed.
///
/// Every encoding of the current type decodes to this one, to the variant of the same version.
#[derive(Encode, Decode, Eq, PartialEq, Clone, Debug, MaxEncodedLen)]
pub enum VersionedLocatableAsset {
	#[codec(index = 3)]
	V3 { location: xcm::v3::Location, asset_id: xcm::v3::AssetId },
	#[codec(index = 4)]
	V4 { location: xcm::v4::Location, asset_id: xcm::v4::AssetId },
	#[codec(index = 5)]
	V5 { location: xcm::v5::Location, asset_id: xcm::v5::AssetId },
}

impl From<crate::impls::VersionedLocatableAsset> for VersionedLocatableAsset {
	fn from(asset: crate::impls::VersionedLocatableAsset) -> Self {
		use crate::impls::VersionedLocatableAsset as Current;
		match asset {
			Current::V4 { location, asset_id } => Self::V4 { location, asset_id },
			Current::V5 { location, asset_id } => Self::V5 { location, asset_id },
		}
	}
}

/// `xcm::VersionedAssets` as it was encoded by XCM v1, v2 and v3, used to find the asset traps that
/// [`super::AssetTrapsStage`] upgrades.
///
/// The types of XCM v1 and v2 no longer exist, so their variants hold XCM v3 assets. This is only
/// valid for assets whose encoding didn't change since then: concrete, fungible assets whose
/// location only has junctions that encode the same in every version, like `Parachain`,
/// `PalletInstance` or `GeneralIndex`. An asset trap given with any other asset can't be found, so
/// it's left as it is.
#[derive(Encode, Decode, Eq, PartialEq, Clone, Debug)]
pub enum VersionedAssets {
	#[codec(index = 1)]
	V1(xcm::v3::MultiAssets),
	#[codec(index = 2)]
	V2(xcm::v3::MultiAssets),
	#[codec(index = 3)]
	V3(xcm::v3::MultiAssets),
}

impl VersionedAssets {
	/// The assets, in XCM v3.
	pub fn as_v3(&self) -> &xcm::v3::MultiAssets {
		match self {
			Self::V1(assets) | Self::V2(assets) | Self::V3(assets) => assets,
		}
	}
}

/// An asset trap of `pallet_xcm::AssetTraps` created before XCM v4, given by its preimage.
///
/// `pallet_xcm` keys asset traps by the hash of the origin that trapped the assets and the assets
/// themselves, in the XCM version of the time. [`super::AssetTrapsStage`] moves the trap to the key
/// of the same claimer and assets in the latest XCM version, where they can be claimed again.
///
/// As with [`VersionedAssets`], the claimer of an XCM v1 or v2 trap is given in XCM v3, which is
/// only valid if its encoding didn't change, e.g. for `Parachain` junctions.
#[derive(Encode, Decode, Eq, PartialEq, Clone, Debug)]
pub struct LegacyTrap {
	/// The origin that trapped the assets, and that can claim them.
	pub claimer: xcm::v3::Location,
	/// The trapped assets.
	pub assets: VersionedAssets,
}

impl LegacyTrap {
	/// The key of the trap in `pallet_xcm::AssetTraps`.
	pub fn hash(&self) -> H256 {
		BlakeTwo256::hash_of(&(&self.claimer, &self.assets))
	}

	/// The key of the same trap in the latest XCM version, the one that
	/// `pallet_xcm::Pallet::claim_assets` looks up.
	///
	/// `None` if the claimer or the assets can't be represented in the latest XCM version.
	pub fn latest_hash(&self) -> Option<H256> {
		let claimer =
			xcm::latest::Location::try_from(xcm::VersionedLocation::V3(self.claimer)).ok()?;
		let assets =
			xcm::latest::Assets::try_from(xcm::VersionedAssets::V3(self.assets.as_v3().clone()))
				.ok()?;
		// As hashed by `pallet_xcm`, which versions the assets but not the origin.
		Some(BlakeTwo256::hash_of(&(&claimer, &xcm::VersionedAssets::from(assets))))
	}
}
