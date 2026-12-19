// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Individuality.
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

//! Runtime API definition for the game pallet.

#![cfg_attr(not(feature = "std"), no_std)]

use codec::Codec;
use indiv_support::identity::AccountOrPerson;
use sp_runtime::DispatchError;

sp_api::decl_runtime_apis! {
	/// The API to query what a tenure claim grants.
	#[api_version(3)]
	pub trait PalletGameApi<AccountId>
	where
		AccountId: Codec,
	{
		/// Returns the number of credits that `claim_tenure_credits` by `player` grants now for the
		/// current game, or the error that call fails with.
		///
		/// A refused tenure claim pays a fee, so a wallet checks this before it submits one. A
		/// tenure claim included later can still fail, because the state can change in between.
		fn tenure_credits(player: AccountOrPerson<AccountId>) -> Result<u32, DispatchError>;
	}
}
