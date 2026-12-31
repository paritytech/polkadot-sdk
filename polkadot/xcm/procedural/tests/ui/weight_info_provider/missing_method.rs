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

//! Test error when a generated weight is missing and its method is not skipped.

use frame_support::weights::Weight;
use xcm_weights::XcmFungibleWeightInfo;

extern crate self as pallet_xcm_benchmarks;

pub mod xcm_weights {
	use frame_support::weights::Weight;

	pub trait XcmFungibleWeightInfo {
		fn withdraw_asset() -> Weight;
		fn reserve_asset_deposited() -> Weight;
		fn receive_teleported_asset() -> Weight;
		fn transfer_asset() -> Weight;
		fn transfer_reserve_asset() -> Weight;
		fn deposit_asset() -> Weight;
		fn deposit_reserve_asset() -> Weight;
		fn initiate_reserve_withdraw() -> Weight;
		fn initiate_teleport() -> Weight;
		fn initiate_transfer() -> Weight;
	}
}

struct GeneratedWeights;

// `initiate_transfer` is missing.
impl GeneratedWeights {
	fn withdraw_asset() -> Weight {
		Weight::zero()
	}
	fn reserve_asset_deposited() -> Weight {
		Weight::zero()
	}
	fn receive_teleported_asset() -> Weight {
		Weight::zero()
	}
	fn transfer_asset() -> Weight {
		Weight::zero()
	}
	fn transfer_reserve_asset() -> Weight {
		Weight::zero()
	}
	fn deposit_asset() -> Weight {
		Weight::zero()
	}
	fn deposit_reserve_asset() -> Weight {
		Weight::zero()
	}
	fn initiate_reserve_withdraw() -> Weight {
		Weight::zero()
	}
	fn initiate_teleport() -> Weight {
		Weight::zero()
	}
}

xcm_procedural::impl_xcm_fungible_weight_info_provider!(struct Weights = GeneratedWeights);

fn main() {
	Weights::initiate_transfer();
}
