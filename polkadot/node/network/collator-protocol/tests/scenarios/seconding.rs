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

//! Seconding flow.

mod full_seconding {
	use crate::common::{
		builders::{Candidate, ProtocolVersion::V2},
		contract::RepBucket,
		harness::CollatorSut,
		world::{activated_world, WorldExt as _},
	};
	use polkadot_primitives::{CoreIndex, Id as ParaId};

	const PARA: ParaId = ParaId::new(2000);

	#[crate::sim_test]
	fn advertise_fetch_respond_yields_second_candidate<S: CollatorSut>() {
		let mut w = activated_world::<S>(&[(CoreIndex(0), PARA)]);
		let leaf_n = w.leaf_number();
		let candidate = Candidate::builder()
			.para(PARA)
			.relay_parent(w.leaf())
			.relay_parent_number(leaf_n)
			.build();

		let peer = w.declared_peer(PARA, V2);
		w.full_second(&peer, &candidate);

		// Sanity counterpart for `project_collator_experimental_no_invalid_reputation_event`:
		// a *valid* candidate must NOT produce a Reputation::Malicious. Pairs with the Invalid
		// scenario in `fetch_next_on_invalid` to confirm the Malicious emission is gated on
		// invalidity, not on every fetch outcome.
		w.expect_no_rep(&peer, RepBucket::Malicious);
	}
}

mod fragment_chain_seconding {
	use crate::common::{
		builders::{Candidate, ProtocolVersion::V2},
		harness::CollatorSut,
		world::{activated_world, WorldExt as _},
	};
	use polkadot_primitives::{CoreIndex, HeadData, Id as ParaId};

	const PARA_A: ParaId = ParaId::new(2000);

	#[crate::sim_test]
	fn parent_then_child_seconds_in_order<S: CollatorSut>() {
		let mut w = activated_world::<S>(&[(CoreIndex(0), PARA_A)]);
		let leaf_n = w.leaf_number();

		// Parent: parent_head=empty, output=vec![1]. Child: parent_head=vec![1], output=vec![2].
		let parent = Candidate::builder()
			.para(PARA_A)
			.relay_parent(w.leaf())
			.relay_parent_number(leaf_n)
			.parent_head(HeadData(Vec::new()))
			.head_data(HeadData(vec![1]))
			.build();
		let child = Candidate::builder()
			.para(PARA_A)
			.relay_parent(w.leaf())
			.relay_parent_number(leaf_n)
			.parent_head(parent.output_head())
			.head_data(HeadData(vec![2]))
			.build();

		let peer = w.declared_peer(PARA_A, V2);
		w.full_second(&peer, &parent);
		w.full_second(&peer, &child);
	}
}

mod second_multiple_candidates_per_relay_parent {
	use crate::common::{
		builders::{Candidate, ProtocolVersion::V2},
		harness::CollatorSut,
		world::{activated_world, WorldExt as _},
	};
	use polkadot_primitives::{CoreIndex, HeadData, Id as ParaId};
	use std::time::Duration;

	const PARA: ParaId = ParaId::new(2000);

	#[crate::sim_test]
	fn three_chained_candidates_seconded_then_fourth_rejected<S: CollatorSut>() {
		let mut w = activated_world::<S>(&[(CoreIndex(0), PARA)]);
		let leaf = w.leaf();
		let leaf_n = w.leaf_number();

		// Chain of three candidates: parent_head=[i-1] → output_head=[i] for i in 1..=3.
		let chain: Vec<Candidate> = (1..=3u8)
			.map(|i| {
				let parent_head = if i == 1 { HeadData(Vec::new()) } else { HeadData(vec![i - 1]) };
				Candidate::builder()
					.para(PARA)
					.relay_parent(leaf)
					.relay_parent_number(leaf_n)
					.parent_head(parent_head)
					.head_data(HeadData(vec![i]))
					.build()
			})
			.collect();

		let peer = w.declared_peer(PARA, V2);
		for cand in &chain {
			w.full_second(&peer, cand);
		}

		// 4th candidate at the same RP — claim slots are full. No fetch should fire.
		let extra = Candidate::builder()
			.para(PARA)
			.relay_parent(leaf)
			.relay_parent_number(leaf_n)
			.parent_head(HeadData(vec![3]))
			.head_data(HeadData(vec![4]))
			.build();
		w.advertise_with_parent_head(&peer, leaf, extra.hash(), extra.parent_head_hash());
		w.no_fetch_for(&extra, Duration::from_millis(200));
	}
}

mod child_blocked_from_seconding_by_parent {
	use crate::common::{
		builders::{Candidate, ProtocolVersion::V2},
		harness::CollatorSut,
		world::{activated_world, WorldExt as _},
	};
	use polkadot_node_subsystem::messages::CollatorProtocolMessage;
	use polkadot_primitives::{CoreIndex, HeadData, Id as ParaId};
	use std::time::Duration;

	const PARA: ParaId = ParaId::new(2000);

	#[crate::sim_test]
	fn child_advertised_first_blocks_then_unblocks_after_parent_seconds<S: CollatorSut>() {
		let mut w = activated_world::<S>(&[(CoreIndex(0), PARA)]);
		let leaf = w.leaf();

		let parent = w
			.candidate_at(leaf)
			.para(PARA)
			.parent_head(HeadData(Vec::new()))
			.head_data(HeadData(vec![1]))
			.build();
		let child = w
			.candidate_at(leaf)
			.para(PARA)
			.parent_head(HeadData(vec![1]))
			.head_data(HeadData(vec![2]))
			.build();

		let peer = w.declared_peer(PARA, V2);
		w.outputs.insert(child.hash(), child.commitments.clone(), child.pvd.clone());

		// Child first → fetched but seconding held until parent enters fragment chain.
		w.advertise_with_parent_head(&peer, leaf, child.hash(), child.parent_head_hash());
		let child_req = w.fetch_request(&child);
		w.respond_fetch_v2(child_req, child.receipt.clone(), Candidate::empty_pov());

		// Parent flows through full advertise → fetch → second.
		w.full_second(&peer, &parent);

		// Child unblocks.
		w.expect_second(&child);
	}

	/// Upstream's `valid_parent=false` variant: parent A reported Invalid before being
	/// seconded → B never seconded.
	///
	/// In upstream, backing is mocked and the test explicitly chooses whether to dispatch
	/// `send_seconded_statement` or `Invalid`. With **real** backing, validation-stub's "valid"
	/// verdict auto-seconds parent and unblocks child before `Invalid` can fire. To preserve
	/// the upstream invariant, install `CanSecondStub(false)` so backing never auto-seconds.
	#[crate::sim_test]
	fn child_remains_blocked_when_parent_reported_invalid<S: CollatorSut>() {
		use crate::common::{
			chain::CoreSchedule,
			world::{bootstrap_world, collator_world_config, World, WorldExt as _},
		};
		let config =
			collator_world_config().with_schedule(CoreIndex(0), CoreSchedule::always(PARA));
		let mut w: World<S> = bootstrap_world::<S>(config, Some(false));
		w.new_block().activate();
		let leaf = w.leaf();

		let parent = w
			.candidate_at(leaf)
			.para(PARA)
			.parent_head(HeadData(Vec::new()))
			.head_data(HeadData(vec![1]))
			.build();
		let child = w
			.candidate_at(leaf)
			.para(PARA)
			.parent_head(HeadData(vec![1]))
			.head_data(HeadData(vec![2]))
			.build();

		let peer = w.declared_peer(PARA, V2);

		// Both ads. CanSecond stub answers false → both held without backing dispatch.
		w.advertise_with_parent_head(&peer, leaf, child.hash(), child.parent_head_hash());
		w.advertise_with_parent_head(&peer, leaf, parent.hash(), parent.parent_head_hash());

		// Drive Invalid signal for parent (upstream test's `valid_parent=false`).
		w.base
			.sim
			.send(CollatorProtocolMessage::Invalid(leaf, parent.receipt.clone().into()));

		// Parent never seconded → child never seconded.
		w.base.sim.expect_no(
		|e| matches!(
			e,
			crate::common::contract::Effect::SecondCandidate { candidate_hash, .. } if candidate_hash == &child.hash()
		),
		Duration::from_millis(200),
		"SecondCandidate for child after parent reported Invalid (must NOT fire)",
	);
	}
}

mod v1_full_seconding_with_back_notification {
	use crate::common::{
		builders::{Candidate, ProtocolVersion::V1},
		contract::{Effect, WireMsgKind},
		harness::CollatorSut,
		world::{activated_world, WorldExt as _},
	};
	use polkadot_primitives::{CoreIndex, HeadData, Id as ParaId};
	use std::time::Duration;

	const PARA: ParaId = ParaId::new(2000);

	#[crate::sim_test]
	fn v1_advertise_fetch_second_and_collator_notified<S: CollatorSut>() {
		let mut w = activated_world::<S>(&[(CoreIndex(0), PARA)]);
		let leaf = w.leaf();
		let candidate = w
			.candidate_at(leaf)
			.para(PARA)
			.parent_head(HeadData(Vec::new()))
			.head_data(HeadData(vec![1]))
			.build();
		// Register outputs so validation stub returns matching commitments — fragment chain
		// would reject otherwise (validated head_data ≠ descriptor.para_head).
		w.outputs
			.insert(candidate.hash(), candidate.commitments.clone(), candidate.pvd.clone());

		let peer = w.declared_peer(PARA, V1);
		w.base.sim.send(peer.advertise(leaf, None, None));
		let (_, request_id, _) = w.expect_any_fetch();
		w.respond_fetch_v1(request_id, candidate.receipt.clone(), Candidate::empty_pov());
		w.expect_second(&candidate);

		// Let the back-notification flow through statement-distribution-noop and back to
		// collator-protocol.
		w.base.sim.advance(Duration::from_millis(100));

		let _ = w.base.sim.expect(
			|e| {
				matches!(
					e,
					Effect::SendCollation {
						peers,
						kind: WireMsgKind::CollationSeconded { .. },
					} if peers.contains(&peer.peer_id),
				)
			},
			Duration::from_millis(500),
			"Effect::SendCollation CollationSeconded targeting the collator peer",
		);
	}
}

/// A collation whose descriptor names validation code the relay chain does not store can never
/// be backed: the runtime only backs candidates committing to the para's current code, and that
/// code is always stored. Backing must answer the `Second` with `Invalid` — that answer is what
/// makes the collator protocol release the claim-queue position the collation holds. Without it
/// the position stays taken until the scheduling parent leaves the view, so a single such
/// collation per claim starves every honest collator of the para.
mod unknown_validation_code {
	use crate::common::{
		builders::{Candidate, ProtocolVersion::V2},
		chain::CoreSchedule,
		contract::{Effect, ReqKind, RequestId},
		harness::{CollatorSut, Observation},
		world::{bootstrap_world, collator_world_config, World, WorldExt as _},
	};
	use polkadot_primitives::{
		CandidateHash, CoreIndex, Hash, HeadData, Id as ParaId, ValidationCodeHash,
	};
	use sc_network_types::PeerId;
	use std::{collections::HashSet, time::Duration};

	const PARA: ParaId = ParaId::new(2000);
	const OTHER: ParaId = ParaId::new(2001);

	/// Code the chain never stored.
	fn unknown_code() -> ValidationCodeHash {
		ValidationCodeHash::from(Hash::repeat_byte(0xc0))
	}

	fn world<S: CollatorSut>() -> World<S> {
		let config =
			collator_world_config().with_schedule(CoreIndex(0), CoreSchedule::always(PARA));
		bootstrap_world::<S>(config, None)
	}

	/// Every V2 collation fetch recorded since `barrier`, as `(request, peer, candidate)`.
	fn fetches_since<S: CollatorSut>(
		w: &World<S>,
		barrier: usize,
	) -> Vec<(RequestId, PeerId, Option<CandidateHash>)> {
		w.base
			.sim
			.recorder()
			.entries()
			.iter()
			.skip(barrier)
			.filter_map(|o| {
				let Observation::Effect(s) = o;
				match &s.value {
					Effect::SendRequest {
						kind: ReqKind::CollationFetchingV2,
						request_id,
						to,
						candidate_hash,
						..
					} => Some((*request_id, *to, *candidate_hash)),
					_ => None,
				}
			})
			.collect()
	}

	/// Advertise `good` from a fresh honest collator and require it to be fetched and handed to
	/// backing.
	fn honest_collation_is_seconded<S: CollatorSut>(w: &mut World<S>, good: &Candidate) {
		let honest = w.declared_peer(PARA, V2);
		w.outputs.insert(good.hash(), good.commitments.clone(), good.pvd.clone());
		w.advertise_with_parent_head(
			&honest,
			good.relay_parent(),
			good.hash(),
			good.parent_head_hash(),
		);
		let request = w.expect_fetch_to(honest.peer_id);
		w.respond_fetch_v2(request, good.receipt.clone(), Candidate::empty_pov());
		w.expect_second(good);
	}

	/// `PARA` has a single claim at the leaf. The attacker's unknown-code collation takes it;
	/// the honest collation advertised afterwards must still get it.
	#[crate::sim_test]
	fn unknown_code_collation_releases_its_claim<S: CollatorSut>() {
		let mut w = world::<S>();
		w.new_block().with_claim_queue_at(CoreIndex(0), [PARA, OTHER, OTHER]).activate();
		let leaf = w.leaf();

		let bad = w
			.candidate_at(leaf)
			.para(PARA)
			.head_data(HeadData(vec![0xba]))
			.validation_code_hash(unknown_code())
			.build();
		let attacker = w.declared_peer(PARA, V2);
		w.advertise_with_parent_head(&attacker, leaf, bad.hash(), bad.parent_head_hash());
		let request = w.fetch_request(&bad);
		w.respond_fetch_v2(request, bad.receipt.clone(), Candidate::empty_pov());
		w.expect_second(&bad);

		let good = w.candidate_at(leaf).para(PARA).head_data(HeadData(vec![1])).build();
		honest_collation_is_seconded(&mut w, &good);
	}

	/// Every claim at the leaf belongs to `PARA` and the attacker advertises one unknown-code
	/// collation per claim, all of which the validator fetches: the attacker holds every claim
	/// of the para. Each must be answered and released, so the honest collation advertised
	/// afterwards is still seconded.
	#[crate::sim_test]
	fn unknown_code_collations_cannot_hold_every_claim<S: CollatorSut>() {
		let mut w = world::<S>();
		w.new_block().with_claim_queue_at(CoreIndex(0), [PARA, PARA, PARA]).activate();
		let leaf = w.leaf();

		let bad: Vec<Candidate> = (0..3u8)
			.map(|i| {
				w.candidate_at(leaf)
					.para(PARA)
					.head_data(HeadData(vec![0xba, i]))
					.validation_code_hash(unknown_code())
					.build()
			})
			.collect();
		let attacker = w.declared_peer(PARA, V2);
		let barrier = w.recorder_barrier();
		for c in &bad {
			w.advertise_with_parent_head(&attacker, leaf, c.hash(), c.parent_head_hash());
		}

		// Serve every fetch until the validator stops fetching from the attacker.
		let mut served = HashSet::new();
		loop {
			w.base.sim.advance(Duration::from_millis(500));
			let new: Vec<_> = fetches_since(&w, barrier)
				.into_iter()
				.filter(|(request, ..)| !served.contains(request))
				.collect();
			if new.is_empty() {
				break;
			}
			for (request, to, candidate_hash) in new {
				assert_eq!(to, attacker.peer_id, "only the attacker advertised");
				let c = bad
					.iter()
					.find(|c| Some(c.hash()) == candidate_hash)
					.expect("the validator fetches advertised candidates only");
				served.insert(request);
				w.respond_fetch_v2(request, c.receipt.clone(), Candidate::empty_pov());
			}
		}
		assert_eq!(served.len(), bad.len(), "the attacker got every claim");

		let good = w.candidate_at(leaf).para(PARA).head_data(HeadData(vec![1])).build();
		honest_collation_is_seconded(&mut w, &good);
	}
}
