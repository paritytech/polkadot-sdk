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

//! Tests verifying that `#[pallet::call]` preserves lint attributes across generated items.

#![deny(missing_docs, deprecated, non_snake_case, unused_variables, unfulfilled_lint_expectations)]

use frame_support::{
	derive_impl,
	traits::{GetCallIndex, GetCallName},
	weights::Weight,
};

/// Deprecated parameter type used to test `#[allow(deprecated)]` and `#[expect(deprecated)]`.
#[deprecated(note = "use NewParam instead")]
pub type DeprecatedParam = u32;

/// Deprecated helper function called from `feeless_if` / `authorize` closures.
#[deprecated(note = "use new_helper instead")]
pub fn deprecated_helper() -> bool {
	true
}

/// Deprecated weight function called from `#[pallet::weight(...)]` and
/// `#[pallet::weight_of_authorize(...)]`.
#[deprecated(note = "use new_weight instead")]
pub fn deprecated_weight() -> Weight {
	Weight::zero()
}

/// Pallet testing method-level lint attributes on `#[pallet::call]`.
#[frame_support::pallet]
pub mod pallet {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;

	/// Pallet configuration trait.
	#[pallet::config]
	pub trait Config: frame_system::Config {}

	/// Minimal pallet struct.
	#[pallet::pallet]
	pub struct Pallet<T>(_);

	/// Dispatchable calls exercising method-level lint attribute propagation.
	#[pallet::call]
	impl<T: Config> Pallet<T> {
		#[pallet::call_index(0)]
		#[pallet::weight(Weight::zero())]
		#[allow(missing_docs)]
		pub fn undocumented_call(origin: OriginFor<T>) -> DispatchResult {
			ensure_signed(origin)?;
			Ok(())
		}

		/// Call taking a deprecated argument type with `#[allow(deprecated)]`.
		#[pallet::call_index(1)]
		#[pallet::weight(Weight::zero())]
		#[allow(deprecated)]
		pub fn deprecated_arg_call(
			origin: OriginFor<T>,
			_param: DeprecatedParam,
		) -> DispatchResult {
			ensure_signed(origin)?;
			Ok(())
		}

		/// Non-snake-case call with `#[pallet::authorize(...)]` and `#[allow(non_snake_case)]`.
		#[pallet::call_index(2)]
		#[pallet::weight(Weight::zero())]
		#[pallet::authorize(|_source| Ok((ValidTransaction::default(), Weight::zero())))]
		#[pallet::weight_of_authorize(Weight::zero())]
		#[allow(non_snake_case)]
		pub fn NonSnakeCall(origin: OriginFor<T>) -> DispatchResult {
			ensure_authorized(origin)?;
			Ok(())
		}

		/// Call with 8 non-origin parameters and `#[allow(clippy::too_many_arguments)]`.
		#[pallet::call_index(3)]
		#[pallet::weight(Weight::zero())]
		#[allow(clippy::too_many_arguments)]
		pub fn many_args_call(
			origin: OriginFor<T>,
			_a1: u32,
			_a2: u32,
			_a3: u32,
			_a4: u32,
			_a5: u32,
			_a6: u32,
			_a7: u32,
			_a8: u32,
		) -> DispatchResult {
			ensure_signed(origin)?;
			Ok(())
		}

		/// Call using deprecated helper in `weight` and `feeless_if`.
		#[pallet::call_index(4)]
		#[pallet::weight(deprecated_weight())]
		#[pallet::feeless_if(|_origin: &OriginFor<T>| -> bool { deprecated_helper() })]
		#[allow(deprecated)]
		pub fn feeless_deprecated_call(origin: OriginFor<T>) -> DispatchResult {
			ensure_signed(origin)?;
			Ok(())
		}

		/// Call using deprecated helper in `authorize` and `weight_of_authorize`.
		#[pallet::call_index(5)]
		#[pallet::weight(Weight::zero())]
		#[pallet::authorize(|_source| {
			let _ = deprecated_helper();
			Ok((ValidTransaction::default(), Weight::zero()))
		})]
		#[pallet::weight_of_authorize(deprecated_weight())]
		#[allow(deprecated)]
		pub fn authorize_deprecated_call(origin: OriginFor<T>) -> DispatchResult {
			ensure_authorized(origin)?;
			Ok(())
		}

		/// Call with `#[expect(unused_variables)]` on its body.
		#[pallet::call_index(6)]
		#[pallet::weight(Weight::zero())]
		#[expect(unused_variables)]
		pub fn expect_unused_var_call(origin: OriginFor<T>) -> DispatchResult {
			ensure_signed(origin)?;
			let unused = 42u32;
			Ok(())
		}

		/// Call with `#[expect(deprecated, reason = "legacy arg")]`.
		#[pallet::call_index(7)]
		#[pallet::weight(Weight::zero())]
		#[expect(deprecated, reason = "legacy arg")]
		pub fn expect_deprecated_arg_call(
			origin: OriginFor<T>,
			_param: DeprecatedParam,
		) -> DispatchResult {
			ensure_signed(origin)?;
			Ok(())
		}

		/// Call using an inner `#![allow(unused_variables, deprecated)]` inside the body.
		#[pallet::call_index(8)]
		#[pallet::weight(Weight::zero())]
		pub fn inner_allow_body_call(
			origin: OriginFor<T>,
			_param: DeprecatedParam,
		) -> DispatchResult {
			#![allow(unused_variables, deprecated)]
			ensure_signed(origin)?;
			let unused = 42u32;
			Ok(())
		}
	}
}

/// Pallet testing outer `impl`-level lint attributes on `#[pallet::call]`.
#[frame_support::pallet]
pub mod pallet_impl_level {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;

	/// Pallet configuration trait.
	#[pallet::config]
	pub trait Config: frame_system::Config {}

	/// Minimal pallet struct.
	#[pallet::pallet]
	pub struct Pallet<T>(_);

	/// Dispatchable calls covered by `impl`-level `#[allow(missing_docs, deprecated)]`.
	#[pallet::call]
	#[allow(missing_docs, deprecated)]
	impl<T: Config> Pallet<T> {
		#[pallet::call_index(0)]
		#[pallet::weight(Weight::zero())]
		pub fn undocumented_and_deprecated(
			origin: OriginFor<T>,
			_param: DeprecatedParam,
		) -> DispatchResult {
			ensure_signed(origin)?;
			Ok(())
		}
	}
}

/// Pallet testing inner `#![allow(missing_docs)]` inside `#[pallet::call] impl`.
#[frame_support::pallet]
pub mod pallet_inner_impl_level {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;

	/// Pallet configuration trait.
	#[pallet::config]
	pub trait Config: frame_system::Config {}

	/// Minimal pallet struct.
	#[pallet::pallet]
	pub struct Pallet<T>(_);

	/// Dispatchable calls covered by an inner `#![allow(missing_docs)]` attribute.
	#[pallet::call]
	impl<T: Config> Pallet<T> {
		#![allow(missing_docs)]

		#[pallet::call_index(0)]
		#[pallet::weight(Weight::zero())]
		pub fn inner_undocumented(origin: OriginFor<T>) -> DispatchResult {
			ensure_signed(origin)?;
			Ok(())
		}
	}
}

/// Pallet testing `#[deny(unused_variables)]` / `#[forbid(unused_variables)]` with `feeless_if`
/// closures that ignore parameters.
#[frame_support::pallet]
pub mod pallet_feeless_if_deny_forbid_unused_vars {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;

	/// Pallet configuration trait.
	#[pallet::config]
	pub trait Config: frame_system::Config {}

	/// Minimal pallet struct.
	#[pallet::pallet]
	pub struct Pallet<T>(_);

	/// Dispatchable calls covered by `#[deny(unused_variables)]` and `#[forbid(unused_variables)]`.
	#[pallet::call]
	#[deny(unused_variables)]
	impl<T: Config> Pallet<T> {
		/// Call whose `feeless_if` ignores `origin` and `amount` under impl-level `deny`.
		#[pallet::call_index(0)]
		#[pallet::weight(Weight::zero())]
		#[pallet::feeless_if(|origin: &OriginFor<T>, amount: &u32| -> bool { true })]
		pub fn deny_unused_feeless(_origin: OriginFor<T>, _amount: u32) -> DispatchResult {
			Ok(())
		}

		/// Call whose `feeless_if` ignores `origin` and `amount` under method-level `forbid`.
		#[pallet::call_index(1)]
		#[pallet::weight(Weight::zero())]
		#[pallet::feeless_if(|origin: &OriginFor<T>, amount: &u32| -> bool { true })]
		#[forbid(unused_variables)]
		pub fn forbid_unused_feeless(_origin: OriginFor<T>, _amount: u32) -> DispatchResult {
			Ok(())
		}
	}
}

/// Pallet testing `#[forbid(deprecated)]` on `impl` with a `#[deprecated]` method using explicit
/// `weight`, `feeless_if`, `authorize`, and `weight_of_authorize`.
#[frame_support::pallet]
pub mod pallet_forbid_deprecated_with_deprecated_call {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;

	/// Pallet configuration trait.
	#[pallet::config]
	pub trait Config: frame_system::Config {}

	/// Minimal pallet struct.
	#[pallet::pallet]
	pub struct Pallet<T>(_);

	/// Dispatchable calls under `#[forbid(deprecated)]`.
	#[pallet::call]
	#[forbid(deprecated)]
	impl<T: Config> Pallet<T> {
		/// Deprecated call with explicit weight, `feeless_if`, `authorize`, and
		/// `weight_of_authorize`.
		#[pallet::call_index(0)]
		#[pallet::weight(Weight::zero())]
		#[pallet::feeless_if(|origin: &OriginFor<T>, amount: &u32| -> bool { true })]
		#[pallet::authorize(|_source, _amount| Ok((ValidTransaction::default(), Weight::zero())))]
		#[pallet::weight_of_authorize(Weight::zero())]
		#[deprecated = "use new_call"]
		pub fn deprecated_under_forbid(_origin: OriginFor<T>, _amount: u32) -> DispatchResult {
			Ok(())
		}
	}
}

/// Pallet testing `warn`, `deny`, and `forbid` lint attributes on `#[pallet::call]` `impl` and
/// methods when bodies obey those lints.
#[frame_support::pallet]
pub mod pallet_warn_deny_forbid {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;

	/// Pallet configuration trait.
	#[pallet::config]
	pub trait Config: frame_system::Config {}

	/// Minimal pallet struct.
	#[pallet::pallet]
	pub struct Pallet<T>(_);

	/// Dispatchable calls carrying `warn`, `deny`, and `forbid` attributes.
	#[pallet::call]
	#[warn(trivial_numeric_casts)]
	#[deny(unused_mut)]
	#[forbid(unsafe_code)]
	impl<T: Config> Pallet<T> {
		/// Call carrying method-level `warn`, `deny`, and `forbid`.
		#[pallet::call_index(0)]
		#[pallet::weight(Weight::zero())]
		#[warn(unused_results)]
		#[deny(trivial_casts)]
		#[forbid(variant_size_differences)]
		pub fn clean_linted_call(origin: OriginFor<T>) -> DispatchResult {
			let _ = ensure_signed(origin)?;
			Ok(())
		}
	}
}

#[allow(missing_docs)]
mod mock {
	use super::*;

	type Block = frame_system::mocking::MockBlock<Runtime>;

	frame_support::construct_runtime!(
		pub enum Runtime {
			System: frame_system,
			TestPallet: pallet,
			ImplLevelPallet: pallet_impl_level,
			InnerImplLevelPallet: pallet_inner_impl_level,
			FeelessDenyForbidPallet: pallet_feeless_if_deny_forbid_unused_vars,
			ForbidDeprecatedPallet: pallet_forbid_deprecated_with_deprecated_call,
			WarnDenyForbidPallet: pallet_warn_deny_forbid,
		}
	);

	#[derive_impl(frame_system::config_preludes::TestDefaultConfig)]
	impl frame_system::Config for Runtime {
		type Block = Block;
	}

	impl pallet::Config for Runtime {}
	impl pallet_impl_level::Config for Runtime {}
	impl pallet_inner_impl_level::Config for Runtime {}
	impl pallet_feeless_if_deny_forbid_unused_vars::Config for Runtime {}
	impl pallet_forbid_deprecated_with_deprecated_call::Config for Runtime {}
	impl pallet_warn_deny_forbid::Config for Runtime {}
}

#[test]
fn call_lint_attrs_preserved() {
	let undocumented = pallet::Call::<mock::Runtime>::new_call_variant_undocumented_call();
	assert_eq!(undocumented.get_call_index(), 0);
	assert_eq!(undocumented.get_call_name(), "undocumented_call");

	#[allow(deprecated)]
	let deprecated_arg = pallet::Call::<mock::Runtime>::new_call_variant_deprecated_arg_call(1);
	assert_eq!(deprecated_arg.get_call_index(), 1);
	assert_eq!(deprecated_arg.get_call_name(), "deprecated_arg_call");

	#[allow(non_snake_case)]
	let non_snake = pallet::Call::<mock::Runtime>::new_call_variant_NonSnakeCall();
	assert_eq!(non_snake.get_call_index(), 2);
	assert_eq!(non_snake.get_call_name(), "NonSnakeCall");

	let many_args =
		pallet::Call::<mock::Runtime>::new_call_variant_many_args_call(1, 2, 3, 4, 5, 6, 7, 8);
	assert_eq!(many_args.get_call_index(), 3);
	assert_eq!(many_args.get_call_name(), "many_args_call");

	let impl_level =
		pallet_impl_level::Call::<mock::Runtime>::new_call_variant_undocumented_and_deprecated(1);
	assert_eq!(impl_level.get_call_index(), 0);
	assert_eq!(impl_level.get_call_name(), "undocumented_and_deprecated");

	let inner_impl =
		pallet_inner_impl_level::Call::<mock::Runtime>::new_call_variant_inner_undocumented();
	assert_eq!(inner_impl.get_call_index(), 0);
	assert_eq!(inner_impl.get_call_name(), "inner_undocumented");

	let inner_body = pallet::Call::<mock::Runtime>::new_call_variant_inner_allow_body_call(1);
	assert_eq!(inner_body.get_call_index(), 8);
	assert_eq!(inner_body.get_call_name(), "inner_allow_body_call");

	let deny_feeless =
		pallet_feeless_if_deny_forbid_unused_vars::Call::<mock::Runtime>::new_call_variant_deny_unused_feeless(1);
	assert_eq!(deny_feeless.get_call_index(), 0);
	assert_eq!(deny_feeless.get_call_name(), "deny_unused_feeless");

	let forbid_feeless =
		pallet_feeless_if_deny_forbid_unused_vars::Call::<mock::Runtime>::new_call_variant_forbid_unused_feeless(1);
	assert_eq!(forbid_feeless.get_call_index(), 1);
	assert_eq!(forbid_feeless.get_call_name(), "forbid_unused_feeless");

	let forbid_dep =
		pallet_forbid_deprecated_with_deprecated_call::Call::<mock::Runtime>::new_call_variant_deprecated_under_forbid(1);
	assert_eq!(forbid_dep.get_call_index(), 0);
	assert_eq!(forbid_dep.get_call_name(), "deprecated_under_forbid");

	let warn_deny_forbid =
		pallet_warn_deny_forbid::Call::<mock::Runtime>::new_call_variant_clean_linted_call();
	assert_eq!(warn_deny_forbid.get_call_index(), 0);
	assert_eq!(warn_deny_forbid.get_call_name(), "clean_linted_call");
}
