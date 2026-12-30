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

//! Resources types

use super::*;

use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use frame_support::{CloneNoBound, DebugNoBound, EqNoBound, PartialEqNoBound};
use indiv_support::statement_allowance::BoundedStatementAllowance;
use scale_info::TypeInfo;

pub type SignatureOf<T> =
	<<<T as Config>::MemberService as MembershipProver>::Crypto as GenerateVerifiable>::Signature;
pub type ProofOf<T> =
	<<<T as Config>::MemberService as MembershipProver>::Crypto as GenerateVerifiable>::Proof;

/// Notification period and sequence used to identify an allowance claim.
#[derive(
	Encode,
	Decode,
	DecodeWithMemTracking,
	Clone,
	Copy,
	PartialEq,
	Eq,
	Debug,
	TypeInfo,
	MaxEncodedLen,
)]
pub struct NotificationReference {
	/// Period used in the notification context.
	pub period: u32,
	/// Sequence used in the notification context.
	pub seq: u8,
}

/// Notification statement account registration bound to an anonymous alias.
#[derive(
	Encode, Decode, DecodeWithMemTracking, Clone, PartialEq, Eq, Debug, TypeInfo, MaxEncodedLen,
)]
pub struct NotificationRegistration<Account> {
	/// Statement account granted temporary allowance.
	pub account_id: Account,
	/// Notification slot used in the registration context.
	pub reference: NotificationReference,
	/// The allowance granted to `account_id`.
	pub allowance: BoundedStatementAllowance,
}

/// Value stored per anonymous statement store allowance entry.
#[derive(
	Encode,
	Decode,
	DecodeWithMemTracking,
	CloneNoBound,
	PartialEqNoBound,
	EqNoBound,
	DebugNoBound,
	TypeInfo,
	MaxEncodedLen,
)]
#[scale_info(skip_type_params(T))]
pub struct StmtStoreAllowanceEntry<T: Config> {
	/// The statement account granted the allowance.
	pub account_id: T::AccountId,
	/// The slot sequence number within the period.
	pub seq: u32,
	/// Timestamp (seconds since Unix epoch) when this entry was last set.
	/// A replacement needs a later timestamp and signs over this value.
	pub since: u64,
	/// The allowance granted to `account_id`.
	pub allowance: BoundedStatementAllowance,
}

/// The information related to a particular consumer.
#[derive(
	Encode, Decode, DecodeWithMemTracking, Clone, PartialEq, Eq, Debug, TypeInfo, MaxEncodedLen,
)]
pub struct ConsumerInfo {
	/// An opaque key type which will be used in E2E encrypted communication between consumers.
	pub identifier_key: CommunicationIdentifier,
	/// The credibility of a consumer.
	pub credibility: Credibility,
	/// The personhood statement allowance that the pallet granted to the consumer.
	///
	/// A change of credibility revokes this amount, not the current limit, because
	/// `LitePersonStatementLimit` and `PersonStatementLimit` can change in between.
	pub allowance: BoundedStatementAllowance,
}

/// The credibility of a consumer.
#[derive(
	Encode, Decode, DecodeWithMemTracking, Clone, PartialEq, Eq, Debug, TypeInfo, MaxEncodedLen,
)]
pub enum Credibility {
	/// Recognized as a lite person.
	Lite,
	/// Recognized as a full person with an alias. Since personhood can be suspended, in order to
	/// ensure fair access to the resources, we record a timestamp of the last interaction with
	/// this consumer using the person authentication.
	Person { alias: Alias, last_update: u64, demoted: bool },
}

/// Selects which member collection to verify a ring-VRF proof against.
///
/// [`MembershipCollection::People`] uses `PEOPLE_MEMBER_IDENTIFIER`, while
/// [`MembershipCollection::LitePeople`] uses `LITE_PEOPLE_MEMBER_IDENTIFIER`.
#[derive(
	Encode,
	Decode,
	DecodeWithMemTracking,
	Clone,
	Copy,
	PartialEq,
	Eq,
	Debug,
	TypeInfo,
	MaxEncodedLen,
)]
pub enum MembershipCollection {
	/// Proven membership in the people collection.
	People,
	/// Proven membership in the lite-people collection.
	LitePeople,
}

/// Allocation parameters for long-term storage on a remote chain.
#[derive(
	Encode,
	Decode,
	DecodeWithMemTracking,
	Clone,
	Copy,
	PartialEq,
	Eq,
	Debug,
	TypeInfo,
	MaxEncodedLen,
)]
pub struct LongTermStorageAllocation {
	/// Maximum number of transactions allowed.
	pub transactions: u32,
	/// Maximum total bytes allowed.
	pub bytes: u64,
}
