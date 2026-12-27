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

//! Verify `warn`, `deny`, and `forbid` remain enforced on `#[pallet::call]` methods and `impl`s.

#[frame_support::pallet(dev_mode)]
pub mod pallet {
	use frame_support::pallet_prelude::DispatchResult;
	use frame_system::pallet_prelude::OriginFor;

	#[pallet::config]
	pub trait Config: frame_system::Config {}

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		#[warn(trivial_numeric_casts)]
		pub fn warn_call(_origin: OriginFor<T>) -> DispatchResult {
			let _ = 1u32 as u32;
			Ok(())
		}

		#[deny(trivial_numeric_casts)]
		pub fn deny_call(_origin: OriginFor<T>) -> DispatchResult {
			let _ = 2u32 as u32;
			Ok(())
		}
	}
}

#[frame_support::pallet(dev_mode)]
pub mod pallet_forbid {
	use frame_support::pallet_prelude::DispatchResult;
	use frame_system::pallet_prelude::OriginFor;

	#[pallet::config]
	pub trait Config: frame_system::Config {}

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	#[pallet::call]
	#[forbid(trivial_numeric_casts)]
	impl<T: Config> Pallet<T> {
		pub fn forbid_call(_origin: OriginFor<T>) -> DispatchResult {
			let _ = 3u32 as u32;
			Ok(())
		}
	}
}

fn main() {}
