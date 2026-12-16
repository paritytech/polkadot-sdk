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

//! Splits resubmittable bundles by the author the PVF expects to sign them.

use super::resubmittable_segment::group_into_bundles;
use crate::LOG_TARGET;
use sp_runtime::traits::Header as HeaderT;

/// Resubmittable headers split by the author the PVF expects to sign each bundle.
pub(super) struct Classified<A, H> {
	/// Headers of bundles whose expected signer is the tip's slot author.
	pub tip: Vec<H>,
	/// Headers of bundles for the one prior-set author whose key we hold, paired with it.
	pub handover: Option<(A, Vec<H>)>,
}

/// Splits oldest-first resubmittable `headers` between the tip's slot author and a handover.
///
/// `oldest_author` is the author expected for the oldest header; when it is the tip's, every
/// header stays with the tip and no other bundle is read. With two set changes inside one
/// unincluded segment, a middle bundle can then expect a third author and fail validation.
/// Otherwise `author_at` gives the author expected for the bundle starting at a header.
pub(super) fn find_handover<A: PartialEq, H: HeaderT>(
	headers: Vec<H>,
	oldest_author: Option<A>,
	tip_author: Option<&A>,
	author_at: impl Fn(&H) -> Option<A>,
	is_ours: impl Fn(&A) -> bool,
) -> Classified<A, H> {
	if oldest_author.is_some() && oldest_author.as_ref() == tip_author {
		return Classified { tip: headers, handover: None };
	}
	let bundles = group_into_bundles(headers).into_iter().map(|bundle| {
		let author = bundle.first().and_then(&author_at);
		(author, bundle)
	});
	classify_bundles(bundles, tip_author, is_ours)
}

/// Assigns each resubmittable bundle to the tip's slot author or to at most one prior-set author
/// whose key we hold; other bundles are dropped.
///
/// Each input bundle comes with the author expected at its first header's parent, or `None` when
/// that read failed.
fn classify_bundles<A: PartialEq, H: HeaderT>(
	bundles: impl IntoIterator<Item = (Option<A>, Vec<H>)>,
	tip_author: Option<&A>,
	is_ours: impl Fn(&A) -> bool,
) -> Classified<A, H> {
	let mut tip = Vec::new();
	let mut handover: Option<(A, Vec<H>)> = None;
	for (author, bundle) in bundles {
		let first = bundle.first().map(|header| header.hash());
		let Some(author) = author else {
			tracing::debug!(target: LOG_TARGET, ?first, "Dropping bundle: authority read failed.");
			continue;
		};
		if Some(&author) == tip_author {
			tip.extend(bundle);
		} else if !is_ours(&author) {
			tracing::debug!(
				target: LOG_TARGET,
				?first,
				"Dropping bundle: prior-set slot author's key is not in the keystore.",
			);
		} else {
			match &mut handover {
				None => handover = Some((author, bundle)),
				Some((current, headers)) if *current == author => headers.extend(bundle),
				Some(_) => tracing::debug!(
					target: LOG_TARGET,
					?first,
					"Dropping bundle: a different prior-set author already owns the handover.",
				),
			}
		}
	}
	Classified { tip, handover }
}

#[cfg(test)]
mod tests {
	use super::*;
	use cumulus_primitives_core::BlockBundleInfo;
	use cumulus_test_client::runtime::Block as TestBlock;
	use sp_runtime::traits::Block as BlockT;

	type TestHeader = <TestBlock as BlockT>::Header;

	const TIP: u32 = 1;
	const PRIOR: u32 = 2;
	const FOREIGN: u32 = 3;
	const OTHER_PRIOR: u32 = 4;

	fn header(number: u32, index: u8) -> TestHeader {
		let mut header = TestHeader::new(
			number,
			Default::default(),
			Default::default(),
			Default::default(),
			Default::default(),
		);
		header
			.digest_mut()
			.push(BlockBundleInfo { index, is_last: false }.to_digest_item());
		header
	}

	fn numbers(headers: &[TestHeader]) -> Vec<u32> {
		headers.iter().map(|h| *h.number()).collect()
	}

	/// Resolve each bundle's author from its first header's number, as the parent-state read does.
	fn classify(
		headers: Vec<TestHeader>,
		oldest_author: Option<u32>,
		author_of: impl Fn(u32) -> Option<u32>,
	) -> Classified<u32, TestHeader> {
		find_handover(
			headers,
			oldest_author,
			Some(&TIP),
			|header| author_of(*header.number()),
			|a| *a != FOREIGN,
		)
	}

	#[test]
	fn oldest_author_matching_tip_keeps_all_with_tip() {
		let headers = vec![header(1, 0), header(2, 1), header(3, 0)];
		let out = classify(headers, Some(TIP), |_| panic!("no bundle is read; qed"));
		assert!(out.handover.is_none());
		assert_eq!(numbers(&out.tip), vec![1, 2, 3]);
	}

	#[test]
	fn prior_set_bundle_goes_to_handover() {
		let headers = vec![header(1, 0), header(2, 1), header(3, 2), header(4, 0), header(5, 1)];
		let out =
			classify(headers, Some(PRIOR), |first| Some(if first == 1 { PRIOR } else { TIP }));

		let (author, handover) = out.handover.expect("first bundle is the prior set's; qed");
		assert_eq!(author, PRIOR);
		assert_eq!(numbers(&handover), vec![1, 2, 3]);
		assert_eq!(numbers(&out.tip), vec![4, 5]);
	}

	#[test]
	fn handover_keeps_one_prior_author() {
		let headers = vec![header(1, 0), header(2, 0), header(3, 0), header(4, 0)];
		let out = classify(headers, Some(PRIOR), |first| match first {
			1 | 2 => Some(PRIOR),
			3 => Some(OTHER_PRIOR),
			_ => Some(TIP),
		});

		let (author, handover) = out.handover.expect("bundles 1 and 2 are PRIOR's; qed");
		assert_eq!(author, PRIOR);
		assert_eq!(numbers(&handover), vec![1, 2]);
		assert_eq!(numbers(&out.tip), vec![4]);
	}

	#[test]
	fn unreadable_and_foreign_bundles_are_dropped() {
		let headers = vec![header(1, 0), header(2, 0), header(3, 0)];
		// The oldest author's read failed too, so every bundle is read.
		let out = classify(headers, None, |first| match first {
			1 => None,
			2 => Some(FOREIGN),
			_ => Some(TIP),
		});
		assert!(out.handover.is_none());
		assert_eq!(numbers(&out.tip), vec![3]);
	}
}
