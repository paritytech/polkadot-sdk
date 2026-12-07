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

//! Weights of the price oracle pallet.

use frame_support::weights::Weight;

/// Weight functions needed for the pallet.
pub trait WeightInfo {
	/// Processing an inherent with `r` reports.
	fn process_reports(r: u32) -> Weight;
	/// Setting the parameters.
	fn set_parameters() -> Weight;
	/// Setting the pause flags.
	fn set_pause() -> Weight;
	/// Adding or updating a venue.
	fn set_venue() -> Weight;
	/// Removing a venue.
	fn remove_venue() -> Weight;
	/// Adding or updating a market.
	fn set_market() -> Weight;
	/// Removing a market.
	fn remove_market() -> Weight;
	/// Adding or updating a pair.
	fn set_pair() -> Weight;
	/// Setting the cross rates of a pair.
	fn set_cross_rates() -> Weight;
	/// Removing a pair.
	fn remove_pair() -> Weight;
}

/// Placeholder weight of a call of [`Config::AdminOrigin`](crate::Config::AdminOrigin): 2 ms of
/// computation and 32 KiB of proof.
// TODO: replace by benchmarked weights.
const ADMIN_CALL: Weight = Weight::from_parts(2_000_000_000, 32 * 1024);

/// Placeholder weights, not benchmarked. They are set high for a set of some tens of signers
/// and a few pairs, so that the calls are not free.
// TODO: replace by benchmarked weights.
impl WeightInfo for () {
	/// 5 ms and 64 KiB of proof for reading and writing the votes and prices, plus 100 us and
	/// 256 bytes for each report. Checking one signature takes about half of the 100 us.
	fn process_reports(r: u32) -> Weight {
		Weight::from_parts(5_000_000_000, 64 * 1024)
			.saturating_add(Weight::from_parts(100_000_000, 256).saturating_mul(r.into()))
	}
	fn set_parameters() -> Weight {
		ADMIN_CALL
	}
	fn set_pause() -> Weight {
		ADMIN_CALL
	}
	fn set_venue() -> Weight {
		ADMIN_CALL
	}
	fn remove_venue() -> Weight {
		ADMIN_CALL
	}
	fn set_market() -> Weight {
		ADMIN_CALL
	}
	fn remove_market() -> Weight {
		ADMIN_CALL
	}
	fn set_pair() -> Weight {
		ADMIN_CALL
	}
	fn set_cross_rates() -> Weight {
		ADMIN_CALL
	}
	fn remove_pair() -> Weight {
		ADMIN_CALL
	}
}
