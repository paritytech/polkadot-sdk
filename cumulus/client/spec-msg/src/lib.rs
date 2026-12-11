// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// Cumulus is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Cumulus is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Cumulus. If not, see <https://www.gnu.org/licenses/>.

//! Speculative Messaging node side: the off-chain half that moves payloads between collators.
//!
//! - [`Archive`]: the own chain's sends, served under the root a requester names.
//! - [`run_archiver`]: keeps the archive current through reorgs and retention.
//! - [`fetch_protocol_config`] and [`run_request_handler`]: the fetch protocol, named by
//!   [`protocol_name`].
//! - [`fetch()`]: the requester, which verifies each response before accepting it.
//! - [`run_backfill`]: restores a seeded archive's missing history from its own peers.
//! - [`Receiver`]: fetches under each source's newest included root, keeps what verifies, builds
//!   the messaging inherent within a [`Budget`] and assembles each candidate's lifts.
//! - [`run_receiver`] and [`provider`]: its ties to the chain and collator.

#![warn(missing_docs)]

pub mod archive;
pub mod fetch;
pub mod metrics;
mod pool;
pub mod protocol;
pub mod receiver;
pub mod relay;
pub mod service;
pub mod store;
pub mod worker;

pub use archive::{Archive, ArchiveError, Tip};
pub use fetch::{fetch, NetworkTransport, Outcome, RequestError, Transport};
pub use metrics::Metrics;
pub use protocol::{fetch_protocol_config, protocol_name, run_request_handler};
pub use receiver::{Budget, ChainView, Receiver, SourceWants};
pub use relay::{relay_has_api, NEWEST_INCLUDED_PROVIDES, NEWEST_INCLUDED_PROVIDES_VERSION};
pub use service::{provider, run_receiver};
pub use store::{ArchiveStore, AuxArchiveStore, Batch, MemoryStore};
pub use worker::{run_archiver, run_backfill, SERVING_HORIZON};

/// Log target of this crate.
pub const LOG_TARGET: &str = "spec-msg";

/// The `mmr_lib` node count for `leaf_count` leaves.
fn mmr_size(leaf_count: u64) -> u64 {
	if leaf_count == 0 {
		0
	} else {
		mmr_lib::helper::leaf_index_to_mmr_size(leaf_count - 1)
	}
}

#[cfg(test)]
mod archive_model;
#[cfg(test)]
mod metrics_tests;
#[cfg(test)]
mod network_tests;
#[cfg(test)]
mod receiver_model;
#[cfg(test)]
mod receiver_tests;
#[cfg(test)]
mod tests;
