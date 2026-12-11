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

//! The request of a query as stored by the pallet, and its conversion to the wire type served to
//! the oracle nodes.
//!
//! Bounds are constants of this module: they are enforced on admin input only, and raising one
//! is a runtime upgrade with no effect on the nodes, which receive unbounded wire types.

use alloc::vec::Vec;
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use frame_support::{traits::ConstU32, BoundedVec};
use scale_info::TypeInfo;
use sp_price_oracle::market::{Method, Request};

/// The maximum length of a host, in bytes.
pub type MaxHost = ConstU32<128>;
/// The maximum length of a path, in bytes.
pub type MaxPath = ConstU32<256>;
/// The maximum number of query parameters of a request.
pub type MaxQueryParams = ConstU32<16>;
/// The maximum length of a query parameter's name, in bytes.
pub type MaxParamName = ConstU32<32>;
/// The maximum length of a query parameter's value, in bytes.
pub type MaxParamValue = ConstU32<64>;

/// A stored HTTPS request. See [`Request`] for the meaning of the fields.
///
/// It is always sent as a GET without headers and without a body.
#[derive(
	Clone, PartialEq, Eq, Debug, Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo,
)]
pub struct StoredRequest {
	/// The host name, e.g. `api.binance.com`, optionally with a port. No scheme: the node always
	/// uses HTTPS.
	pub host: BoundedVec<u8, MaxHost>,
	/// The path, e.g. `/api/v3/depth`. It starts with `/` and has no `?` or `#`.
	pub path: BoundedVec<u8, MaxPath>,
	/// The query parameters as `(name, value)`, e.g. `("symbol", "DOTUSDT")`. Write them as plain
	/// text: the node encodes them when it builds the URL.
	pub query:
		BoundedVec<(BoundedVec<u8, MaxParamName>, BoundedVec<u8, MaxParamValue>), MaxQueryParams>,
	/// How long the node waits for the response, in milliseconds.
	pub timeout_ms: u32,
	/// The maximum response size the node accepts for this request, in bytes.
	pub max_response_bytes: u32,
	/// If `true`, request will include the `_` query parameter with the time to avoid cache.
	pub skip_cache: bool,
}

impl From<StoredRequest> for Request {
	fn from(r: StoredRequest) -> Self {
		Request {
			method: Method::Get,
			host: r.host.into_inner(),
			path: r.path.into_inner(),
			query: r
				.query
				.into_inner()
				.into_iter()
				.map(|(n, v)| (n.into_inner(), v.into_inner()))
				.collect(),
			headers: Vec::new(),
			body: Vec::new(),
			timeout_ms: r.timeout_ms,
			max_response_bytes: r.max_response_bytes,
			skip_cache: r.skip_cache,
		}
	}
}
