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

use crate::{AssetsInHolding, Weight};
use core::result::Result;
use sp_weights::WeightMeter;
use xcm::latest::{Asset, Error as XcmError, Location, Result as XcmResult, XcmContext};

/// Facility for asset transacting.
///
/// This should work with as many asset/location combinations as possible. Locations to support may
/// include non-account locations such as a `[Junction::Parachain]`. Different
/// chains may handle them in different ways.
///
/// Can be amalgamated as a tuple of items that implement this trait. In such executions, if any of
/// the transactors returns `Ok(())`, then it will short circuit. Else, execution is passed to the
/// next transactor.
pub trait TransactAsset {
	/// Ensure that `check_in` will do as expected.
	///
	/// When composed as a tuple, all type-items are called and at least one must result in `Ok`.
	fn can_check_in(_origin: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
		Err(XcmError::Unimplemented)
	}

	/// An asset has been teleported in from the given origin. This should do whatever housekeeping
	/// is needed.
	///
	/// NOTE: This will make only a best-effort at bookkeeping. The caller should ensure that
	/// `can_check_in` has returned with `Ok` in order to guarantee that this operation proceeds
	/// properly.
	///
	/// Implementation note: In general this will do one of two things: On chains where the asset is
	/// native, it will reduce the assets from a special "teleported" account so that a)
	/// total-issuance is preserved; and b) to ensure that no more assets can be teleported in than
	/// were teleported out overall (this should not be needed if the teleporting chains are to be
	/// trusted, but better to be safe than sorry). On chains where the asset is not native then it
	/// will generally just be a no-op.
	///
	/// When composed as a tuple, all type-items are called. It is up to the implementer that there
	/// exists no value for `_what` which can cause side-effects for more than one of the
	/// type-items.
	fn check_in(_origin: &Location, _what: &Asset, _context: &XcmContext) {}

	/// Ensure that `check_out` will do as expected.
	///
	/// When composed as a tuple, all type-items are called and at least one must result in `Ok`.
	fn can_check_out(_dest: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
		Err(XcmError::Unimplemented)
	}

	/// An asset has been teleported out to the given destination. This should do whatever
	/// housekeeping is needed.
	///
	/// Implementation note: In general this will do one of two things: On chains where the asset is
	/// native, it will increase the assets in a special "teleported" account so that a)
	/// total-issuance is preserved; and b) to ensure that no more assets can be teleported in than
	/// were teleported out overall (this should not be needed if the teleporting chains are to be
	/// trusted, but better to be safe than sorry). On chains where the asset is not native then it
	/// will generally just be a no-op.
	///
	/// When composed as a tuple, all type-items are called. It is up to the implementer that there
	/// exists no value for `_what` which can cause side-effects for more than one of the
	/// type-items.
	fn check_out(_dest: &Location, _what: &Asset, _context: &XcmContext) {}

	/// Deposit the `what` asset in holding into the account of `who`.
	///
	/// Implementations should return `XcmError::FailedToTransactAsset` if deposit failed.
	fn deposit_asset(
		what: AssetsInHolding,
		_who: &Location,
		_context: Option<&XcmContext>,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		Err((what, XcmError::Unimplemented))
	}

	/// Like `deposit_asset`, with metered weight. Must stay within `meter` and record use in it,
	/// also on failure. See [`Self::metered_weight_limit`].
	fn deposit_asset_metered(
		what: AssetsInHolding,
		who: &Location,
		context: Option<&XcmContext>,
		_meter: &mut WeightMeter,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		Self::deposit_asset(what, who, context)
	}

	/// Max metered weight one withdrawal or deposit of `what` may use; zero if none.
	///
	/// Metered weight is not benchmarked, as it is only known after the work, e.g. a contract
	/// call. Only the `_metered` methods get it, from a meter the executor charges the message
	/// for. The other methods must fail if they need some.
	///
	/// When composed as a tuple, the highest limit of all type-items is returned.
	fn metered_weight_limit(_what: &Asset) -> Weight {
		Weight::zero()
	}

	/// Withdraw the given asset from the consensus system.
	///
	/// Return the actual asset(s) withdrawn, which should always be equal to `_what`.
	///
	/// The XCM `_maybe_context` parameter may be `None` when the caller of `withdraw_asset` is
	/// outside of the context of a currently-executing XCM. An example will be the `charge_fees`
	/// method in the XCM executor.
	///
	/// Implementations should return `XcmError::FailedToTransactAsset` if withdraw failed.
	fn withdraw_asset(
		_what: &Asset,
		_who: &Location,
		_maybe_context: Option<&XcmContext>,
	) -> Result<AssetsInHolding, XcmError> {
		Err(XcmError::Unimplemented)
	}

	/// Like `withdraw_asset`, with metered weight. Must stay within `meter` and record use in it,
	/// also on failure. See [`Self::metered_weight_limit`].
	fn withdraw_asset_metered(
		what: &Asset,
		who: &Location,
		maybe_context: Option<&XcmContext>,
		_meter: &mut WeightMeter,
	) -> Result<AssetsInHolding, XcmError> {
		Self::withdraw_asset(what, who, maybe_context)
	}

	/// Move an `asset` `from` one location in `to` another location.
	///
	/// Returns `XcmError::FailedToTransactAsset` if transfer failed.
	///
	/// ## Notes
	/// This function is meant to only be implemented by the type implementing `TransactAsset`, and
	/// not be called directly. Most common API usages will instead call `transfer_asset`, which in
	/// turn has a default implementation that calls `internal_transfer_asset`. As such, **please
	/// do not call this method directly unless you know what you're doing**.
	fn internal_transfer_asset(
		_asset: &Asset,
		_from: &Location,
		_to: &Location,
		_context: &XcmContext,
	) -> Result<Asset, XcmError> {
		Err(XcmError::Unimplemented)
	}

	/// Like `internal_transfer_asset`, with metered weight. Must stay within `meter` and record
	/// use in it, also on failure. See [`Self::metered_weight_limit`].
	fn internal_transfer_asset_metered(
		asset: &Asset,
		from: &Location,
		to: &Location,
		context: &XcmContext,
		_meter: &mut WeightMeter,
	) -> Result<Asset, XcmError> {
		Self::internal_transfer_asset(asset, from, to, context)
	}

	/// Move an `asset` `from` one location in `to` another location.
	///
	/// Attempts to use `internal_transfer_asset` and if not available then falls back to using a
	/// two-part withdraw/deposit.
	fn transfer_asset(
		asset: &Asset,
		from: &Location,
		to: &Location,
		context: &XcmContext,
	) -> Result<Asset, XcmError> {
		match Self::internal_transfer_asset(asset, from, to, context) {
			Err(XcmError::AssetNotFound | XcmError::Unimplemented) => {
				let credit = Self::withdraw_asset(asset, from, Some(context))?;
				Self::deposit_asset(credit, to, Some(context)).map_err(|(unspent, error)| {
					// best effort try to return the assets to original owner
					let _ = Self::deposit_asset(unspent, from, Some(context));
					error
				})?;
				Ok(asset.clone())
			},
			result => result,
		}
	}

	/// Like `transfer_asset`, with metered weight. A fallback to withdraw and deposit may use
	/// [`Self::metered_weight_limit`] twice.
	fn transfer_asset_metered(
		asset: &Asset,
		from: &Location,
		to: &Location,
		context: &XcmContext,
		meter: &mut WeightMeter,
	) -> Result<Asset, XcmError> {
		match Self::internal_transfer_asset_metered(asset, from, to, context, meter) {
			Err(XcmError::AssetNotFound | XcmError::Unimplemented) => {
				let credit = Self::withdraw_asset_metered(asset, from, Some(context), meter)?;
				Self::deposit_asset_metered(credit, to, Some(context), meter).map_err(
					|(unspent, error)| {
						// best effort try to return the assets to original owner
						let _ = Self::deposit_asset_metered(unspent, from, Some(context), meter);
						error
					},
				)?;
				Ok(asset.clone())
			},
			result => result,
		}
	}

	/// Take `what` out of holding for the asset trap, which records it for its claimer.
	///
	/// By default, `what` is deposited into the account at `trap`.
	///
	/// The trap has no metered weight, and messages out of weight or fees get trapped too. So an
	/// implementation that needs metered weight (see [`Self::metered_weight_limit`]) must trap in
	/// place, leaving the asset in the account that holds it while in holding.
	///
	/// When composed as a tuple, type-items are called in order until one handles `what`.
	fn trap_asset(
		what: AssetsInHolding,
		trap: &Location,
		context: Option<&XcmContext>,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		Self::deposit_asset(what, trap, context)
	}

	/// Bring `what` back into holding from where [`Self::trap_asset`] left it.
	///
	/// By default, `what` is withdrawn from the account at `trap`.
	///
	/// Only for the asset trap, for an asset it just took off its records. If trapped in place,
	/// any other call would hand out what backs other claims. It should check the asset is still
	/// held.
	///
	/// Unlike trapping, claiming can use metered weight, paid by the claimer. The trap passes an
	/// empty meter if it has none.
	///
	/// When composed as a tuple, type-items are called in order until one handles `what`.
	fn claim_trapped_asset(
		what: &Asset,
		trap: &Location,
		context: Option<&XcmContext>,
		meter: &mut WeightMeter,
	) -> Result<AssetsInHolding, XcmError> {
		Self::withdraw_asset_metered(what, trap, context, meter)
	}

	/// An asset has been minted and the imbalance returned into holding. This should do whatever
	/// housekeeping is needed.
	///
	/// When composed as a tuple, all type-items are called and at least one must result in `Ok`.
	fn mint_asset(_what: &Asset, _context: &XcmContext) -> Result<AssetsInHolding, XcmError> {
		Err(XcmError::Unimplemented)
	}
}

#[impl_trait_for_tuples::impl_for_tuples(30)]
impl TransactAsset for Tuple {
	fn can_check_in(origin: &Location, what: &Asset, context: &XcmContext) -> XcmResult {
		for_tuples!( #(
			match Tuple::can_check_in(origin, what, context) {
				Err(XcmError::AssetNotFound) | Err(XcmError::Unimplemented) => (),
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::can_check_in",
			?what,
			?origin,
			?context,
			"asset not found",
		);
		Err(XcmError::AssetNotFound)
	}

	fn check_in(origin: &Location, what: &Asset, context: &XcmContext) {
		for_tuples!( #(
			Tuple::check_in(origin, what, context);
		)* );
	}

	fn can_check_out(dest: &Location, what: &Asset, context: &XcmContext) -> XcmResult {
		for_tuples!( #(
			match Tuple::can_check_out(dest, what, context) {
				Err(XcmError::AssetNotFound) | Err(XcmError::Unimplemented) => (),
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::can_check_out",
			?what,
			?dest,
			?context,
			"asset not found",
		);
		Err(XcmError::AssetNotFound)
	}

	fn check_out(dest: &Location, what: &Asset, context: &XcmContext) {
		for_tuples!( #(
			Tuple::check_out(dest, what, context);
		)* );
	}

	fn deposit_asset(
		mut what: AssetsInHolding,
		who: &Location,
		context: Option<&XcmContext>,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		for_tuples!( #(
			match Tuple::deposit_asset(what, who, context) {
				Err((unspent, XcmError::AssetNotFound)) | Err((unspent, XcmError::Unimplemented)) => {
					what = unspent;
					// continue
				},
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::deposit_asset",
			?what,
			?who,
			?context,
			"did not deposit asset",
		);
		Err((what, XcmError::AssetNotFound))
	}

	fn deposit_asset_metered(
		mut what: AssetsInHolding,
		who: &Location,
		context: Option<&XcmContext>,
		meter: &mut WeightMeter,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		for_tuples!( #(
			match Tuple::deposit_asset_metered(what, who, context, meter) {
				Err((unspent, XcmError::AssetNotFound)) | Err((unspent, XcmError::Unimplemented)) => {
					what = unspent;
					// continue
				},
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::deposit_asset_metered",
			?what,
			?who,
			?context,
			"did not deposit asset",
		);
		Err((what, XcmError::AssetNotFound))
	}

	fn withdraw_asset(
		what: &Asset,
		who: &Location,
		maybe_context: Option<&XcmContext>,
	) -> Result<AssetsInHolding, XcmError> {
		for_tuples!( #(
			match Tuple::withdraw_asset(what, who, maybe_context) {
				Err(XcmError::AssetNotFound) | Err(XcmError::Unimplemented) => (),
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::withdraw_asset",
			?what,
			?who,
			?maybe_context,
			"did not withdraw asset",
		);
		Err(XcmError::AssetNotFound)
	}

	fn metered_weight_limit(what: &Asset) -> Weight {
		let mut limit = Weight::zero();
		for_tuples!( #(
			limit = limit.max(Tuple::metered_weight_limit(what));
		)* );
		limit
	}

	fn withdraw_asset_metered(
		what: &Asset,
		who: &Location,
		maybe_context: Option<&XcmContext>,
		meter: &mut WeightMeter,
	) -> Result<AssetsInHolding, XcmError> {
		for_tuples!( #(
			match Tuple::withdraw_asset_metered(what, who, maybe_context, meter) {
				Err(XcmError::AssetNotFound) | Err(XcmError::Unimplemented) => (),
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::withdraw_asset_metered",
			?what,
			?who,
			?maybe_context,
			"did not withdraw asset",
		);
		Err(XcmError::AssetNotFound)
	}

	fn internal_transfer_asset(
		what: &Asset,
		from: &Location,
		to: &Location,
		context: &XcmContext,
	) -> Result<Asset, XcmError> {
		for_tuples!( #(
			match Tuple::internal_transfer_asset(what, from, to, context) {
				Err(XcmError::AssetNotFound) | Err(XcmError::Unimplemented) => (),
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::internal_transfer_asset",
			?what,
			?from,
			?to,
			?context,
			"did not transfer asset",
		);
		Err(XcmError::AssetNotFound)
	}

	fn internal_transfer_asset_metered(
		what: &Asset,
		from: &Location,
		to: &Location,
		context: &XcmContext,
		meter: &mut WeightMeter,
	) -> Result<Asset, XcmError> {
		for_tuples!( #(
			match Tuple::internal_transfer_asset_metered(what, from, to, context, meter) {
				Err(XcmError::AssetNotFound) | Err(XcmError::Unimplemented) => (),
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::internal_transfer_asset_metered",
			?what,
			?from,
			?to,
			?context,
			"did not transfer asset",
		);
		Err(XcmError::AssetNotFound)
	}

	fn trap_asset(
		mut what: AssetsInHolding,
		trap: &Location,
		context: Option<&XcmContext>,
	) -> Result<(), (AssetsInHolding, XcmError)> {
		for_tuples!( #(
			match Tuple::trap_asset(what, trap, context) {
				Err((unspent, XcmError::AssetNotFound)) | Err((unspent, XcmError::Unimplemented)) => {
					what = unspent;
					// continue
				},
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::trap_asset",
			?what,
			?trap,
			?context,
			"did not trap asset",
		);
		Err((what, XcmError::AssetNotFound))
	}

	fn claim_trapped_asset(
		what: &Asset,
		trap: &Location,
		context: Option<&XcmContext>,
		meter: &mut WeightMeter,
	) -> Result<AssetsInHolding, XcmError> {
		for_tuples!( #(
			match Tuple::claim_trapped_asset(what, trap, context, meter) {
				Err(XcmError::AssetNotFound) | Err(XcmError::Unimplemented) => (),
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::claim_trapped_asset",
			?what,
			?trap,
			?context,
			"did not claim trapped asset",
		);
		Err(XcmError::AssetNotFound)
	}

	fn mint_asset(what: &Asset, context: &XcmContext) -> Result<AssetsInHolding, XcmError> {
		for_tuples!( #(
			match Tuple::mint_asset(what, context) {
				Err(XcmError::AssetNotFound) | Err(XcmError::Unimplemented) => (),
				r => return r,
			}
		)* );
		tracing::trace!(
			target: "xcm::TransactAsset::mint_asset",
			?what,
			?context,
			"no match. did not mint asset",
		);
		Err(XcmError::AssetNotFound)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use xcm::latest::{AssetId, Junctions::Here};

	pub struct UnimplementedTransactor;
	impl TransactAsset for UnimplementedTransactor {}

	pub struct NotFoundTransactor;
	impl TransactAsset for NotFoundTransactor {
		fn can_check_in(_origin: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
			Err(XcmError::AssetNotFound)
		}

		fn can_check_out(_dest: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
			Err(XcmError::AssetNotFound)
		}

		fn deposit_asset(
			what: AssetsInHolding,
			_who: &Location,
			_context: Option<&XcmContext>,
		) -> Result<(), (AssetsInHolding, XcmError)> {
			Err((what, XcmError::AssetNotFound))
		}

		fn withdraw_asset(
			_what: &Asset,
			_who: &Location,
			_context: Option<&XcmContext>,
		) -> Result<AssetsInHolding, XcmError> {
			Err(XcmError::AssetNotFound)
		}

		fn internal_transfer_asset(
			_what: &Asset,
			_from: &Location,
			_to: &Location,
			_context: &XcmContext,
		) -> Result<Asset, XcmError> {
			Err(XcmError::AssetNotFound)
		}

		fn mint_asset(_: &Asset, _: &XcmContext) -> Result<AssetsInHolding, XcmError> {
			Err(XcmError::AssetNotFound)
		}
	}

	pub struct OverflowTransactor;
	impl TransactAsset for OverflowTransactor {
		fn can_check_in(_origin: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
			Err(XcmError::Overflow)
		}

		fn can_check_out(_dest: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
			Err(XcmError::Overflow)
		}

		fn deposit_asset(
			what: AssetsInHolding,
			_who: &Location,
			_context: Option<&XcmContext>,
		) -> Result<(), (AssetsInHolding, XcmError)> {
			Err((what, XcmError::Overflow))
		}

		fn withdraw_asset(
			_what: &Asset,
			_who: &Location,
			_context: Option<&XcmContext>,
		) -> Result<AssetsInHolding, XcmError> {
			Err(XcmError::Overflow)
		}

		fn internal_transfer_asset(
			_what: &Asset,
			_from: &Location,
			_to: &Location,
			_context: &XcmContext,
		) -> Result<Asset, XcmError> {
			Err(XcmError::Overflow)
		}

		fn mint_asset(_: &Asset, _: &XcmContext) -> Result<AssetsInHolding, XcmError> {
			Err(XcmError::Overflow)
		}
	}

	pub struct SuccessfulTransactor;
	impl TransactAsset for SuccessfulTransactor {
		fn can_check_in(_origin: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
			Ok(())
		}

		fn can_check_out(_dest: &Location, _what: &Asset, _context: &XcmContext) -> XcmResult {
			Ok(())
		}

		fn deposit_asset(
			_what: AssetsInHolding,
			_who: &Location,
			_context: Option<&XcmContext>,
		) -> Result<(), (AssetsInHolding, XcmError)> {
			Ok(())
		}

		fn withdraw_asset(
			what: &Asset,
			_who: &Location,
			_context: Option<&XcmContext>,
		) -> Result<AssetsInHolding, XcmError> {
			Ok(asset_to_holding(what.clone()))
		}

		fn mint_asset(what: &Asset, _context: &XcmContext) -> Result<AssetsInHolding, XcmError> {
			Ok(asset_to_holding(what.clone()))
		}

		fn internal_transfer_asset(
			_what: &Asset,
			_from: &Location,
			_to: &Location,
			_context: &XcmContext,
		) -> Result<Asset, XcmError> {
			Ok(Asset::from((AssetId(Location::here()), 42u128)))
		}
	}

	/// Cannot move its asset without metered weight, so traps it where it is.
	pub struct TrapsInPlaceTransactor;
	impl TransactAsset for TrapsInPlaceTransactor {
		fn deposit_asset(
			what: AssetsInHolding,
			_who: &Location,
			_context: Option<&XcmContext>,
		) -> Result<(), (AssetsInHolding, XcmError)> {
			Err((what, XcmError::FailedToTransactAsset("no metered weight")))
		}

		fn withdraw_asset(
			_what: &Asset,
			_who: &Location,
			_context: Option<&XcmContext>,
		) -> Result<AssetsInHolding, XcmError> {
			Err(XcmError::FailedToTransactAsset("no metered weight"))
		}

		fn trap_asset(
			_what: AssetsInHolding,
			_trap: &Location,
			_context: Option<&XcmContext>,
		) -> Result<(), (AssetsInHolding, XcmError)> {
			Ok(())
		}

		fn claim_trapped_asset(
			what: &Asset,
			_trap: &Location,
			_context: Option<&XcmContext>,
			_meter: &mut WeightMeter,
		) -> Result<AssetsInHolding, XcmError> {
			Ok(asset_to_holding(what.clone()))
		}
	}

	/// Helper to convert a single Asset into AssetsInHolding for tests
	fn asset_to_holding(asset: Asset) -> AssetsInHolding {
		crate::test_helpers::mock_asset_to_holding(asset)
	}

	#[test]
	fn defaults_to_asset_not_found() {
		type MultiTransactor =
			(UnimplementedTransactor, NotFoundTransactor, UnimplementedTransactor);

		let asset: Asset = (Here, 1u128).into();
		let assets_in_holding: AssetsInHolding = asset_to_holding(asset);
		assert_eq!(
			MultiTransactor::deposit_asset(
				assets_in_holding,
				&Here.into(),
				Some(&XcmContext::with_message_id([0; 32])),
			)
			.map_err(|(_, e)| e),
			Err(XcmError::AssetNotFound)
		);
	}

	#[test]
	fn unimplemented_and_not_found_continue_iteration() {
		type MultiTransactor = (UnimplementedTransactor, NotFoundTransactor, SuccessfulTransactor);

		let asset: Asset = (Here, 1u128).into();
		let assets_in_holding: AssetsInHolding = asset_to_holding(asset);
		assert_eq!(
			MultiTransactor::deposit_asset(
				assets_in_holding,
				&Here.into(),
				Some(&XcmContext::with_message_id([0; 32])),
			),
			Ok(())
		);
	}

	#[test]
	fn unexpected_error_stops_iteration() {
		type MultiTransactor = (OverflowTransactor, SuccessfulTransactor);

		let asset: Asset = (Here, 1u128).into();
		let assets_in_holding: AssetsInHolding = asset_to_holding(asset);
		assert_eq!(
			MultiTransactor::deposit_asset(
				assets_in_holding,
				&Here.into(),
				Some(&XcmContext::with_message_id([0; 32])),
			)
			.map_err(|(_, e)| e),
			Err(XcmError::Overflow)
		);
	}

	#[test]
	fn success_stops_iteration() {
		type MultiTransactor = (SuccessfulTransactor, OverflowTransactor);

		let asset: Asset = (Here, 1u128).into();
		let assets_in_holding: AssetsInHolding = asset_to_holding(asset);
		assert_eq!(
			MultiTransactor::deposit_asset(
				assets_in_holding,
				&Here.into(),
				Some(&XcmContext::with_message_id([0; 32])),
			),
			Ok(()),
		);
	}

	#[test]
	fn trapping_and_claiming_default_to_the_account_of_the_trap() {
		let asset: Asset = (Here, 1u128).into();
		let context = XcmContext::with_message_id([0; 32]);

		// Trapping does what a deposit into the trap account does.
		type Failing = (UnimplementedTransactor, OverflowTransactor, SuccessfulTransactor);
		assert_eq!(
			Failing::trap_asset(asset_to_holding(asset.clone()), &Here.into(), Some(&context))
				.map_err(|(_, e)| e),
			Err(XcmError::Overflow)
		);
		let mut meter = WeightMeter::with_limit(Weight::zero());
		assert_eq!(
			Failing::claim_trapped_asset(&asset, &Here.into(), Some(&context), &mut meter)
				.map(|_| ()),
			Err(XcmError::Overflow)
		);

		type Working = (UnimplementedTransactor, NotFoundTransactor, SuccessfulTransactor);
		assert_eq!(
			Working::trap_asset(asset_to_holding(asset.clone()), &Here.into(), Some(&context)),
			Ok(())
		);
		assert_eq!(
			Working::claim_trapped_asset(&asset, &Here.into(), Some(&context), &mut meter)
				.map(|claimed| claimed.assets_iter().collect::<Vec<_>>()),
			Ok(vec![asset])
		);
	}

	#[test]
	fn trapping_and_claiming_can_leave_the_asset_where_it_is() {
		type MultiTransactor = (NotFoundTransactor, TrapsInPlaceTransactor);
		let asset: Asset = (Here, 1u128).into();
		let context = XcmContext::with_message_id([0; 32]);

		// The asset cannot be moved in or out of the account of the trap...
		assert_eq!(
			MultiTransactor::deposit_asset(
				asset_to_holding(asset.clone()),
				&Here.into(),
				Some(&context)
			)
			.map_err(|(_, e)| e),
			Err(XcmError::FailedToTransactAsset("no metered weight"))
		);
		assert_eq!(
			MultiTransactor::withdraw_asset(&asset, &Here.into(), Some(&context)).map(|_| ()),
			Err(XcmError::FailedToTransactAsset("no metered weight"))
		);
		// ...and is trapped and claimed all the same.
		assert_eq!(
			MultiTransactor::trap_asset(
				asset_to_holding(asset.clone()),
				&Here.into(),
				Some(&context)
			),
			Ok(())
		);
		let mut meter = WeightMeter::with_limit(Weight::zero());
		assert_eq!(
			MultiTransactor::claim_trapped_asset(&asset, &Here.into(), Some(&context), &mut meter)
				.map(|claimed| claimed.assets_iter().collect::<Vec<_>>()),
			Ok(vec![asset])
		);
	}
}
