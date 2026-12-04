// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.
//! Inherent data provider carrying the pooled reports into a block.

use crate::{metrics::Metrics, pool::ReportPool, tick::now_ms, LOG_TARGET};
use sp_api::ProvideRuntimeApi;
use sp_price_oracle::{
	inherents::InherentDataProvider, runtime_api::PriceOracleApi, ReportWindow, SignedPriceReport,
};
use sp_runtime::{traits::Block as BlockT, RuntimeAppPublic};
use std::time::Duration;

/// Constructor of the price oracle inherent data provider.
pub struct PriceOracleInherentDataProvider;

impl PriceOracleInherentDataProvider {
	/// The inherent data provider for the block built on `parent`.
	///
	/// Selects from `pool` the reports whose anchor is at most `max_report_age_ms` old and at
	/// most `future_tolerance_ms` ahead by this node's clock, and not older than the signer's
	/// vote already on chain.
	///
	/// Nothing is selected if the runtime at `parent` does not implement the price oracle API.
	///
	/// The age of every selected report is recorded in `metrics`.
	pub fn create<Block, Client, Id, Signature>(
		client: &Client,
		pool: &ReportPool<Id, Signature>,
		metrics: &Metrics,
		parent: Block::Hash,
	) -> InherentDataProvider<Id, Signature>
	where
		Block: BlockT,
		Client: ProvideRuntimeApi<Block>,
		Client::Api: PriceOracleApi<Block, Id>,
		Id: RuntimeAppPublic<Signature = Signature> + Ord + Clone + codec::Decode,
		Signature: Clone,
	{
		let reports =
			Self::select::<Block, Client, Id, Signature>(client, pool, parent).unwrap_or_default();
		log::debug!(
			target: LOG_TARGET,
			"Providing {} reports for the block on {parent:?}",
			reports.len(),
		);
		// The age by this node's clock. The anchor is the signer's clock, so a report from a
		// signer whose clock is ahead is recorded with age zero.
		let now_ms = now_ms();
		for report in &reports {
			let age_ms = now_ms.saturating_sub(report.report.anchor);
			metrics.on_provided_report(Duration::from_millis(age_ms));
		}
		InherentDataProvider::new(reports)
	}

	fn select<Block, Client, Id, Signature>(
		client: &Client,
		pool: &ReportPool<Id, Signature>,
		parent: Block::Hash,
	) -> Option<Vec<SignedPriceReport<Id, Signature>>>
	where
		Block: BlockT,
		Client: ProvideRuntimeApi<Block>,
		Client::Api: PriceOracleApi<Block, Id>,
		Id: RuntimeAppPublic<Signature = Signature> + Ord + Clone + codec::Decode,
		Signature: Clone,
	{
		let api = client.runtime_api();
		let (settings, on_chain) = match (api.settings(parent), api.latest_anchors(parent)) {
			(Ok(settings), Ok(on_chain)) => (settings, on_chain),
			(Err(e), _) | (_, Err(e)) => {
				log::debug!(
					target: LOG_TARGET,
					"Price oracle API unavailable at {parent:?} ({e}), providing no reports",
				);
				return None;
			},
		};
		let window =
			ReportWindow::at(now_ms(), settings.max_report_age_ms, settings.future_tolerance_ms);
		Some(pool.select(&on_chain, &window))
	}
}
