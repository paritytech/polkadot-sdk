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

//! Weight metered while an instruction runs, for work that cannot be weighed up front, such
//! as a contract call made by an asset transactor.
//!
//! The executor gives instructions that move assets a budget. Called code, such as a
//! [`TransactAsset`](crate::traits::TransactAsset), reads it with [`remaining`], stays within
//! it, and reports use with [`consume`]. The budget is capped by
//! [`WeightBounds::metered_weight_reserve`](crate::traits::WeightBounds::metered_weight_reserve)
//! and, for `PayFees` messages, by the fees register. Elsewhere it is zero.

use sp_weights::WeightMeter;
use xcm::latest::Weight;

environmental::environmental!(budget: WeightMeter);

/// Runs `f` with `meter` as the metered weight budget.
pub(crate) fn using<R>(meter: &mut WeightMeter, f: impl FnOnce() -> R) -> R {
	budget::using(meter, f)
}

/// Metered weight the running instruction may still use.
pub fn remaining() -> Weight {
	budget::with(|meter| meter.remaining()).unwrap_or_default()
}

/// Records `weight` as used, at most [`remaining`].
pub fn consume(weight: Weight) {
	budget::with(|meter| {
		let weight = weight.min(meter.remaining());
		meter.consume(weight);
	});
}
