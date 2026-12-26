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

//! Deprecated type alias used to verify `#[allow(deprecated)]` propagation in `#[pallet::call]`.

#[deprecated(note = "use NewParam instead")]
pub type DeprecatedParam = u32;

/// Pallet testing lint attributes under `--deny=warnings`.
#[frame_support::pallet(dev_mode)]
pub mod pallet {
	use super::*;
	use frame_support::pallet_prelude::DispatchResult;
	use frame_system::pallet_prelude::OriginFor;

	/// Pallet configuration trait.
	#[pallet::config]
	pub trait Config: frame_system::Config {}

	/// Minimal pallet struct.
	#[pallet::pallet]
	pub struct Pallet<T>(core::marker::PhantomData<T>);

	/// Dispatchable calls exercising lint attribute propagation.
	#[pallet::call]
	impl<T: Config> Pallet<T> {
		#[allow(missing_docs)]
		pub fn undocumented_call(_origin: OriginFor<T>) -> DispatchResult {
			Ok(())
		}

		/// Call taking a deprecated argument type.
		#[allow(deprecated)]
		pub fn deprecated_arg_call(
			_origin: OriginFor<T>,
			_param: DeprecatedParam,
		) -> DispatchResult {
			Ok(())
		}

		/// Non-snake-case call.
		#[allow(non_snake_case)]
		pub fn NonSnakeCall(_origin: OriginFor<T>) -> DispatchResult {
			Ok(())
		}

		/// Call with `#[expect(unused_variables)]` on its body.
		#[expect(unused_variables)]
		pub fn expect_unused_var(_origin: OriginFor<T>) -> DispatchResult {
			let unused = 42u32;
			Ok(())
		}
	}
}

fn main() {}
