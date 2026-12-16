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

//! Proof-of-Personhood system: Game Pallet
//!
//! This pallet provides a mechanism for organizing repeated "games" in which players verify each
//! other’s personhood. A typical flow for each game looks like this:
//!
//! 1. **Scheduling**: A privileged origin calls `schedule_games` with settings for multiple games,
//!    including their `game_play_time`.
//!
//! 2. **New Game**: if the previous game has finished result processing and there is a game
//!    scheduled then the `start_game` step starts the new game in the registration phase. The new
//!    game is stored in [`Game`].
//!
//! 3. **Registration**: Players call [`Pallet::sign_up_with_account_lite_invite`],
//!    [`Pallet::sign_up_with_account`] or [`Pallet::sign_up_with_alias`] to be part of the game. A
//!    player who fails to register before the deadline is considered absent. A registered player
//!    calls [`Pallet::unregister`] to leave the game before the deadline, see
//!    [Unregistering](#unregistering).
//!
//! 4. **Shuffle**:
//!    - After registration ends, the `end_registration` step moves the game to the shuffle phase.
//!    - Then `advance_shuffle` steps operate the shuffle until all players have been shuffled.
//!    - Once the shuffling is complete, the pallet transitions to [`GameState::Reporting`].
//!
//! 5. **Reporting**:
//!    - Until `report_ends`, each player can call `report` to submit their observations about the
//!      group members they played with across all rounds. Each observation is a [`Report`] (either
//!      `Person` or `NotPerson`).
//!    - A player who fails to report will be considered absent in this game.
//!
//! 6. **Result Processing**:
//!    - After `report_ends`, the `end_reporting` step moves the game to the phase
//!      [`GameState::PlayerProcess`].
//!    - Then `process_players` steps process all the results and update players final attendance
//!      status based on the aggregate of received reports. If a player is considered a person
//!      (i.e., sufficiently many `Person` reports vs. `NotPerson`), they are marked as “attended”
//!      in [`indiv_pallet_score`]. Otherwise, they are marked absent.
//!    - At the end of processing, the game concludes and is removed from storage.
//!
//! # Game steps
//!
//! The steps above and the cancellation of a game (`advance_cancelling`) are authorized calls.
//! This pallet's offchain worker submits the next step whenever it can make progress. A step is
//! accepted from a local or in-block source only, so it cannot be submitted externally. The
//! `authorize` check accepts a step only when [`Pallet::next_step`] says it is due for the named
//! game. No step runs early or out of order. A one-shot step cannot run
//! twice. The calls take no input that shapes the work. Every step carries a `discriminator` and
//! the block the worker runs on. Retries therefore hash differently. The transaction tag is the
//! step and the game index. The pool therefore holds one transaction per step at a time. A step
//! that iterates over players declares the offchain worker budget as its weight. That budget is
//! half of `Normal.max_extrinsic`. The step runs as many items as fit and refunds the rest.
//!
//! A step applies in a block after the one in which it became due, and how many blocks later
//! depends on block production, on whether the block author runs the offchain worker and on
//! pool pressure. Phase deadlines are
//! compared against the block timestamp, which advances in jumps. The `shuffle` and
//! `player_process` phases and the gap between consecutive games must therefore leave room for
//! every step the phase needs, and that count grows with the player count.
//! [`Config::MinStepPhaseDuration`] rejects only a phase that can never complete. A shuffle that
//! misses its deadline cancels the game with [`CancelReason::ShuffleDeadlineMissed`] and an error
//! log. A player process that runs past the next game's registration start drops that schedule
//! with [`Error::OutdatedGameSetup`].
//!
//! # player index, groups, rounds and report.
//!
//! After the shuffle phase, each player obtained a unique index for each round. This index is used
//! to determine the group the player will be in for each round.
//! Given the maximum group size and the player count in the game info. The number of group is
//! calculated as `number_of_group = ⌈player_count/max_group_size⌉` (`⌈a/b⌉` is div_ceil).
//! The group number for a player is calculated as `group_index = player_index % number_of_group`,
//! the members of a group is calculated as:
//! ```math
//! given: f(i) = group_index + i x number_of_group
//! { f(i) ∣ i ∈ {0,1,…,max_group_size−1} and f(i) < number_of_player }
//! or equivalently:
//! {group_index+i⋅number_of_group∣i∈{0,1,…,max_group_size−1}}∩{0,1,…,number_of_player−1}
//! ```
//! After participating in the game in the given group in each round, the player will report on
//! other players in the group. The report is a list of round reports, one for each round. Each
//! round report is a list of reports for all other players in the group, ordered by player index.
//!
//! A game is cancelled unless every group holds at least `max_group_size - 1` players. A minimum
//! of `max_group_size` would cancel every game whose player count is not a multiple of
//! `max_group_size`, while one player fewer accepts most counts. Attendance needs a strict
//! majority of the co-players' `Person` vote weight, so a small group is easier to collude in and
//! a lone player passes unvoted, hence a [`Config::MinGroupSize`] of at least 2. A testnet skips
//! the bound.
//!
//! Players have different vote weights and are differently distributed depending on whether they
//! are recognized as a unique individual in pallet-score. Throughout this pallet, we use
//! "recognized players"/"people" for players that are recognized as unique individuals in
//! pallet-score, and "not-recognized players"/"candidates" for players that are not currently
//! recognized as unique individuals in pallet-score.
//! During the shuffle phase, the recognized players are assigned the first player indices, and the
//! not-recognized players are assigned the last player indices. Given the calculation of groups,
//! this ensures that recognized players are evenly distributed across groups.
//! Additionally, the vote weight of recognized players is [`Config::PeopleVoteWeight`] and the vote
//! weight of not-recognized players is [`Config::CandidateVoteWeight`].
//!
//! Note that this status is different from the player's participant info field: `recognition` in
//! pallet-score, which is the recognition status in the `People` registry. The player is considered
//! recognized in pallet-score when the field `reached_personhood` is true.
//!
//! # Attendance
//!
//! A participant is considered attending if:
//! * they signed up for the game
//! * they sent a report
//! * strictly more than half of the voter reported them as a person, or the total number of report
//!   is 0.
//!
//! Otherwise the participant is considered absent.
//!
//! # Credibility and archival
//!
//! A new player signs up for a game by proving an initial credibility, which is lite or full
//! personhood. A person recognized by another DIM signs up with their alias, as an alias-based
//! player. A lite person signs up an account of their own with a lite invite, as an account-based
//! player. A player in [`Players`] is an active player.
//!
//! For account-based players: if after a game the player's score reach 0 then they are archived
//! and their credibility is lost. A lite invite signs them up again.
//! After [`Config::NonPlayingKickoutTime`] blocks, the archived account-based players can be kicked
//! out and completely removed from indiv-pallet-game and indiv-pallet-score. If they come back,
//! they are considered new players.
//!
//! For alias-based players: if absent for one game, then they are archived, they can always sign-up
//! again. Their credibility being given by their alias.
//! Archived alias-based players are never kicked out.
//!
//! # Lite invite process
//!
//! A lite invite is the invitation of a lite person to an account of their own:
//!
//! 1. The lite person binds the account they want to play with to their alias in
//!    [`indiv_pallet_score::Pallet::score_context`], in indiv-pallet-people-lite.
//! 2. That account signs up with [`Pallet::sign_up_with_account_lite_invite`].
//! 3. The account signs up for later games with [`Pallet::sign_up_with_account`] until it is
//!    archived.
//!
//! # Airdrop entry of a newly recognized player
//!
//! A player that is not recognized enters the airdrop draw with [`AirdropVrfs::Account`].
//! A player enters it with either variant from its `register` call in indiv-pallet-score until
//! the game next sets its attendance, and with [`AirdropVrfs::Alias`] in the games after that.
//! The reason is that `register` only queues the member key for a ring, so the player cannot build
//! the ring proof of the alias variant right after it.
//!
//! # Unregistering
//!
//! A registered player leaves the current game with [`Pallet::unregister`] while the game accepts
//! sign-ups. The shuffle gives every registered player an index in every round, and the groups
//! follow from the indices and the player count. To remove a player after the shuffle starts would
//! invalidate that computation, so the call closes when the sign-ups close.
//!
//! To unregister is final for that game. The player stays a player and the game counts them as
//! absent. Their airdrop entries stay in the draws, so they can neither sign up again nor
//! `offboard` until the game ends. The player keeps their tenure claim, see
//! [Tenure claim](#tenure-claim).
//!
//! # Statement store usage
//!
//! All players in the game are given some statement store usage allowance. The player's allowance
//! is cleared and their statements removed when archived or offboarded.
//!
//! Every live player holds [`PlayerStatementLimitsRecord::granted`]. The statement store sums the
//! grants of all pallets per account, so a revocation uses the granted amount, not the current
//! `PlayerStatementLimit`. The player processing of the next game moves every live player to a
//! changed `PlayerStatementLimit`. Until then, new players get the previous limit.
//! The pallet accepts no sign-up, offboard, statement account change or game cancellation
//! during player processing, so one record covers every live player.
//!
//! A `PlayerStatementLimit` with a zero dimension grants zero. The statement store deletes such
//! an allowance, so a later revocation of the other dimension would reduce the restored limit.
//!
//! # NFT claim credits
//!
//! A player earns one credit per successful report of one player on another, in one round of one
//! game. A credit is not an NFT: it is the entitlement to mint one, and the minting happens on
//! Asset Hub.
//!
//! This pallet only triggers the awards, through [`Config::NftClaimCredits`]. Everything a credit
//! becomes afterwards belongs to `indiv-pallet-nft-credits`, which holds the awards, commits them
//! to one Merkle root per block, delivers those roots to the minting chain and serves the
//! inclusion proofs a claimant needs. Its module documentation covers the whole path.
//!
//! # Tenure claim
//!
//! A player that signed up for a game claims tenure credits before the game begins.
//! [`Pallet::claim_tenure_credits`] opens at the game's `tenure_claim_opens` time and closes when
//! the game starts.
//!
//! The number of credits depends on the player's tenure: the number of games they attended while
//! recognised as a person by indiv-pallet-score, which counts these games. A game attended while
//! suspended or recognised by another DIM does not count. A suspended player keeps the games they
//! attended before the suspension.
//!
//! A player earns one credit for each of the [`TenureThresholds`] their tenure reaches. With
//! the thresholds `[0, 1, 5]`, a player that never attended a game while recognised earns one
//! credit, a person with 3 games earns two and a person with 5 or more earns three. A
//! threshold of zero thus gives every player a credit. A player claims once per game.
//!
//! A player that unregisters keeps their tenure claim. The game pays it as for a player that does
//! not attend.
//!
//! ## Payout
//!
//! A paid credit is awarded through [`Config::NftClaimCredits`] and becomes mintable once it
//! reaches the NFT claims chain. [`TenureClaims`] records a player's credits. When they are paid
//! depends on the player's recognition in indiv-pallet-score:
//!
//! - A person is unique, whether recognised by indiv-pallet-score or by another DIM. A person
//!   receives the credits when they claim as far as the credit buffers have room, and the rest
//!   after the game.
//! - One party can control any number of accounts that are not persons. Such an account receives
//!   the credits after the game if it attends.
//! - A suspended person receives the credits after the game if they attend, as an account that is
//!   not a person does.
//!
//! "After the game" is the attendance backfill, which runs once attendance is final. It reads the
//! recognition again. A candidate that becomes a person after claiming is paid without
//! attending. A person suspended after claiming keeps the credits awarded when they claimed and
//! receives the rest only if they attend. A cancelled game pays no further tenure credits.
//!
//! # Calls
//!
//! Player calls:
//!
//! - `sign_up_with_account`: sign up an active account-based player for the game.
//! - `sign_up_with_alias`: sign up for the game using an alias.
//! - `sign_up_with_account_lite_invite`: sign up a new or archived account for the game with a lite
//!   invite.
//! - `report`: Each participant’s self-contained reporting of whether their peers are persons.
//! - `claim_tenure_credits`: claim one credit per tenure threshold reached, before the game begins.
//! - `unregister`: leave the current game while it accepts sign-ups.
//! - `offboard`: Offboard from the game.
//!
//! Manager origin calls: (configured origin [`Config::ManagerOrigin`])
//!
//! - `schedule_games`: schedule future games.
//! - `set_tenure_thresholds`: set the tenures at which a tenure claim earns one more credit.
//!
//! Other calls:
//!
//! - `kickout`: Kick out a player that is not playing. Persons are not kickable.
//!
//! # Code debt
//!
//! An "alias" in this pallet often refers implicitly to the alias of a person, not the alias of a
//! lite person (for unfortunate historical reasons).
//!
//! [`migration::v3`] releases the play deposits of storage version 2. Once it has run, remove it
//! with [`HoldReason`], `WeightInfo::migrate_v3_*`, the `V2PlayDeposit*` items of
//! `BenchmarkHelper` and the mock `deposit` pallet.

#![cfg_attr(not(feature = "std"), no_std)]
#![recursion_limit = "128"]

extern crate alloc;

// The mock runtime in `mock_runtime.rs` is shared with `indiv-pallet-nft-credits`, which includes
// the same file, so it names this pallet's items by the path that crate sees them under.
#[cfg(test)]
extern crate self as indiv_pallet_game;

#[cfg(feature = "runtime-benchmarks")]
pub mod benchmarking;
pub mod migration;
#[cfg(test)]
mod mock;
pub mod player_statement_limit;
pub mod runtime_api;
mod tenure_claim;
#[cfg(test)]
mod tests;
mod types;
pub mod weights;

#[cfg(feature = "runtime-benchmarks")]
pub use benchmarking::BenchmarkHelper;
pub use pallet::*;
use player_statement_limit::PlayerStatementLimitManager;
pub use types::*;
pub use weights::WeightInfo;

use alloc::{vec, vec::Vec};
use core::time::Duration;
use frame_support::{
	dispatch::{DispatchErrorWithPostInfo, PostDispatchInfo},
	sp_runtime::Saturating,
	traits::{Defensive, EnsureOriginWithArg, GetCallName, IsSubType, UnixTime},
	weights::WeightMeter,
};
use frame_system::offchain::CreateAuthorizedTransaction;
use indiv_pallet_airdrop::types::{
	Airdrop, EventId as AirdropEventId, EventInfo as AirdropEventInfo,
	ProductName as AirdropProductName, RegistrationEntry as AirdropRegistrationEntry,
};
use indiv_pallet_score::{AccountOrPerson, Recognition};
use indiv_support::{
	credit_trees::AwardCredits,
	offchain::{submit_authorized, TX_LONGEVITY},
	traits::{Alias, CommunicationIdentifier, Context},
	tx_priority,
	weight_budget::OcwWeightBudget,
};
use sp_runtime::traits::{IdentifyAccount, Verify, Zero};
use sp_statement_store::{runtime_api::statement_store, StatementAllowance};

/// An upper bound on a number of operation
pub const OP_UPPER_BOUND: u32 = 100_000;

/// The entries that one chunk clears from each per-game index <-> player map in
/// `player_process_step2`. `WeightInfo::player_process_step2_inner_loop` is the weight of one
/// chunk.
pub const PLAYER_PROCESS_STEP2_CHUNK: u32 = 100;

/// The entries that one chunk clears from each shuffle map in `process_cancelling`.
/// `WeightInfo::process_cancelling_step_shuffle` is the weight of one chunk.
const CANCELLING_SHUFFLE_CHUNK: u32 = 100;

#[frame_support::pallet]
pub mod pallet {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;

	/// `EventInfo` for the airdrop API.
	pub type AirdropEventInfoOf<T> =
		AirdropEventInfo<<T as Config>::AirdropAssetId, <T as Config>::AirdropAssetBalance>;

	/// Type alias to access the type `Proof` in the trait `Airdrop` in the runtime.
	pub type AirdropProofOf<T> = <<T as Config>::Airdrop as Airdrop<
		<T as frame_system::Config>::AccountId,
		<T as Config>::AirdropAssetId,
		<T as Config>::AirdropAssetBalance,
	>>::Proof;

	/// The tenures at which a player earns one more tenure credit per game.
	pub type TenureThresholdsOf<T> = BoundedVec<GamesAttended, <T as Config>::MaxTenureThresholds>;

	pub(crate) const LOG_TARGET: &str = "runtime::indiv-pallet-game";

	/// The name of the product owning the game's airdrop contexts, without the network suffix.
	///
	/// `dim2.<tld>` is the game's product identity reserved in [truAPI
	/// RFC-0022](https://github.com/paritytech/trinity-user-agents/blob/63a450d025462f113311a26408dc53627d1a268d/docs/rfcs/0022-account-derivations.md).
	pub const PRODUCT_NAME: &[u8] = b"dim2";

	/// The current storage version.
	const STORAGE_VERSION: StorageVersion = StorageVersion::new(3);

	#[pallet::pallet]
	#[pallet::storage_version(STORAGE_VERSION)]
	pub struct Pallet<T>(_);

	#[pallet::config]
	pub trait Config:
		frame_system::Config<
			RuntimeCall: IsSubType<Call<Self>> + IsSubType<indiv_pallet_score::Call<Self>>,
			AccountId: From<sp_statement_store::AccountId> + Into<sp_statement_store::AccountId>,
			RuntimeEvent: TryInto<Event<Self>>,
		> + indiv_pallet_score::Config
		+ CreateAuthorizedTransaction<Call<Self>>
	{
		#[cfg(feature = "testnet")]
		const TESTNET: bool = false;

		/// Weight information for extrinsics in this pallet.
		type WeightInfo: WeightInfo;

		/// The provider for getting unix time.
		type UnixTime: UnixTime;

		/// The maximum number of rounds in a game.
		///
		/// Note: the actual number of rounds is configured per game.
		#[pallet::constant]
		type MaxRounds: Get<u32>;

		/// The maximum number of players in a group.
		///
		/// Note: the actual number of players in a group is configured per game.
		#[pallet::constant]
		type MaxGroupSize: Get<u32>;

		/// The lower bound on a game's minimum group size, which is `max_group_size - 1`.
		///
		/// Must be at least 2, or 1 when `TESTNET` is set, because a testnet does not enforce the
		/// minimum group size. A game's `max_group_size` must exceed this value.
		#[pallet::constant]
		type MinGroupSize: Get<u32>;

		/// The origin that can schedule and remove the game.
		type ManagerOrigin: EnsureOrigin<Self::RuntimeOrigin>;

		/// Origin certifying a lite person by an alias in a context, and yielding that alias.
		///
		/// [`Pallet::sign_up_with_account_lite_invite`] uses it with the context
		/// [`indiv_pallet_score::Pallet::score_context`]. The alias identifies the lite person
		/// without linking to their account.
		type EnsureLiteAlias: EnsureOriginWithArg<Self::RuntimeOrigin, Context, Success = Alias>;

		/// The time after which a player that is not playing can be kicked out.
		///
		/// This is only for account players, not persons.
		#[pallet::constant]
		type NonPlayingKickoutTime: Get<BlockNumberFor<Self>>;

		/// The default durations of each game phase, in seconds. When
		/// `StoredPhaseDurations` is `Some`, those values take precedence
		/// over this default; the override is set at runtime via
		/// [`Pallet::set_game_phases`].
		#[pallet::constant]
		type DefaultPhaseDurations: Get<PhaseDurationValues>;

		/// The minimum accepted duration of phases `shuffle` and `player_process`, in seconds.
		///
		/// A phase shorter than this cannot complete, because its steps land in blocks after
		/// they become due (see the module doc).
		#[pallet::constant]
		type MinStepPhaseDuration: Get<u32>;

		/// The Maximum number of game schedules the pallet can store.
		#[pallet::constant]
		type MaxGameSchedules: Get<u32>;

		/// The maximum number of past games for which player attendance is stored. Any attendance
		/// entries older than this will be imminently purged from storage.
		#[pallet::constant]
		type MaxAttendanceHistoryDepth: Get<u32>;

		/// The pallet that owns the NFT claim credits a game awards.
		///
		/// Playing is what earns a credit, so the game triggers the awards, but nothing about a
		/// credit afterwards is the game's: `indiv-pallet-nft-credits` holds them, commits them to
		/// per-block Merkle roots and delivers those to the chain that mints against them. A
		/// runtime that plays games without minting anything sets this to `()`.
		type NftClaimCredits: AwardCredits<Self::AccountId>;

		/// The maximum number of [`TenureThresholds`], which is the most tenure credits a player
		/// earns in one game.
		///
		/// Each threshold takes a credit slot after the report slots in
		/// [`Config::NftClaimCredits`], which bounds the sum.
		#[pallet::constant]
		type MaxTenureThresholds: Get<u32>;

		/// The [`TenureThresholds`] until [`Pallet::set_tenure_thresholds`] sets them.
		///
		/// The thresholds must be in strictly ascending order, which the `integrity_test` asserts.
		type DefaultTenureThresholds: Get<TenureThresholdsOf<Self>>;

		/// The limit for the statement store usage for each player.
		type PlayerStatementLimit: Get<StatementAllowance>;

		/// Signature for accounts.
		type AccountSignature: Verify<Signer: IdentifyAccount<AccountId = Self::AccountId>>
			+ Parameter
			+ Send
			+ Sync;

		/// The weight for the vote of recognized people.
		type PeopleVoteWeight: Get<u8>;

		/// The weight for the vote of candidates not yet recognized.
		type CandidateVoteWeight: Get<u8>;

		/// Asset id used by [`Self::Airdrop`].
		type AirdropAssetId: Parameter + MaxEncodedLen + Default;

		/// Asset balance used by [`Self::Airdrop`].
		type AirdropAssetBalance: Parameter + MaxEncodedLen + Copy + Default + From<u32>;

		/// Utility to airdrop players that become or stay recognized after each game.
		type Airdrop: Airdrop<
			Self::AccountId,
			Self::AirdropAssetId,
			Self::AirdropAssetBalance,
			EventInfo = AirdropEventInfoOf<Self>,
			Proof: Parameter + codec::DecodeWithMemTracking,
		>;

		/// Account that funds the per-game airdrop prize allocation
		/// (`max_winners × asset_amount` is transferred per scheduled game).
		#[pallet::constant]
		type AirdropSource: Get<Self::AccountId>;

		#[cfg(feature = "runtime-benchmarks")]
		type BenchmarkHelper: BenchmarkHelper<
			Self::AccountSignature,
			Self::AccountId,
			Self::AirdropAssetId,
		>;
	}

	#[pallet::extra_constants]
	impl<T: Config> Pallet<T> {
		/// The base message of the proof of ownership of an account by an alias.
		///
		/// The full message is this base concatenated to the alias and then hashed with
		/// `blake2_256` (blake2 with 256 bit output).
		pub fn proof_of_ownership_msg_base() -> [u8; 32] {
			*b"pop:game:stmt_account_for_alias:"
		}

		/// Maximum number of full early-attendance enactments a single `report` call can
		/// trigger: every unique co-player across all rounds, plus the reporter.
		///
		/// Used as the pre-dispatch overcharge bound on `report`.
		pub fn max_enactments() -> u32 {
			Self::max_attestations(T::MaxRounds::get(), T::MaxGroupSize::get()).saturating_add(1)
		}

		/// [`Self::max_attestations`] over any game the runtime allows: the most votes a single
		/// player can receive, and equally the most co-players they can report on.
		pub(crate) fn max_received_votes() -> u32 {
			Self::max_attestations(T::MaxRounds::get(), T::MaxGroupSize::get())
		}

		/// The base string for the airdrop event id derivation. The actual event id is this base
		/// concatenated with the airdrop index and the game index BE encoded (see
		/// [`Pallet::airdrop_event_id`]).
		pub fn airdrop_event_id_base() -> [u8; 27] {
			*b"pop:game:airdrop:          "
		}

		/// [`PRODUCT_NAME`] as stored with every airdrop event the game schedules.
		pub fn product_name() -> AirdropProductName {
			AirdropProductName::truncate_from(PRODUCT_NAME.to_vec())
		}

		/// The game's signing context on this network. An account signs this context followed
		/// by the message when it signs a message that is not a transaction; see
		/// [`Pallet::account_signing_payload`].
		#[pallet::constant_name(SigningContext)]
		pub fn signing_context() -> Context {
			indiv_support::context::signing_context(
				PRODUCT_NAME,
				&<T as indiv_pallet_score::Config>::Suffix::get(),
			)
		}
	}

	/// Phase-duration override set by [`Config::ManagerOrigin`] via
	/// `set_game_phases`. `None` means the chain falls back to
	/// `T::DefaultPhaseDurations`.
	#[pallet::storage]
	pub(crate) type StoredPhaseDurations<T: Config> = StorageValue<_, PhaseDurationValues>;

	/// All the player with zero score but still onboarded in indiv_pallet_score.
	#[pallet::storage]
	pub type ArchivedPlayers<T: Config> = StorageMap<
		_,
		Blake2_128Concat,
		AccountOrPerson<T::AccountId>,
		ArchivedPlayer<BlockNumberFor<T>>,
	>;

	/// All the player in the game.
	///
	/// Account-based player accounts in this storage and statement accounts in
	/// [`StmtAccountToAlias`] must not overlap.
	#[pallet::storage]
	pub type Players<T: Config> =
		StorageMap<_, Blake2_128Concat, AccountOrPerson<T::AccountId>, Player>;

	/// The current game index.
	#[pallet::storage]
	pub type GameIndex<T: Config> = StorageValue<_, GameIdx, ValueQuery>;

	/// The information for the next game or ongoing game.
	#[pallet::storage]
	pub type Game<T: Config> = StorageValue<_, GameInfo<T::AccountId>>;

	/// The mapping from past games, identified by their game index, to the start timestamp, in
	/// seconds since the UNIX epoch.
	#[pallet::storage]
	pub(crate) type GameHistory<T: Config> = StorageMap<_, Twox64Concat, GameIdx, u32>;

	/// Entries of previously attended games of each player. Retained on `offboard`
	/// and `kickout`. Bounded by `MaxAttendanceHistoryDepth` per player.
	#[pallet::storage]
	pub(crate) type PlayerAttendanceHistory<T: Config> = StorageMap<
		_,
		Blake2_128Concat,
		AccountOrPerson<T::AccountId>,
		BoundedVec<GameIdx, T::MaxAttendanceHistoryDepth>,
		ValueQuery,
	>;

	/// Count of confirmed attendees per game index. Incremented by
	/// [`Pallet::note_attendance`] for every attendance entry, regardless of
	/// whether the player is recorded as `AccountOrPerson::Person` or
	/// `AccountOrPerson::Account`. Exposed for off-chain consumers.
	#[pallet::storage]
	pub type GameParticipantCount<T: Config> =
		StorageMap<_, Twox64Concat, GameIdx, u32, ValueQuery>;

	/// The mapping from round index and player index to player.
	#[pallet::storage]
	pub type IndexToPlayer<T: Config> =
		StorageMap<_, Twox64Concat, (RoundIndex, PlayerIndex), AccountOrPerson<T::AccountId>>;

	/// The mapping from player to their indices in each round.
	#[pallet::storage]
	pub type PlayerToIndex<T: Config> = StorageMap<
		_,
		Blake2_128Concat,
		AccountOrPerson<T::AccountId>,
		BoundedVec<PlayerIndex, T::MaxRounds>,
	>;

	/// Storage used to compute the shuffle order of recognized people.
	#[pallet::storage]
	pub(crate) type ShuffleRecognized<T: Config> = StorageDoubleMap<
		_,
		Twox64Concat,
		RoundIndex,
		Identity,
		ShufflePositionKey,
		AccountOrPerson<T::AccountId>,
	>;

	/// Storage used to compute the shuffle order of not recognized people, i.e. candidates.
	#[pallet::storage]
	pub(crate) type ShuffleNotRecognized<T: Config> = StorageDoubleMap<
		_,
		Twox64Concat,
		RoundIndex,
		Identity,
		ShufflePositionKey,
		AccountOrPerson<T::AccountId>,
	>;

	#[pallet::storage]
	pub type GameSchedules<T: Config> =
		StorageValue<_, BoundedVec<GameScheduleOf<T>, T::MaxGameSchedules>, ValueQuery>;

	/// The account each lite person designated to play with, keyed by the lite person's alias in
	/// [`indiv_pallet_score::Pallet::score_context`].
	#[pallet::storage]
	pub type LiteInvites<T: Config> = StorageMap<_, Blake2_128Concat, Alias, T::AccountId>;

	/// Mapping from alias to the account id to use for interacting with the statement store.
	///
	/// Account-based player simply use their account and are not part of this mapping.
	/// Reverse mapping is available in storage [`StmtAccountToAlias`].
	///
	/// This is removed when the alias-based player gets archived.
	/// This is updated when the alias-based player signs up with another statement account.
	#[pallet::storage]
	pub(crate) type AliasToStmtAccount<T: Config> =
		StorageMap<_, Blake2_128Concat, Alias, T::AccountId>;

	/// Mapping from the account id to use for interacting with statement store to the alias.
	///
	/// Account-based player simply use their account and are not part of this mapping.
	/// Reverse mapping is available in storage [`AliasToStmtAccount`].
	/// This is removed when the alias-based player gets archived.
	/// This is updated when the alias-based player signs up with another statement account.
	///
	/// Statement accounts in this storage and account-based player accounts in [`Players`] must
	/// not overlap.
	#[pallet::storage]
	pub(crate) type StmtAccountToAlias<T: Config> =
		StorageMap<_, Blake2_128Concat, T::AccountId, Alias>;

	/// The statement allowances that the pallet grants to live players.
	///
	/// It is unset only while no player holds an allowance. The first grant then stores the
	/// current `PlayerStatementLimit`.
	///
	/// **WARNING**: Do not use this storage directly, except in migrations. Use
	/// [`PlayerStatementLimitManager`] instead.
	#[pallet::storage]
	pub type PlayerStatementLimits<T: Config> = StorageValue<_, PlayerStatementLimitsRecord>;

	/// The communication identifiers used by players to establish an encrypted P2P connection in
	/// order to play the game. The account under which the communication identifier is registered
	/// should be the same account used to interact with the statement store.
	#[pallet::storage]
	pub(crate) type CommunicationIdentifiers<T: Config> =
		StorageMap<_, Blake2_128Concat, T::AccountId, CommunicationIdentifier>;

	/// The tenures, in [`GamesAttended`], at which a player earns one more tenure credit per
	/// game, in strictly ascending order.
	///
	/// A player whose tenure reaches the first `n` thresholds earns `n` tenure credits per game.
	/// A player that never attended a game while recognised has a tenure of zero, so a first
	/// threshold of zero gives every player one credit.
	#[pallet::storage]
	pub type TenureThresholds<T: Config> =
		StorageValue<_, TenureThresholdsOf<T>, ValueQuery, T::DefaultTenureThresholds>;

	/// The tenure claim of each player for the current game, stored as the number of tenure
	/// credits it earns.
	///
	/// The number includes the credits paid when the player claims. The attendance backfill or
	/// the game's cancellation removes every entry, so no entry outlives its game.
	#[pallet::storage]
	pub type TenureClaims<T: Config> =
		StorageMap<_, Blake2_128Concat, AccountOrPerson<T::AccountId>, u32>;

	// A removed variant leaves its index unused.
	#[pallet::event]
	#[pallet::generate_deposit(pub(super) fn deposit_event)]
	pub enum Event<T: Config> {
		/// A new game is starting.
		#[codec(index = 0)]
		NewGame { registration_ends: u32, game_date: u32, report_ends: u32 },
		/// The game and its post-process has ended.
		#[codec(index = 1)]
		GameEnded { index: GameIdx },
		/// The game phase durations were overridden by [`Config::ManagerOrigin`].
		#[codec(index = 2)]
		GamePhasesSet { phases: PhaseDurationValues },
		/// A player signed up for the game.
		#[codec(index = 3)]
		SignedUp { who: AccountOrPerson<T::AccountId> },
		/// A player submitted their report.
		#[codec(index = 4)]
		ReportSubmitted { who: AccountOrPerson<T::AccountId>, game_index: GameIdx },
		/// A player offboarded from the game.
		#[codec(index = 5)]
		Offboarded { who: AccountOrPerson<T::AccountId> },
		/// An archived player was kicked out.
		#[codec(index = 6)]
		KickedOut { player: AccountOrPerson<T::AccountId> },
		/// A lite person invited the account `player` to play on their behalf, which is now a
		/// player with an invited credibility.
		#[codec(index = 10)]
		LiteInvited { player: T::AccountId },
		/// Games were scheduled.
		#[codec(index = 11)]
		GamesScheduled { count: u32 },
		/// A scheduled game was removed.
		#[codec(index = 12)]
		ScheduledGameRemoved { game_play_time: u32 },
		/// Statement store usage removed for the account.
		#[codec(index = 13)]
		StmtUsageRemoved { who: [u8; 32] },
		/// An airdrop event was scheduled for the current game.
		#[codec(index = 17)]
		AirdropScheduled { game_index: GameIdx, airdrop_index: u8, event_id: AirdropEventId },
		/// An airdrop event for the current game failed to schedule.
		#[codec(index = 18)]
		AirdropScheduleFailed { game_index: GameIdx, airdrop_index: u8, error: DispatchError },
		/// Game `game_index` was cancelled for `reason`.
		#[codec(index = 19)]
		GameCancelled { game_index: GameIdx, reason: CancelReason },
		/// A scheduled game failed to start. Its schedule was removed.
		#[codec(index = 20)]
		GameScheduleDropped { game_play_time: u32, error: DispatchError },
		/// The [`TenureThresholds`] were set.
		#[codec(index = 21)]
		TenureThresholdsSet { thresholds: TenureThresholdsOf<T> },
		/// `player` claimed `credits` tenure credits for the game `game_index`.
		///
		/// Each credit emits `NftClaimCreditAwarded` from [`Config::NftClaimCredits`] when it is
		/// awarded.
		#[codec(index = 22)]
		TenureCreditsClaimed {
			player: AccountOrPerson<T::AccountId>,
			game_index: GameIdx,
			credits: u32,
		},
		/// A player unregistered from the game.
		#[codec(index = 23)]
		Unregistered { who: AccountOrPerson<T::AccountId> },
	}

	// A removed variant leaves its index unused.
	#[pallet::error]
	pub enum Error<T> {
		/// Game ongoing.
		#[codec(index = 0)]
		GameOngoing,
		/// No registration phase ongoing.
		#[codec(index = 1)]
		NoRegistration,
		/// The setup is outdated.
		#[codec(index = 2)]
		OutdatedGameSetup,
		/// Invalid setup.
		#[codec(index = 3)]
		InvalidGameSetup,
		/// Invalid report.
		#[codec(index = 4)]
		InvalidReport,
		/// No game ongoing.
		#[codec(index = 5)]
		NoGame,
		/// The game does not accept reports now. The game state must be `Reporting` and the
		/// current time must be at or after `game_date` and before `report_ends`.
		#[codec(index = 6)]
		NoReporting,
		/// Not registered.
		#[codec(index = 7)]
		NotRegistered,
		/// Player already registered.
		#[codec(index = 8)]
		AlreadyRegistered,
		/// Report already sent.
		#[codec(index = 9)]
		ReportAlreadySent,
		/// Operation is not valid yet.
		#[codec(index = 10)]
		Early,
		/// The operation expect a player account.
		#[codec(index = 11)]
		NotKickablePlayer,
		/// No archived player found.
		#[codec(index = 12)]
		NoArchivedPlayer,
		/// Not an account based player, expected an account based player.
		#[codec(index = 16)]
		NotAccountPlayer,
		/// The player can't use a lite invite if already playing.
		#[codec(index = 17)]
		UseInviteButAlreadyPlaying,
		/// The lite person already invited another account, and invites only one account ever.
		#[codec(index = 18)]
		AnotherAccountInvited,
		/// The number of existing schedules and new schedules exceeds the configured limit.
		#[codec(index = 19)]
		TooManyGameSchedules,
		/// The game that was supposed to be removed was not found in scheduled games.
		#[codec(index = 20)]
		NoSuchGameScheduled,
		/// The statement account signature is invalid.
		#[codec(index = 21)]
		InvalidStatementAccountSignature,
		/// The statement account is already in used by another player.
		#[codec(index = 22)]
		StatementAccountAlreadyInUse,
		/// Internal error invalid state.
		#[codec(index = 23)]
		InternalErrorInvalidState,
		/// The operation cannot be performed in the current game state.
		#[codec(index = 24)]
		InvalidGameState,
		/// No player found.
		#[codec(index = 25)]
		NoPlayer,
		/// The player cannot offboard while registered for a game.
		#[codec(index = 26)]
		CannotOffboardWhileRegisteredForGame,
		/// Invalid state
		#[codec(index = 27)]
		InvalidState,
		#[codec(index = 29)]
		InvalidAirdropVrfVariantForAccount,
		#[codec(index = 30)]
		InvalidAirdropVrfVariantForRecognition,
		/// The number of supplied airdrop VRF entries does not match the number of scheduled
		/// airdrop events.
		#[codec(index = 31)]
		InvalidAirdropVrfCount,
		/// `claim_airdrop`: the claimant is not recognized in pallet-score, or their most recent
		/// attended game does not match the `game_index` of the airdrop.
		#[codec(index = 32)]
		NotEligibleForAirdrop,
		/// `report`: fewer NFT claim credits can be recorded right now than the report may award.
		/// Submit it again once later blocks have committed the buffered credits.
		#[codec(index = 33)]
		CreditCapacityExhausted,
		/// `set_game_phases`: `shuffle` or `player_process` is shorter than
		/// [`Config::MinStepPhaseDuration`], so the offchain worker could not complete that
		/// phase in any game.
		#[codec(index = 34)]
		PhaseTooShort,
		/// The tenure thresholds are not in strictly ascending order.
		#[codec(index = 35)]
		UnsortedTenureThresholds,
		/// The game's tenure claim window has not opened yet.
		#[codec(index = 36)]
		TenureClaimNotOpen,
		/// The game's tenure claim window has closed, or the game takes no tenure claims.
		#[codec(index = 37)]
		TenureClaimClosed,
		/// The caller's tenure reaches none of the [`TenureThresholds`], so a tenure claim earns
		/// nothing.
		#[codec(index = 38)]
		NoTenureCredit,
		/// The caller claimed tenure credits for the game already.
		#[codec(index = 39)]
		TenureCreditsAlreadyClaimed,
		/// The player unregistered from the current game. They can neither sign up again nor
		/// offboard until the game ends.
		#[codec(index = 40)]
		UnregisteredFromGame,
		/// `sign_up_with_account`: the account is new or archived.
		#[codec(index = 41)]
		NotActivePlayer,
	}

	/// A reason for a hold on funds that this pallet placed.
	#[pallet::composite_enum]
	pub enum HoldReason {
		/// The play deposit of storage version 2, which [`migration::v3`] releases.
		PlayDeposit,
	}

	/// Why an authorized game step is invalid.
	///
	/// Every variant drops the transaction from the pool. A step that is not yet due becomes due
	/// later. The offchain worker resubmits it every block, so the pool keeps nothing.
	#[repr(u8)]
	pub enum AuthorizeInvalidity {
		/// The game is not in the phase the call advances, or its deadline has not passed.
		NotDue = 200,
		/// The call names a game other than the current one.
		WrongGame = 201,
		/// The transaction did not come from this node's offchain worker or a block.
		TransactionNotLocal = 202,
	}

	impl From<AuthorizeInvalidity> for TransactionValidityError {
		fn from(e: AuthorizeInvalidity) -> Self {
			InvalidTransaction::Custom(e as u8).into()
		}
	}

	/// The game step that is due.
	#[derive(Clone, Copy, PartialEq, Eq, Debug)]
	pub enum NextStep {
		StartGame,
		EndRegistration,
		AdvanceShuffle,
		EndReporting,
		ProcessPlayers,
		AdvanceCancelling,
	}

	#[pallet::hooks]
	impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {
		fn integrity_test() {
			Self::integrity_test_steps();

			assert!(
				Self::validate_phase_durations(&T::DefaultPhaseDurations::get()).is_ok(),
				"game: `DefaultPhaseDurations.shuffle` and `.player_process` must be at least \
				`MinStepPhaseDuration`, otherwise the offchain worker cannot complete that phase \
				in any game",
			);

			assert!(
				AirdropProductName::try_from(PRODUCT_NAME.to_vec()).is_ok(),
				"the game's airdrop product name must fit the airdrop pallet's bound"
			);
			assert!(
				indiv_support::context::is_product_name(PRODUCT_NAME),
				"the game's airdrop product name must be a bare dotNS label"
			);

			assert!(T::MinGroupSize::get() > 0, "MinGroupSize must be non-zero");
			#[cfg(feature = "testnet")]
			let testnet = T::TESTNET;
			#[cfg(not(feature = "testnet"))]
			let testnet = false;
			assert!(
				testnet || T::MinGroupSize::get() >= 2,
				"MinGroupSize must be at least 2 outside a testnet"
			);
			assert!(
				T::MinGroupSize::get() < T::MaxGroupSize::get(),
				"MinGroupSize must be less than MaxGroupSize"
			);

			let max_votes = Self::max_received_votes();
			assert!(
				max_votes as u64 * T::PeopleVoteWeight::get() as u64 <= u8::MAX as u64,
				"max_votes * people_vote_weight must fit in u8"
			);
			assert!(
				max_votes as u64 * T::CandidateVoteWeight::get() as u64 <= u8::MAX as u64,
				"max_votes * candidate_vote_weight must fit in u8"
			);

			// A `report` call's worst case must fit `Normal.max_extrinsic`. Its `Linear`
			// weight is extrapolated to the production maximum here: `e_max` co-player
			// entries across all rounds, with every one plus the reporter early-enacted
			// (`max_enactments() == e_max + 1`). If a runtime bumps `MaxRounds` or
			// `MaxGroupSize` past what the block can hold, this fails at `construct_runtime!`
			// time rather than as silently-dropped `report` transactions in production.
			//
			// `e_max` is the worst-case *valid* report length. The pre-dispatch weight reads
			// `full_report.len()` before validation, so a maximally-filled invalid report can
			// reach `MaxRounds * MaxGroupSize` entries (one extra per round); that still fits
			// with wide margin and only ever fails validation, so bounding the valid case
			// here suffices.
			let e_max = Self::max_enactments().saturating_sub(1);
			let report_worst_case =
				<T as Config>::WeightInfo::report(e_max, Self::max_enactments());
			OcwWeightBudget::from_normal_max::<T>().assert_fits("report", report_worst_case);

			// A sign-up worst case (registering into the maximum number of airdrop events) must
			// fit `Normal.max_extrinsic`, otherwise sign-ups against a fully airdropped game are
			// unsubmittable.
			let max_airdrops: u32 = MAX_GAME_AIRDROPS.into();
			let sign_up_worst_case = <T as Config>::WeightInfo::sign_up_with_alias(max_airdrops)
				.max(<T as Config>::WeightInfo::sign_up_with_account_not_recognized(max_airdrops))
				.max(<T as Config>::WeightInfo::sign_up_with_account_recognized(max_airdrops))
				.max(<T as Config>::WeightInfo::sign_up_with_account_lite_invite(max_airdrops));
			OcwWeightBudget::from_normal_max::<T>().assert_fits("sign_up", sign_up_worst_case);

			// If the worst case of a tenure claim is above the per-extrinsic limit, no block can
			// include the claim, so no player can claim tenure credits.
			OcwWeightBudget::from_normal_max::<T>().assert_fits(
				"claim_tenure_credits",
				<T as Config>::WeightInfo::claim_tenure_credits(T::MaxTenureThresholds::get()),
			);
			assert!(
				T::DefaultTenureThresholds::get().is_sorted_by(|a, b| a < b),
				"`DefaultTenureThresholds` must be in strictly ascending order",
			);
		}

		fn offchain_worker(block_number: BlockNumberFor<T>) {
			// Remove the statements for a specific account id when the event is emitted.
			for event in frame_system::Pallet::<T>::read_events_no_consensus() {
				if let Ok(Event::<T>::StmtUsageRemoved { who }) = event.event.try_into() {
					statement_store::remove_by(who);
				}
			}

			Self::submit_next_step(block_number);
		}
	}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		/// Sign up an active account-based player for the game.
		///
		/// A new or archived account signs up with [`Pallet::sign_up_with_account_lite_invite`].
		///
		/// `airdrops` enters the player into the airdrop draw of the game, see [`AirdropVrfs`].
		///
		/// The origin must be signed by an account, or, be signed by an account and use
		/// `ScoreAsParticipant` extension.
		#[pallet::call_index(1)]
		#[pallet::weight(match airdrops {
			Some(AirdropVrfs::Account(vrfs)) =>
				<T as Config>::WeightInfo::sign_up_with_account_not_recognized(vrfs.len() as u32),
			Some(AirdropVrfs::Alias { proofs, .. }) =>
				<T as Config>::WeightInfo::sign_up_with_account_recognized(proofs.len() as u32),
			None => <T as Config>::WeightInfo::sign_up_with_account_not_recognized(0)
				.max(<T as Config>::WeightInfo::sign_up_with_account_recognized(0)),
		})]
		pub fn sign_up_with_account(
			origin: OriginFor<T>,
			identifier_key: CommunicationIdentifier,
			airdrops: Option<AirdropVrfs<AirdropProofOf<T>>>,
		) -> DispatchResultWithPostInfo {
			let who = indiv_pallet_score::Pallet::<T>::ensure_signed_or_participant(origin)?;

			Self::sign_up_inner(SignUpArgs::Account {
				who,
				identifier_key,
				sign_up: AccountSignUp::ActivePlayer,
				airdrops,
			})?;

			Ok(Pays::No.into())
		}

		/// Sign up for the game with the alias of a person recognized by another DIM.
		///
		/// The origin must be a personal alias.
		///
		/// Parameters:
		/// - `statement_account`: the account id to use to interact with the statement store during
		///   the game.
		/// - `sig`: the proof of ownership of the account `statement_account` by an alias. The
		///   message is the `blake2_256` hash of `"pop:game:stmt_account_for_alias:"` concatenated
		///   to the alias. The base of the message is in `proof_of_ownership_msg_base`. The
		///   statement account signs [`Pallet::account_signing_payload`] of the hash.
		/// - `airdrops`: the entry into the airdrop draw of the game, see [`AirdropVrfs`].
		#[pallet::call_index(2)]
		#[pallet::weight(<T as Config>::WeightInfo::sign_up_with_alias(
			airdrops.as_ref().map_or(0, AirdropVrfs::count) as u32
		))]
		pub fn sign_up_with_alias(
			origin: OriginFor<T>,
			identifier_key: CommunicationIdentifier,
			statement_account: T::AccountId,
			sig: T::AccountSignature,
			airdrops: Option<AirdropVrfs<AirdropProofOf<T>>>,
		) -> DispatchResultWithPostInfo {
			let who = indiv_pallet_score::Pallet::<T>::ensure_person(origin)?;

			Self::sign_up_inner(SignUpArgs::Alias {
				who,
				identifier_key,
				statement_account,
				statement_account_signature: sig,
				airdrops,
			})?;

			Ok(Pays::No.into())
		}

		/// Sign up a new or archived account for the game with a lite invite.
		///
		/// The origin must be a lite alias in [`indiv_pallet_score::Pallet::score_context`], see
		/// [`Config::EnsureLiteAlias`]. `account` specifies the account that plays on behalf of the
		/// lite person. It stays unlinkable from the lite person's own account.
		///
		/// A lite person invites one account, ever: the first account they sign up this way is the
		/// only one they can play with, even after it stopped playing.
		///
		/// `airdrops` enters the player into the airdrop draw of the game, see [`AirdropVrfs`].
		#[pallet::call_index(21)]
		#[pallet::weight(<T as Config>::WeightInfo::sign_up_with_account_lite_invite(
			airdrops.as_ref().map_or(0, AirdropVrfs::count) as u32
		))]
		pub fn sign_up_with_account_lite_invite(
			origin: OriginFor<T>,
			account: T::AccountId,
			identifier_key: CommunicationIdentifier,
			airdrops: Option<AirdropVrfs<AirdropProofOf<T>>>,
		) -> DispatchResultWithPostInfo {
			let alias = T::EnsureLiteAlias::ensure_origin(
				origin,
				&indiv_pallet_score::Pallet::<T>::score_context(),
			)?;

			if let Some(invited) = LiteInvites::<T>::get(alias) {
				ensure!(invited == account, Error::<T>::AnotherAccountInvited);
			}

			Self::sign_up_inner(SignUpArgs::Account {
				who: account.clone(),
				identifier_key,
				sign_up: AccountSignUp::LiteInvite,
				airdrops,
			})?;

			LiteInvites::<T>::insert(alias, &account);

			Self::deposit_event(Event::<T>::LiteInvited { player: account });

			Ok(Pays::No.into())
		}

		/// Send the full report for the current game.
		///
		/// The game must be in its reporting phase, from `game_date` until `report_ends`.
		///
		/// The origin must be an alias, or signed by an account, or signed by an account and use
		/// `ScoreAsParticipant` extension.
		///
		/// `full_report` holds one entry per round (exactly `game.rounds` of them), and each
		/// round lists one `Report` per co-player in the reporter's group for that round, in
		/// group order and excluding the reporter. A round whose length does not match the
		/// reporter's real group membership is rejected with `Error::InvalidReport`. Each
		/// `Report::Person` vote awards an attendance NFT claim credit to the attestee immediately;
		/// `Report::NotPerson` awards nothing.
		///
		/// The capacity check requires one free credit slot per `Person` vote in the report. If
		/// capacity is insufficient, the call returns `Error::CreditCapacityExhausted` before
		/// recording any votes or credits. Retry when capacity is available and reporting is
		/// still open.
		///
		/// After the votes from the report are counted, the reporter and each of the reported
		/// players whose attendance can now be determined are processed early. This lets the
		/// game skip the player-process phase entirely when every player has been processed by
		/// the end of reporting.
		///
		/// On success the call pays no fee (`Pays::No`). Its weight scales with the number of
		/// co-player entries across all rounds, not the round count, so partial groups are not
		/// overcharged. The pre-dispatch charge assumes every co-player entry plus the reporter
		/// is early-enacted and is refunded down to the actual enactment count post-dispatch.
		#[pallet::call_index(3)]
		#[pallet::weight({
			// `e` is the exact number of co-player entries in the submitted report (its
			// flattened length). It equals the reporter's real group membership across all
			// rounds, so it is not overcharged for partial groups (unlike scaling by round
			// count, which assumes every group is full). All of `report`'s per-item PoV and
			// compute lives in the per-co-player inner loop, so `e` captures 100% of the
			// scaling cost. Every co-player entry, plus the reporter, may be early-enacted,
			// so the pre-dispatch enactment bound is `e + 1`.
			let e = full_report.iter().map(|round| round.len() as u32).sum::<u32>();
			let n = e.saturating_add(1);
			<T as Config>::WeightInfo::report(e, n)
		})]
		pub fn report(
			origin: OriginFor<T>,
			full_report: FullReport<T>,
		) -> DispatchResultWithPostInfo {
			let who =
				indiv_pallet_score::Pallet::<T>::ensure_signed_or_participant_or_person(origin)?;

			let game = Game::<T>::get().ok_or(Error::<T>::NoGame)?;
			let game_index = game.index;
			let now = T::UnixTime::now().as_secs();
			ensure!(
				(u64::from(game.game_date)..u64::from(game.report_ends)).contains(&now),
				Error::<T>::NoReporting
			);
			let award_time = now as u32;
			let group_size = game.max_group_size;
			let GameState::Reporting { player_count } = game.state else {
				return Err(Error::<T>::NoReporting.into());
			};

			ensure!(full_report.len() == game.rounds as usize, Error::<T>::InvalidReport);

			// Number of co-player entries across all rounds. The loop below validates that each
			// round's report length matches the reporter's real group membership, so this
			// flattened length is the exact per-item cost driver charged as `e` in the weight.
			let co_player_entries = full_report.iter().map(|round| round.len() as u32).sum::<u32>();

			// Only a `Person` vote awards a credit here. An attendee's remaining credits are
			// backfilled in the player-process phase, which reserves its own capacity.
			let person_votes = full_report
				.iter()
				.flat_map(|round| round.iter())
				.filter(|report| **report == Report::Person)
				.count() as u32;

			// A report awards all of its credits or none, so it is refused whole while fewer than
			// that can be recorded. Refusing it keeps a credit from being earned and then dropped.
			ensure!(
				T::NftClaimCredits::remaining_capacity(game_index) >= person_votes,
				Error::<T>::CreditCapacityExhausted
			);

			// Use the vote weight snapshotted during the shuffle phase rather than a dynamic
			// `reached_personhood` lookup: if the reporter was early-enacted as `Attended`
			// mid-reporting and crossed the personhood threshold, their live weight would
			// exceed the `expected_max_vote_weight` cached for other players, breaking the
			// bound used in `determine_attendance`.
			let reporter_vote_weight =
				Players::<T>::mutate::<_, Result<_, Error<T>>, _>(&who, |player_info| {
					let player_info = player_info.as_mut().ok_or(Error::<T>::NotRegistered)?;
					ensure!(!player_info.sent_report, Error::<T>::ReportAlreadySent);
					player_info.sent_report = true;
					Ok(player_info.vote_weight)
				})?;

			let reporter_indices =
				PlayerToIndex::<T>::get(&who).ok_or(Error::<T>::NotRegistered)?;

			// Collect all players that received a new vote during this report so we can
			// check their attendance once, after the loop updates their tallies. A linear
			// `contains` scan is deliberate: `v` is bounded by `MaxRounds * (MaxGroupSize - 1)`
			// (15 in production), where a flat cache-local scan beats a `BTreeSet` (measured
			// ~2x faster at that size), the quadratic term is negligible in-memory work.
			let mut reported_players: Vec<AccountOrPerson<T::AccountId>> = Vec::new();

			for round in 0..game.rounds {
				let mut report_iter =
					full_report.get(round as usize).ok_or(Error::<T>::InvalidReport)?.iter();

				let &reporter_index = reporter_indices
					.get(round as usize)
					.defensive_proof(
						"indiv-pallet-game: player should have an index for each round",
					)
					.ok_or(Error::<T>::InternalErrorInvalidState)?;

				let groups_setting = GroupsSetting { full_group_size: group_size, player_count };

				let group_index = groups_setting.group_index_from_player_index(reporter_index);
				// The reporter's place in their group. They are the attester of every credit
				// this round awards, so this is the slot all of them take, and the one the
				// attendance backfill reads off the group for this same player.
				let attester_position = groups_setting
					.group_members(group_index)
					.position(|index| index == reporter_index)
					.defensive_proof("indiv-pallet-game: reporter is a member of their own group")
					.ok_or(Error::<T>::InternalErrorInvalidState)?
					as AttesterPosition;
				let other_people_in_group =
					groups_setting.group_members(group_index).filter(|&i| i != reporter_index);

				let mut log_other_people_in_group = vec![];
				for reported_index in other_people_in_group {
					log_other_people_in_group.push(reported_index);
					let report = report_iter.next().ok_or(Error::<T>::InvalidReport)?;
					let reported_player = IndexToPlayer::<T>::get((round, reported_index))
						.defensive_proof("indiv-pallet-game: index should map to a player")
						.ok_or(Error::<T>::InternalErrorInvalidState)?;
					Players::<T>::mutate(&reported_player, |reported_player_info| {
						let reported_player_info = reported_player_info
							.as_mut()
							.defensive_proof("indiv-pallet-game: player should exist")
							.ok_or(Error::<T>::InternalErrorInvalidState)?;
						match report {
							Report::Person =>
								reported_player_info.yes_person = reported_player_info
									.yes_person
									.saturating_add(reporter_vote_weight),
							Report::NotPerson =>
								reported_player_info.no_not_person = reported_player_info
									.no_not_person
									.saturating_add(reporter_vote_weight),
						}
						Result::<_, Error<T>>::Ok(())
					})?;

					// A `Person` vote awards immediately: the attestee earns this credit
					// regardless of their final attendance. A `NotPerson` vote awards
					// nothing at this point. If the attestee ends up attending, the credit
					// is backfilled by `award_attendance_credits` when their attendance is
					// finalized.
					if *report == Report::Person {
						T::NftClaimCredits::award_report_credit(
							game_index,
							round,
							&who,
							&reported_player,
							attester_position,
							award_time,
						);
					}

					if !reported_players.contains(&reported_player) {
						reported_players.push(reported_player);
					}
				}

				ensure!(report_iter.next().is_none(), Error::<T>::InvalidReport);

				log::trace!(
					target: LOG_TARGET,
					"Report: reporter {reporter_index}, round {round}, reported \
					{log_other_people_in_group:?}",
				)
			}

			Self::deposit_event(Event::<T>::ReportSubmitted { who: who.clone(), game_index });

			let mut enacted_count: u32 = 0;
			for reported_player in reported_players {
				if Self::try_early_attendance_enactment(&reported_player) {
					enacted_count = enacted_count.saturating_add(1);
				}
			}

			// And the reporter themselves, whose `sent_report` is now `true`.
			if Self::try_early_attendance_enactment(&who) {
				enacted_count = enacted_count.saturating_add(1);
			}

			Ok(PostDispatchInfo {
				actual_weight: Some(<T as Config>::WeightInfo::report(
					co_player_entries,
					enacted_count,
				)),
				pays_fee: Pays::No,
			})
		}

		/// Offboard a player from the game.
		///
		/// The origin must be an alias, or signed by an account, or signed by an account and use
		/// `ScoreAsParticipant` extension.
		///
		/// There must be no game or the existing game must be in registration phase and the player
		/// must have not signed up for the game. A player that unregistered from the game signed
		/// up for it.
		///
		/// A player whose pallet-score recognition is `Recognized` has their personhood suspended,
		/// the same as an absence-triggered suspension. Offboarding is permanent. Playing as a
		/// person again after a suspension and then re-recognition requires onboarding under a new
		/// personal id with a new key.
		#[pallet::call_index(4)]
		#[pallet::weight(
			<T as Config>::WeightInfo::offboard_account()
				.max(<T as Config>::WeightInfo::offboard_person())
		)]
		pub fn offboard(origin: OriginFor<T>) -> DispatchResultWithPostInfo {
			let who =
				indiv_pallet_score::Pallet::<T>::ensure_signed_or_participant_or_person(origin)?;

			let archived = ArchivedPlayers::<T>::take(&who);
			let player = Players::<T>::take(&who);
			let player_is_offboarding = player.is_some();
			// `PlayerAttendanceHistory` is retained on offboard so an identity that
			// attended a game keeps its recorded attendance.
			let game = Game::<T>::get();

			let game_is_none_or_registration =
				game.is_none_or(|g| matches!(g.state, GameState::Registration { .. }));
			ensure!(game_is_none_or_registration, Error::<T>::InvalidGameState);

			match player.as_ref().map(|player| player.registration) {
				Some(PlayerRegistration::Registered) =>
					return Err(Error::<T>::CannotOffboardWhileRegisteredForGame.into()),
				Some(PlayerRegistration::Unregistered) =>
					return Err(Error::<T>::UnregisteredFromGame.into()),
				Some(PlayerRegistration::NotRegistered) | None => (),
			}

			ensure!(archived.is_some() || player.is_some(), Error::<T>::NoPlayer);

			let stmt_account = match &who {
				AccountOrPerson::Person(alias) => AliasToStmtAccount::<T>::take(alias)
					.defensive_proof("pallet-game: alias player must have a statement account")
					.inspect(|stmt_account| StmtAccountToAlias::<T>::remove(stmt_account)),
				AccountOrPerson::Account(account) => Some(account.clone()),
			};

			if let Some(stmt_account) = stmt_account {
				if player_is_offboarding {
					PlayerStatementLimitManager::<T>::revoke(&stmt_account);
				}
				Self::deposit_event(Event::<T>::StmtUsageRemoved { who: stmt_account.into() });
			}

			indiv_pallet_score::Pallet::<T>::offboard(&who)?;

			let actual_weight = match &who {
				AccountOrPerson::Account(_) => <T as Config>::WeightInfo::offboard_account(),
				AccountOrPerson::Person(_) => <T as Config>::WeightInfo::offboard_person(),
			};

			Self::deposit_event(Event::<T>::Offboarded { who });

			Ok(Some(actual_weight).into())
		}

		/// Kickout a kickable player that is not playing after `NonPlayingKickoutTime`.
		///
		/// The origin must be signed by an account.
		///
		/// A player whose pallet-score recognition is `Recognized` has their personhood suspended,
		/// the same as an absence-triggered suspension. The kickout is permanent. Playing as a
		/// person again after a suspension and then re-recognition requires onboarding under a new
		/// personal id with a new key.
		///
		/// - `player`: The player to kickout. It must be archived and kickable with
		///   `archived_since` older than `NonPlayingKickoutTime`.
		// This call could be made unsigned if needed
		#[pallet::call_index(5)]
		#[pallet::weight(<T as Config>::WeightInfo::kickout())]
		pub fn kickout(origin: OriginFor<T>, player: T::AccountId) -> DispatchResultWithPostInfo {
			ensure_signed(origin)?;

			let player = AccountOrPerson::Account(player);

			let archived =
				ArchivedPlayers::<T>::take(&player).ok_or(Error::<T>::NoArchivedPlayer)?;
			// See `offboard`: `PlayerAttendanceHistory` is retained.

			let ArchivedPlayer::Kickable { archived_since, .. } = archived else {
				return Err(Error::<T>::NotKickablePlayer.into());
			};
			let now = frame_system::Pallet::<T>::block_number();

			ensure!(
				now > archived_since.saturating_add(T::NonPlayingKickoutTime::get()),
				Error::<T>::Early
			);

			indiv_pallet_score::Pallet::<T>::offboard(&player)?;

			Self::deposit_event(Event::<T>::KickedOut { player });

			Ok(Pays::No.into())
		}

		/// Schedules new games according to provided schedules.
		/// Schedules must be in chronological order, and after the ongoing game (if there is any).
		#[pallet::call_index(10)]
		#[pallet::weight(<T as Config>::WeightInfo::schedule_games(games_schedules.len() as u32))]
		pub fn schedule_games(
			origin: OriginFor<T>,
			games_schedules: Vec<GameScheduleOf<T>>,
		) -> DispatchResult {
			<T as Config>::ManagerOrigin::ensure_origin_or_root(origin)?;

			ensure!(
				GameSchedules::<T>::get().len().saturating_add(games_schedules.len()) as u32 <=
					T::MaxGameSchedules::get(),
				Error::<T>::TooManyGameSchedules
			);

			// To validate that the newly scheduled games will take place after the currently
			// planned ones.
			// Using the now value of time as default allows us to easily validate
			// that the schedules are not set in the past.
			let mut last_game_end_time = GameSchedules::<T>::get().last().map_or(
				Game::<T>::get().map_or(T::UnixTime::now(), |game| {
					Duration::from_secs(GameTimes::<T>::player_process_end(&game) as u64)
				}),
				|schedule| {
					Duration::from_secs(
						crate::types::GameTimes::<T>::player_process_end(schedule) as u64
					)
				},
			);

			for schedule in &games_schedules {
				// Checks that games do not overlap in time and that schedules were provided in
				// chronological order.

				ensure!(
					last_game_end_time <=
						Duration::from_secs(GameTimes::<T>::registration_start(schedule) as u64),
					Error::<T>::InvalidGameSetup
				);

				ensure!(schedule.rounds > 0, Error::<T>::InvalidGameSetup);
				ensure!(
					u32::from(schedule.rounds) <= T::MaxRounds::get(),
					Error::<T>::InvalidGameSetup
				);

				ensure!(
					// Note: a game is cancelled if groups can't be filled with at least
					// `max_group_size - 1`. So `>` is used here, ensuring the groups are at least
					// the required minimum size.
					schedule.max_group_size > T::MinGroupSize::get(),
					Error::<T>::InvalidGameSetup
				);
				ensure!(
					schedule.max_group_size <= T::MaxGroupSize::get(),
					Error::<T>::InvalidGameSetup
				);

				last_game_end_time =
					Duration::from_secs(GameTimes::<T>::player_process_end(schedule) as u64);
			}

			let count = games_schedules.len() as u32;
			GameSchedules::<T>::try_mutate(|current_schedules| {
				games_schedules.into_iter().try_for_each(|schedule| {
					current_schedules
						.try_push(schedule)
						.map_err(|_| Error::<T>::TooManyGameSchedules)
				})
			})?;

			Self::deposit_event(Event::<T>::GamesScheduled { count });

			Ok(())
		}

		#[pallet::call_index(11)]
		#[pallet::weight(<T as Config>::WeightInfo::remove_scheduled_game())]
		pub fn remove_scheduled_game(origin: OriginFor<T>, game_play_time: u32) -> DispatchResult {
			<T as Config>::ManagerOrigin::ensure_origin_or_root(origin)?;

			// Look for a game with the same reporting_start_time in the scheduled games and remove
			// it if it exists.
			if let Ok(index) = GameSchedules::<T>::get()
				.binary_search_by_key(&game_play_time, |schedule| schedule.game_play_time)
			{
				GameSchedules::<T>::mutate(|schedules| {
					schedules.remove(index);
				});
			} else {
				return Err(Error::<T>::NoSuchGameScheduled.into());
			}

			Self::deposit_event(Event::<T>::ScheduledGameRemoved { game_play_time });

			Ok(())
		}

		/// Claim a prize from the airdrop event at index `airdrop_index` scheduled for
		/// `game_index`.
		///
		/// A game schedules one airdrop event per entry in its schedule's `airdrops` (see
		/// [`GameSchedule`]); `airdrop_index` selects which of them to claim from. A player who
		/// won several of the game's airdrop events claims each of them separately.
		///
		/// Eligibility requires 2 conditions on the claimant to be recognized and have attended the
		/// game. In more details:
		/// * to be either recognized in pallet-score (`recognition.is_recognized()`) or to have
		///   reached the personhood score (`reached_personhood`),
		/// * AND for `game_index` to match the participant's `last_attended_game` — i.e. the most
		///   recent game the claimant actually attended must be exactly the game the airdrop is
		///   tied to. Subsequent game attendance overrides this information so the claim must be
		///   made before attending another game. In particular an airdrop event drawn late relative
		///   to the game play time must be claimed before the claimant attends the next game.
		///
		/// Claims against a cancelled game are rejected.
		// If an airdrop is scheduled with a closing window later than the next game, the actual
		// airdrop claim window will be closed when the next game is played.
		//
		// We may want to relax the claimability to just: being recognized in pallet-score after
		// the game the airdrop is tied to. Effectively changing the condition
		// `last_attended_game == Some(game_index)` to `last_attended_game >= Some(game_index)`.
		#[pallet::call_index(17)]
		#[pallet::weight(<T as Config>::WeightInfo::claim_airdrop())]
		pub fn claim_airdrop(
			origin: OriginFor<T>,
			game_index: GameIdx,
			airdrop_index: u8,
			beneficiary: T::AccountId,
		) -> DispatchResultWithPostInfo {
			let claimant =
				indiv_pallet_score::Pallet::<T>::ensure_signed_or_participant_or_person(origin)?;

			let event_id = Self::airdrop_event_id(game_index, airdrop_index);
			let eligible = indiv_pallet_score::Participants::<T>::get(&claimant).is_some_and(|p| {
				(p.recognition.is_recognized() || p.reached_personhood) &&
					p.last_attended_game == Some(game_index)
			});
			ensure!(eligible, Error::<T>::NotEligibleForAirdrop);

			let registrant = match claimant {
				AccountOrPerson::Person(alias) => AirdropRegistrationEntry::Alias { alias },
				AccountOrPerson::Account(account_id) =>
					AirdropRegistrationEntry::Account { account_id },
			};

			T::Airdrop::claim(event_id, registrant, beneficiary)?;

			Ok(Pays::No.into())
		}

		/// Force start the shuffle before its normal start time.
		///
		/// The game starts no later than now, so players can report as soon as the shuffle ends.
		///
		/// This action can only be performed by the root origin and is only meant for testing.
		#[pallet::call_index(101)]
		#[pallet::weight(Weight::zero())]
		#[cfg(feature = "testnet")]
		pub fn testnet_force_start_shuffle(origin: OriginFor<T>) -> DispatchResult {
			if !T::TESTNET {
				return Err(Error::<T>::InvalidState.into());
			}

			ensure_root(origin)?;
			let mut game = Game::<T>::get().ok_or(Error::<T>::NoGame)?;
			let GameState::<T::AccountId>::Registration { .. } = game.state else {
				return Err(Error::<T>::NoRegistration.into());
			};
			let now = T::UnixTime::now();
			game.registration_ends = now.as_secs().try_into().unwrap_or(u32::MAX);
			game.game_date = core::cmp::min(game.game_date, game.registration_ends);
			game.state =
				GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } };
			Game::<T>::put(game);
			Ok(())
		}

		/// Force end a game's reporting phase before its normal end time.
		///
		/// This action can only be performed by the root origin and is only meant for testing.
		#[pallet::call_index(102)]
		#[pallet::weight(Weight::zero())]
		#[cfg(feature = "testnet")]
		pub fn testnet_force_end_reporting(origin: OriginFor<T>) -> DispatchResult {
			if !T::TESTNET {
				return Err(Error::<T>::InvalidState.into());
			}

			ensure_root(origin)?;
			let mut game = Game::<T>::get().ok_or(Error::<T>::NoGame)?;
			let GameState::<T::AccountId>::Reporting { player_count } = game.state else {
				return Err(Error::<T>::NoReporting.into());
			};
			let now = T::UnixTime::now();
			game.report_ends = now.as_secs().try_into().unwrap_or(u32::MAX);
			game.shuffle_deadline = core::cmp::min(game.shuffle_deadline, game.report_ends);
			game.game_date = core::cmp::min(game.game_date, game.report_ends);
			game.state = GameState::PlayerProcess {
				step: PlayerProcessStep::Step1ProcessPlayers { last_iteration: None, player_count },
			};
			Game::<T>::put(game);
			Ok(())
		}

		/// Override the game phase durations.
		///
		/// Restricted to [`Config::ManagerOrigin`] (or root). Until reset, all future
		/// game schedules use these phases instead of [`Config::DefaultPhaseDurations`].
		/// To revert, the manager re-issues the call with the desired explicit
		/// values — there is no separate clear extrinsic.
		///
		/// Only callable while no game exists or the current game is still in its
		/// Registration phase; otherwise fails with [`Error::InvalidGameState`]. This
		/// prevents changing phase durations once players have committed to a game
		/// whose timing is already locked in.
		///
		/// `phases.shuffle` and `phases.player_process` must be at least
		/// [`Config::MinStepPhaseDuration`], otherwise the call fails with
		/// [`Error::PhaseTooShort`].
		#[pallet::call_index(14)]
		#[pallet::weight(<T as Config>::WeightInfo::set_game_phases())]
		pub fn set_game_phases(
			origin: OriginFor<T>,
			phases: PhaseDurationValues,
		) -> DispatchResult {
			<T as Config>::ManagerOrigin::ensure_origin_or_root(origin)?;
			Self::validate_phase_durations(&phases)?;
			// No game or Registration only: in both, no player is committed to the
			// timings we're about to change. The no-game case is intentional.
			if let Some(game) = Game::<T>::get() {
				ensure!(
					matches!(game.state, GameState::Registration { .. }),
					Error::<T>::InvalidGameState,
				);
			}
			StoredPhaseDurations::<T>::put(phases.clone());
			Self::deposit_event(Event::<T>::GamePhasesSet { phases });
			Ok(())
		}

		/// Cancel the current game while it is still in the Registration or Shuffle phase.
		///
		/// Restricted to [`Config::ManagerOrigin`] (or root).
		#[pallet::call_index(15)]
		#[pallet::weight(<T as Config>::WeightInfo::cancel_game())]
		pub fn cancel_game(origin: OriginFor<T>) -> DispatchResult {
			<T as Config>::ManagerOrigin::ensure_origin_or_root(origin)?;

			let mut game = Game::<T>::get().ok_or(Error::<T>::NoGame)?;
			ensure!(
				matches!(game.state, GameState::Registration { .. } | GameState::Shuffle { .. }),
				Error::<T>::InvalidGameState
			);

			Self::on_game_cancelled(&game, CancelReason::Manager);
			game.state = GameState::Cancelling { step: CancellingStep::Step1DrainShuffle };
			Game::<T>::put(game);

			Ok(())
		}

		/// Starts the first scheduled game once no game is ongoing.
		///
		/// Authorized game step, see the module documentation.
		#[pallet::call_index(22)]
		#[pallet::authorize(|source, _discriminator| {
			Self::authorize_step(source, NextStep::StartGame, None)
		})]
		#[pallet::weight(<T as Config>::WeightInfo::start_game())]
		#[pallet::weight_of_authorize(<T as Config>::WeightInfo::authorize_game_step())]
		pub fn start_game(
			origin: OriginFor<T>,
			_discriminator: BlockNumberFor<T>,
		) -> DispatchResultWithPostInfo {
			ensure_authorized(origin)?;
			Self::start_next_game();
			Ok(Pays::No.into())
		}

		/// Ends the registration phase of game `game_index` once its deadline has passed.
		/// The game moves to the shuffle phase, or is cancelled when too few players signed up.
		///
		/// Authorized game step, see the module documentation.
		#[pallet::call_index(23)]
		#[pallet::authorize(|source, game_index, _discriminator| {
			Self::authorize_step(source, NextStep::EndRegistration, Some(*game_index))
		})]
		#[pallet::weight(Pallet::<T>::end_registration_max_weight())]
		#[pallet::weight_of_authorize(<T as Config>::WeightInfo::authorize_game_step())]
		pub fn end_registration(
			origin: OriginFor<T>,
			game_index: GameIdx,
			_discriminator: BlockNumberFor<T>,
		) -> DispatchResultWithPostInfo {
			ensure_authorized(origin)?;
			let game = Self::current_game(game_index)?;
			let actual_weight = Self::end_registration_inner(game);
			Ok(PostDispatchInfo { actual_weight: Some(actual_weight), pays_fee: Pays::No })
		}

		/// Runs the shuffle phase of game `game_index` for as long as the step budget allows.
		/// The unused part of the budget is refunded.
		///
		/// Authorized game step, see the module documentation.
		#[pallet::call_index(24)]
		#[pallet::authorize(|source, game_index, _discriminator| {
			Self::authorize_step(source, NextStep::AdvanceShuffle, Some(*game_index))
		})]
		#[pallet::weight(Pallet::<T>::step_budget())]
		#[pallet::weight_of_authorize(<T as Config>::WeightInfo::authorize_game_step())]
		pub fn advance_shuffle(
			origin: OriginFor<T>,
			game_index: GameIdx,
			_discriminator: BlockNumberFor<T>,
		) -> DispatchResultWithPostInfo {
			ensure_authorized(origin)?;
			let game = Self::current_game(game_index)?;
			let mut meter = Self::step_meter();
			Self::shuffles(&mut meter, game);
			Ok(Self::step_post_info(&meter))
		}

		/// Ends the reporting phase of game `game_index` once its deadline has passed or every
		/// attendance is settled.
		///
		/// Authorized game step, see the module documentation.
		#[pallet::call_index(25)]
		#[pallet::authorize(|source, game_index, _discriminator| {
			Self::authorize_step(source, NextStep::EndReporting, Some(*game_index))
		})]
		#[pallet::weight(<T as Config>::WeightInfo::end_reporting())]
		#[pallet::weight_of_authorize(<T as Config>::WeightInfo::authorize_game_step())]
		pub fn end_reporting(
			origin: OriginFor<T>,
			game_index: GameIdx,
			_discriminator: BlockNumberFor<T>,
		) -> DispatchResultWithPostInfo {
			ensure_authorized(origin)?;
			let game = Self::current_game(game_index)?;
			Self::end_reporting_inner(game);
			Ok(Pays::No.into())
		}

		/// Runs the player processing phase of game `game_index` for as long as the step budget
		/// allows.
		/// The unused part of the budget is refunded. While the credit buffers are full, the call
		/// makes no progress. Only its base cost is charged then.
		///
		/// Authorized game step, see the module documentation.
		#[pallet::call_index(26)]
		#[pallet::authorize(|source, game_index, _discriminator| {
			Self::authorize_step(source, NextStep::ProcessPlayers, Some(*game_index))
		})]
		#[pallet::weight(Pallet::<T>::step_budget())]
		#[pallet::weight_of_authorize(<T as Config>::WeightInfo::authorize_game_step())]
		pub fn process_players(
			origin: OriginFor<T>,
			game_index: GameIdx,
			_discriminator: BlockNumberFor<T>,
		) -> DispatchResultWithPostInfo {
			ensure_authorized(origin)?;
			let game = Self::current_game(game_index)?;
			let mut meter = Self::step_meter();
			match game.state {
				GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers { .. },
				} => Self::player_process_step1(&mut meter),
				GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices } =>
					Self::player_process_step2(&mut meter),
				_ => return Err(Error::<T>::InvalidGameState.into()),
			}
			Ok(Self::step_post_info(&meter))
		}

		/// Runs the cancellation of game `game_index` for as long as the step budget allows.
		/// The unused part of the budget is refunded.
		///
		/// Authorized game step, see the module documentation.
		#[pallet::call_index(27)]
		#[pallet::authorize(|source, game_index, _discriminator| {
			Self::authorize_step(source, NextStep::AdvanceCancelling, Some(*game_index))
		})]
		#[pallet::weight(Pallet::<T>::step_budget())]
		#[pallet::weight_of_authorize(<T as Config>::WeightInfo::authorize_game_step())]
		pub fn advance_cancelling(
			origin: OriginFor<T>,
			game_index: GameIdx,
			_discriminator: BlockNumberFor<T>,
		) -> DispatchResultWithPostInfo {
			ensure_authorized(origin)?;
			Self::current_game(game_index)?;
			let mut meter = Self::step_meter();
			Self::process_cancelling(&mut meter);
			Ok(Self::step_post_info(&meter))
		}

		/// Sets the [`TenureThresholds`].
		///
		/// ## Origin
		/// Requires Root or [`Config::ManagerOrigin`].
		///
		/// ## Parameters
		/// - `thresholds`: The tenures in [`GamesAttended`], in strictly ascending order. An empty
		///   list awards no tenure credits.
		#[pallet::call_index(28)]
		#[pallet::weight(<T as Config>::WeightInfo::set_tenure_thresholds())]
		pub fn set_tenure_thresholds(
			origin: OriginFor<T>,
			thresholds: TenureThresholdsOf<T>,
		) -> DispatchResult {
			<T as Config>::ManagerOrigin::ensure_origin_or_root(origin)?;
			ensure!(thresholds.is_sorted_by(|a, b| a < b), Error::<T>::UnsortedTenureThresholds);

			TenureThresholds::<T>::put(&thresholds);
			Self::deposit_event(Event::<T>::TenureThresholdsSet { thresholds });

			Ok(())
		}

		/// Claims the caller's tenure credits for the current game.
		///
		/// The caller receives one credit for each of the [`TenureThresholds`] their tenure
		/// reaches. A person receives them at once, and an account that is not a person after the
		/// game if it attends, see [Payout](crate#payout).
		///
		/// The game must be in its tenure claim window, from `tenure_claim_opens` until it starts,
		/// and must not be cancelling. The caller must be signed up for it. On success the call
		/// pays no fee.
		///
		/// ## Origin
		/// Signed by an account, an alias, or signed with the `ScoreAsParticipant` extension.
		#[pallet::call_index(29)]
		#[pallet::weight(
			<T as Config>::WeightInfo::claim_tenure_credits(T::MaxTenureThresholds::get())
		)]
		pub fn claim_tenure_credits(origin: OriginFor<T>) -> DispatchResultWithPostInfo {
			// Every error occurs before the first award, so it costs at most the weight of one
			// award. A bare `?` charges the full pre-dispatch weight instead.
			let failed = |error: DispatchError| DispatchErrorWithPostInfo {
				post_info: PostDispatchInfo {
					actual_weight: Some(<T as Config>::WeightInfo::claim_tenure_credits(1)),
					pays_fee: Pays::Yes,
				},
				error,
			};
			let player =
				indiv_pallet_score::Pallet::<T>::ensure_signed_or_participant_or_person(origin)
					.map_err(failed)?;

			let awarded = Self::do_claim_tenure_credits(player).map_err(failed)?;

			// The weight function counts a spill at every `n`, so `claim_tenure_credits(1)` covers
			// a tenure claim that awards one credit or none.
			Ok(PostDispatchInfo {
				actual_weight: Some(<T as Config>::WeightInfo::claim_tenure_credits(
					awarded.max(1),
				)),
				pays_fee: Pays::No,
			})
		}

		/// Unregisters the caller from the current game.
		///
		/// The game must be in its registration phase, `registration_ends` has not passed and the
		/// caller must be signed up for the game.
		///
		/// The caller stays a player and the game counts them as absent. They can neither sign up
		/// again nor call [`Pallet::offboard`] until the game ends. The caller keeps their tenure
		/// claim and their airdrop entries, see [Unregistering](crate#unregistering). The call
		/// pays its fee.
		#[pallet::call_index(30)]
		#[pallet::weight(<T as Config>::WeightInfo::unregister())]
		pub fn unregister(origin: OriginFor<T>) -> DispatchResult {
			let who =
				indiv_pallet_score::Pallet::<T>::ensure_signed_or_participant_or_person(origin)?;

			let mut game = Self::require_open_game()?;
			let GameState::Registration { next_player_index } = &mut game.state else {
				return Err(Error::<T>::NoRegistration.into());
			};

			Players::<T>::try_mutate(&who, |maybe_player| {
				let player = maybe_player
					.as_mut()
					.filter(|player| player.is_registered())
					.ok_or(Error::<T>::NotRegistered)?;
				player.registration = PlayerRegistration::Unregistered;
				Ok::<_, Error<T>>(())
			})?;

			if next_player_index.is_zero() {
				defensive!("indiv-pallet-game: a registered player is missing from the count");
			}
			next_player_index.saturating_dec();
			Game::<T>::put(game);

			log::trace!(target: LOG_TARGET, "Player {who:?} unregistered from game");

			Self::deposit_event(Event::<T>::Unregistered { who });

			Ok(())
		}
	}

	impl<T: Config> Pallet<T> {
		/// Returns the bytes an account signs for `msg`: the game's signing context followed by
		/// `msg`.
		pub fn account_signing_payload(msg: &[u8]) -> Vec<u8> {
			[&Self::signing_context()[..], msg].concat()
		}

		/// Check that `who` may sign up for the current game, as `account_sign_up` requires when
		/// `who` is an account.
		///
		/// Returns the player record when `who` already plays, so the caller does not read it
		/// again.
		fn check_sign_up_eligibility(
			who: &AccountOrPerson<T::AccountId>,
			account_sign_up: Option<AccountSignUp>,
		) -> Result<Option<Player>, Error<T>> {
			let maybe_player = Players::<T>::get(who);
			match account_sign_up {
				Some(AccountSignUp::LiteInvite) =>
					ensure!(maybe_player.is_none(), Error::<T>::UseInviteButAlreadyPlaying),
				// Only a lite invite or an alias makes a new or archived player an active player.
				Some(AccountSignUp::ActivePlayer) =>
					ensure!(maybe_player.is_some(), Error::<T>::NotActivePlayer),
				None => (),
			}
			match maybe_player.as_ref().map(|player| player.registration) {
				// The player must not be registered for the current game yet.
				Some(PlayerRegistration::Registered) => Err(Error::<T>::AlreadyRegistered),
				// A player unregisters from a game once and for all.
				Some(PlayerRegistration::Unregistered) => Err(Error::<T>::UnregisteredFromGame),
				Some(PlayerRegistration::NotRegistered) | None => Ok(maybe_player),
			}
		}

		/// Return the current game, if it is open for registration.
		fn require_open_game() -> Result<GameInfo<T::AccountId>, Error<T>> {
			let game = Game::<T>::get().ok_or(Error::<T>::NoGame)?;
			ensure!(
				T::UnixTime::now() < Duration::from_secs(game.registration_ends as u64),
				Error::<T>::NoRegistration
			);
			ensure!(
				matches!(game.state, GameState::Registration { .. }),
				Error::<T>::NoRegistration
			);
			Ok(game)
		}

		/// Checks that the shuffle and player_process phases are longer than
		/// [`Config::MinStepPhaseDuration`].
		pub(crate) fn validate_phase_durations(
			phases: &PhaseDurationValues,
		) -> Result<(), Error<T>> {
			let minimum = T::MinStepPhaseDuration::get();
			ensure!(phases.shuffle >= minimum, Error::<T>::PhaseTooShort);
			ensure!(phases.player_process >= minimum, Error::<T>::PhaseTooShort);
			Ok(())
		}

		/// The offchain worker budget. A metered step declares it as its weight.
		/// The block builder reserves it at inclusion. The refund releases the unused part.
		pub fn step_budget() -> Weight {
			OcwWeightBudget::from_normal_max::<T>().weight()
		}

		/// The declared weight of `end_registration`: the heavier of its two branches.
		pub fn end_registration_max_weight() -> Weight {
			<T as Config>::WeightInfo::end_registration_shuffle()
				.max(<T as Config>::WeightInfo::end_registration_cancel(MAX_GAME_AIRDROPS.into()))
		}

		/// A meter over the step budget with the call's own overhead already consumed. The refund
		/// therefore accounts for that overhead.
		fn step_meter() -> WeightMeter {
			let mut meter = WeightMeter::with_limit(Self::step_budget());
			meter.consume(<T as Config>::WeightInfo::game_step_base());
			meter
		}

		/// The post-dispatch info of a metered step: the consumed weight, no fee.
		fn step_post_info(meter: &WeightMeter) -> PostDispatchInfo {
			PostDispatchInfo { actual_weight: Some(meter.consumed()), pays_fee: Pays::No }
		}

		/// The step that is due on the current state, if any.
		pub fn next_step() -> Option<NextStep> {
			let Some(game) = Game::<T>::get() else {
				let scheduled = GameSchedules::<T>::decode_len().unwrap_or(0) > 0;
				return scheduled.then_some(NextStep::StartGame);
			};
			let now = T::UnixTime::now();
			match game.state {
				GameState::Registration { .. } => (now >=
					Duration::from_secs(game.registration_ends.into()))
				.then_some(NextStep::EndRegistration),
				GameState::Shuffle { .. } => Some(NextStep::AdvanceShuffle),
				GameState::Reporting { .. } => (now >=
					Duration::from_secs(game.report_ends.into()) ||
					(now >= Duration::from_secs(game.game_date.into()) &&
						game.pending_attendance == 0))
					.then_some(NextStep::EndReporting),
				GameState::PlayerProcess { .. } => Some(NextStep::ProcessPlayers),
				GameState::Cancelling { .. } => Some(NextStep::AdvanceCancelling),
			}
		}

		/// The call that runs `step`, for the offchain worker running on block `discriminator`.
		pub fn next_step_call(step: NextStep, discriminator: BlockNumberFor<T>) -> Call<T> {
			let game_index = GameIndex::<T>::get();
			match step {
				NextStep::StartGame => Call::start_game { discriminator },
				NextStep::EndRegistration => Call::end_registration { game_index, discriminator },
				NextStep::AdvanceShuffle => Call::advance_shuffle { game_index, discriminator },
				NextStep::EndReporting => Call::end_reporting { game_index, discriminator },
				NextStep::ProcessPlayers => Call::process_players { game_index, discriminator },
				NextStep::AdvanceCancelling =>
					Call::advance_cancelling { game_index, discriminator },
			}
		}

		/// Submits the next step call from the offchain worker.
		///
		/// While the game waits on something outside this pallet, the step is not submitted,
		/// otherwise a no-op transaction lands every block. Two states wait: the shuffle awaiting
		/// the score session while it can neither start the session nor be cancelled, and the
		/// player process while the credit buffers lack room for one player. The on-chain check
		/// stays in `authorize`. This is only spam avoidance.
		pub(crate) fn submit_next_step(block_number: BlockNumberFor<T>) {
			let Some(step) = Self::next_step() else { return };
			if Self::game_awaits() {
				return;
			}
			let call = Self::next_step_call(step, block_number);
			let name = call.get_call_name();
			submit_authorized::<T, _>(call, name, LOG_TARGET);
		}

		/// Whether the game waits on a condition outside this pallet, so that its next step would
		/// make no progress.
		///
		/// A shuffle in [`ShuffleStep::Step4AwaitSession`] waits while the score session is
		/// unavailable and the shuffle deadline has not passed.
		/// A player process in [`PlayerProcessStep::Step1ProcessPlayers`] waits while the credit
		/// buffer has less space than one player can need.
		fn game_awaits() -> bool {
			let Some(game) = Game::<T>::get() else { return false };
			match &game.state {
				GameState::Shuffle { step: ShuffleStep::Step4AwaitSession { .. } } =>
					!indiv_pallet_score::Pallet::<T>::can_start_attendance_report_session() &&
						T::UnixTime::now() <= Duration::from_secs(game.shuffle_deadline.into()),
				GameState::PlayerProcess {
					step: PlayerProcessStep::Step1ProcessPlayers { .. },
				} =>
					T::NftClaimCredits::remaining_capacity(game.index) <
						Self::max_credits_per_player(game.rounds.into(), game.max_group_size),
				_ => false,
			}
		}

		/// Validates a step call.
		///
		/// `source` must be local or in-block. `game_index`, when given, must be the current
		/// game. `expected` must be the due step. The tag is the step and the game index. The
		/// pool therefore holds one transaction per step per game at a time. A `start_game` call
		/// is tagged with the index the new game takes.
		pub(crate) fn authorize_step(
			source: TransactionSource,
			expected: NextStep,
			game_index: Option<GameIdx>,
		) -> TransactionValidityWithRefund {
			ensure!(
				matches!(source, TransactionSource::InBlock | TransactionSource::Local),
				AuthorizeInvalidity::TransactionNotLocal
			);
			let current = GameIndex::<T>::get();
			let tag_index = match game_index {
				Some(index) => {
					ensure!(index == current, AuthorizeInvalidity::WrongGame);
					index
				},
				None => current.saturating_add(1),
			};
			ensure!(Self::next_step() == Some(expected), AuthorizeInvalidity::NotDue);

			// One step is due per game at a time. The tag holds one transaction per step. At most
			// one game step therefore lands per block. Propagation is off because peers validate
			// gossiped transactions with a source of `External`, which this call rejects.
			let validity = ValidTransaction::with_tag_prefix("indiv-pallet-game")
				.and_provides((expected as u8, tag_index))
				.priority(tx_priority::PROTOCOL_LIVENESS)
				.longevity(TX_LONGEVITY)
				.propagate(false)
				.build()
				.expect("tag prefix is not empty; qed");
			Ok((validity, Weight::zero()))
		}

		/// The current game, which must be `game_index`.
		pub(crate) fn current_game(
			game_index: GameIdx,
		) -> Result<GameInfo<T::AccountId>, DispatchError> {
			ensure!(game_index == GameIndex::<T>::get(), Error::<T>::InvalidGameState);
			Game::<T>::get().ok_or(Error::<T>::NoGame.into())
		}

		/// Takes the first scheduled game and starts it.
		///
		/// The schedule is removed regardless if the game starts or not.
		/// A schedule that fails once, never succeeds later.
		pub(crate) fn start_next_game() {
			let mut schedules = GameSchedules::<T>::get();
			if schedules.is_empty() {
				return;
			}
			let schedule = schedules.remove(0);
			let _ = Self::new_game(&schedule).inspect_err(|e| {
				log::error!(
					target: LOG_TARGET,
					"Failed to start new game from schedule {e:?}",
				);
				Self::deposit_event(Event::<T>::GameScheduleDropped {
					game_play_time: schedule.game_play_time,
					error: *e,
				});
			});
			GameSchedules::<T>::put(schedules);
		}

		/// Moves a game out of registration. The game goes to the shuffle phase when the player
		/// count is acceptable, otherwise to cancellation. Returns the weight of the branch taken.
		pub(crate) fn end_registration_inner(mut game: GameInfo<T::AccountId>) -> Weight {
			let GameState::Registration { next_player_index } = game.state else {
				defensive!("indiv-pallet-game: game state is not registration");
				return Self::end_registration_max_weight();
			};
			let player_count = next_player_index;
			let group_setting =
				GroupsSetting { full_group_size: game.max_group_size, player_count };

			let weight = if group_setting.acceptable_player_count::<T>() {
				game.state =
					GameState::Shuffle { step: ShuffleStep::Step1Insert { last_iteration: None } };
				log::trace!(
					target: LOG_TARGET,
					"Game shuffle started, player count: {player_count:?}",
				);
				<T as Config>::WeightInfo::end_registration_shuffle()
			} else {
				Self::on_game_cancelled(&game, CancelReason::TooFewPlayers);
				game.state = GameState::Cancelling { step: CancellingStep::Step1DrainShuffle };
				log::trace!(
					target: LOG_TARGET,
					"Game cancelled due to unacceptable player count. player count: \
					{player_count:?}, max group size: {:?}",
					game.max_group_size,
				);
				<T as Config>::WeightInfo::end_registration_cancel(game.airdrops_scheduled.into())
			};
			Game::<T>::put(game);
			weight
		}

		/// Asserts every step call fits the offchain worker budget.
		fn integrity_test_steps() {
			type W<T> = <T as Config>::WeightInfo;
			let budget = OcwWeightBudget::from_normal_max::<T>();
			let authorize = W::<T>::authorize_game_step();
			budget.assert_fits("start_game", W::<T>::start_game().saturating_add(authorize));
			budget.assert_fits(
				"end_registration",
				Self::end_registration_max_weight().saturating_add(authorize),
			);
			budget.assert_fits("end_reporting", W::<T>::end_reporting().saturating_add(authorize));

			let max_rounds = T::MaxRounds::get();
			let max_airdrops = u32::from(MAX_GAME_AIRDROPS);
			let metered_overhead = W::<T>::game_step_base().saturating_add(authorize);
			let shuffle_item = W::<T>::shuffle_step_insert(max_rounds)
				.max(W::<T>::shuffle_step_retrieve(max_rounds))
				.max(W::<T>::shuffle_step_compute_weights(
					max_rounds.saturating_mul(T::MaxGroupSize::get()),
				))
				.max(W::<T>::shuffle_step_start_session());
			budget.assert_fits(
				"advance_shuffle",
				W::<T>::shuffles_base()
					.saturating_add(W::<T>::on_game_cancelled(max_airdrops))
					.saturating_add(shuffle_item)
					.saturating_add(metered_overhead),
			);
			budget.assert_fits(
				"process_players",
				W::<T>::player_process_step1()
					.saturating_add(W::<T>::player_process_step1_inner_loop(max_rounds))
					.max(
						W::<T>::player_process_step2()
							.saturating_add(W::<T>::player_process_step2_inner_loop()),
					)
					.saturating_add(metered_overhead),
			);
			budget.assert_fits(
				"advance_cancelling",
				W::<T>::process_cancelling()
					.saturating_add(
						W::<T>::process_cancelling_step_shuffle()
							.max(W::<T>::process_cancelling_step_player(max_rounds)),
					)
					.saturating_add(metered_overhead),
			);
		}

		/// Create a new game.
		///
		/// Parameters:
		/// - `schedule`: The schedule of the game.
		pub(crate) fn new_game(schedule: &GameScheduleOf<T>) -> DispatchResult {
			ensure!(!Game::<T>::exists(), Error::<T>::GameOngoing);

			let now = T::UnixTime::now();

			// The game must be set up before its own registration phase starts.
			let registration_starts = GameTimes::<T>::registration_start(schedule);
			let registration_ends = GameTimes::<T>::registration_end(schedule);
			let game_play_time = GameTimes::<T>::game_play_time(schedule);
			let report_ends = GameTimes::<T>::reporting_end(schedule);

			ensure!(
				now < Duration::from_secs(registration_starts as u64),
				Error::<T>::OutdatedGameSetup
			);
			ensure!(registration_ends < game_play_time, Error::<T>::InvalidGameSetup);
			ensure!(game_play_time < report_ends, Error::<T>::InvalidGameSetup);
			ensure!(schedule.rounds > 0, Error::<T>::InvalidGameSetup);
			ensure!(
				u32::from(schedule.rounds) <= T::MaxRounds::get(),
				Error::<T>::InvalidGameSetup
			);
			ensure!(schedule.max_group_size > T::MinGroupSize::get(), Error::<T>::InvalidGameSetup);
			ensure!(
				schedule.max_group_size <= T::MaxGroupSize::get(),
				Error::<T>::InvalidGameSetup
			);

			let index = GameIndex::<T>::mutate(|index| {
				*index = index.saturating_add(1);
				*index
			});
			let airdrops_scheduled = Self::try_schedule_airdrops(
				index,
				// The airdrop registrations open immediately, same as the game.
				now.as_secs(),
				game_play_time as u64,
				schedule,
			);
			Game::<T>::put(GameInfo {
				index,
				registration_ends,
				game_date: game_play_time,
				shuffle_deadline: GameTimes::<T>::shuffle_deadline(schedule),
				report_ends,
				state: GameState::Registration { next_player_index: 0 },
				max_group_size: schedule.max_group_size,
				rounds: schedule.rounds,
				pending_attendance: 0,
				airdrops_scheduled,
				tenure_claim_opens: game_play_time.saturating_sub(schedule.tenure_claim_window),
			});
			GameHistory::<T>::insert(index, game_play_time);

			log::trace!(
				target: LOG_TARGET,
				"New game, index: {index}"
			);

			Self::deposit_event(Event::NewGame {
				registration_ends,
				game_date: game_play_time,
				report_ends,
			});

			Ok(())
		}

		/// Deterministic `EventId` for the airdrop event at `airdrop_index` associated with
		/// `game_index`.
		///
		/// The event id is the base concatenated with the airdrop index and the game index BE
		/// encoded.
		///
		/// To discover the event ids of the current game: the game index and the number of
		/// scheduled airdrops (`airdrops_scheduled`, the events carry indices
		/// `0..airdrops_scheduled`) are available in the [`Game`] storage, and each successfully
		/// scheduled event also emits [`Event::AirdropScheduled`] with its `airdrop_index` and
		/// `event_id`.
		pub fn airdrop_event_id(game_index: GameIdx, airdrop_index: u8) -> AirdropEventId {
			let mut event_id = [0u8; 32];
			event_id[0..27].copy_from_slice(Self::airdrop_event_id_base().as_ref());
			event_id[27] = airdrop_index;
			event_id[28..32].copy_from_slice(&game_index.to_be_bytes());
			event_id
		}

		/// Best-effort schedule of the airdrop events for this game, one per entry in the
		/// schedule's `airdrops`. Returns the number of scheduled events; the events carry the
		/// airdrop indices `0..count`.
		///
		/// Every event opens registration at `registration_starts`, draws its winners at
		/// `game_play_time + draw_offset` and closes claims its own `claim_window` after its
		/// draw time. Claims only become possible once attendance is recorded (during the
		/// reporting phase at the earliest), so schedules must pick `draw_offset` and
		/// `claim_window` such that the window extends past the reporting phase.
		///
		/// Scheduling is best-effort and stops at the first failure: only the prefix of the
		/// schedule's airdrops up to (excluding) the failing one is scheduled.
		fn try_schedule_airdrops(
			game_index: GameIdx,
			registration_starts: u64,
			game_play_time: u64,
			schedule: &GameScheduleOf<T>,
		) -> u8 {
			let mut scheduled = 0u8;
			for (airdrop_index, airdrop) in schedule.airdrops.iter().enumerate() {
				// MAX_GAME_AIRDROPS is less than 256, so this cast is safe.
				let airdrop_index = airdrop_index as u8;
				let event_id = Self::airdrop_event_id(game_index, airdrop_index);
				let draw_time = game_play_time.saturating_add(airdrop.draw_offset as u64);
				let end_time = draw_time.saturating_add(airdrop.claim_window as u64);
				let info = AirdropEventInfo {
					product_name: Self::product_name(),
					prize: airdrop.prize.clone(),
					registration_starts,
					draw_time,
					end_time,
				};
				let res = frame_support::storage::with_storage_layer(|| {
					T::Airdrop::schedule(T::AirdropSource::get(), event_id, info)
				});
				match res {
					Ok(()) => {
						scheduled.saturating_inc();
						Self::deposit_event(Event::<T>::AirdropScheduled {
							game_index,
							airdrop_index,
							event_id,
						});
					},
					Err(error) => {
						log::warn!(
							target: LOG_TARGET,
							"airdrop {airdrop_index} schedule failed for game {game_index}: \
							{error:?}",
						);
						Self::deposit_event(Event::<T>::AirdropScheduleFailed {
							game_index,
							airdrop_index,
							error,
						});
						break;
					},
				}
			}
			scheduled
		}

		/// Called from every transition to `GameState::Cancelling`.
		/// * cancel the game's airdrop events (those that were scheduled).
		/// * deposit event.
		pub(crate) fn on_game_cancelled(game: &GameInfo<T::AccountId>, reason: CancelReason) {
			for airdrop_index in 0..game.airdrops_scheduled {
				let event_id = Self::airdrop_event_id(game.index, airdrop_index);
				T::Airdrop::cancel(event_id);
			}
			Self::deposit_event(Event::<T>::GameCancelled { game_index: game.index, reason });
		}

		/// **Warning**: Storage must be rollbacked on error.
		pub(crate) fn sign_up_inner(
			args: SignUpArgs<T::AccountId, T::AccountSignature, AirdropProofOf<T>>,
		) -> DispatchResult {
			let mut game = Self::require_open_game()?;
			let GameState::Registration { next_player_index } = &mut game.state else {
				// `require_open_game` checked the state. This guards against a later change.
				return Err(Error::<T>::NoRegistration.into());
			};

			let (who, account_sign_up, airdrops) = match args {
				SignUpArgs::Alias {
					who,
					identifier_key,
					statement_account,
					statement_account_signature,
					airdrops,
				} => {
					// We require the proof of ownership to prevent person from blocking other
					// player with account they don't own.
					let msg = (Self::proof_of_ownership_msg_base(), &who)
						.using_encoded(sp_io::hashing::blake2_256);
					ensure!(
						statement_account_signature
							.verify(&Self::account_signing_payload(&msg)[..], &statement_account),
						Error::<T>::InvalidStatementAccountSignature,
					);

					let prev_stmt_account = AliasToStmtAccount::<T>::get(who);
					if prev_stmt_account != Some(statement_account.clone()) {
						if let Some(prev_stmt_account) = prev_stmt_account {
							StmtAccountToAlias::<T>::remove(&prev_stmt_account);
							PlayerStatementLimitManager::<T>::revoke(&prev_stmt_account);
							Self::deposit_event(Event::<T>::StmtUsageRemoved {
								who: prev_stmt_account.into(),
							});
						}

						// We prevent any overlap between statement accounts and player.
						ensure!(
							!StmtAccountToAlias::<T>::contains_key(&statement_account) &&
								!Players::<T>::contains_key(AccountOrPerson::Account(
									statement_account.clone()
								)) && !ArchivedPlayers::<T>::contains_key(AccountOrPerson::Account(
								statement_account.clone()
							)),
							Error::<T>::StatementAccountAlreadyInUse,
						);

						StmtAccountToAlias::<T>::insert(&statement_account, who);
						AliasToStmtAccount::<T>::insert(who, &statement_account);
						PlayerStatementLimitManager::<T>::grant(&statement_account);
					}
					CommunicationIdentifiers::<T>::insert(&statement_account, identifier_key);

					(AccountOrPerson::Person(who), None, airdrops)
				},
				SignUpArgs::Account { who, identifier_key, sign_up, airdrops } => {
					// We prevent any overlap between statement accounts and player.
					ensure!(
						!StmtAccountToAlias::<T>::contains_key(&who),
						Error::<T>::StatementAccountAlreadyInUse,
					);
					CommunicationIdentifiers::<T>::insert(&who, identifier_key);

					(AccountOrPerson::Account(who.clone()), Some(sign_up), airdrops)
				},
			};

			let maybe_player = Self::check_sign_up_eligibility(&who, account_sign_up)?;
			let already_playing = maybe_player.is_some();

			let maybe_archived = ArchivedPlayers::<T>::take(&who);

			// Onboard the player in indiv_pallet_score.
			if maybe_archived.is_none() && !already_playing {
				match &who {
					AccountOrPerson::Account(account) => {
						indiv_pallet_score::Pallet::<T>::onboard_for_recognition(account)?;
					},
					AccountOrPerson::Person(person) => {
						indiv_pallet_score::Pallet::<T>::onboard_externally_recognized(person)?;
					},
				}
			}

			let (first_game, credibility) = match (maybe_player, &who) {
				(Some(player), _) => (player.first_game, player.credibility),
				// `check_sign_up_eligibility` lets an account that is not an active player sign up
				// only with a lite invite.
				(None, AccountOrPerson::Account(_)) => (game.index, PlayerCredibility::Invited),
				(None, AccountOrPerson::Person(_)) => {
					let first_game =
						maybe_archived.map(|player| player.first_game()).unwrap_or(game.index);
					(first_game, PlayerCredibility::Recognized)
				},
			};

			Players::<T>::insert(
				&who,
				Player {
					first_game,
					registration: PlayerRegistration::Registered,
					sent_report: false,
					early_attendance_enactment: None,
					yes_person: 0,
					no_not_person: 0,
					expected_max_vote_weight: 0,
					vote_weight: 0,
					credibility,
				},
			);

			Self::register_for_airdrop(airdrops, &who, game.airdrops_scheduled, game.index)?;

			// An account-identified player gets allowance when signed up
			if !already_playing {
				if let Some(account) = who.account() {
					PlayerStatementLimitManager::<T>::grant(account);
				}
			}

			next_player_index.saturating_inc();
			Game::<T>::put(game);

			Self::deposit_event(Event::<T>::SignedUp { who: who.clone() });

			log::trace!(
				target: LOG_TARGET,
				"Player {who:?} registered for game",
			);

			Ok(())
		}

		// Registers the player into every scheduled airdrop event, one entry per event in
		// airdrop-index order, return error on the first failure.
		fn register_for_airdrop(
			airdrops: Option<AirdropVrfs<AirdropProofOf<T>>>,
			who: &AccountOrPerson<T::AccountId>,
			airdrops_scheduled: u8,
			game_index: GameIdx,
		) -> DispatchResult {
			let Some(airdrops) = airdrops else {
				return Ok(());
			};

			let recognition = indiv_pallet_score::Participants::<T>::get(who)
				.defensive_proof("pallet-game: registering account must be a participant")
				.map(|p| p.recognition);
			let recognized = recognition.as_ref().is_some_and(Recognition::is_recognized);
			// A newly recognized player may supply either variant. See the module documentation.
			let newly_recognized =
				matches!(recognition, Some(Recognition::Recognized { newly_recognized: true, .. }));
			ensure!(
				airdrops.count() == usize::from(airdrops_scheduled),
				Error::<T>::InvalidAirdropVrfCount
			);
			match airdrops {
				AirdropVrfs::Account(vrfs) => {
					ensure!(
						!recognized || newly_recognized,
						Error::<T>::InvalidAirdropVrfVariantForRecognition
					);
					let AccountOrPerson::Account(acct) = who else {
						return Err(Error::<T>::InvalidAirdropVrfVariantForAccount.into());
					};
					for (airdrop_index, sig) in vrfs.into_iter().enumerate() {
						let event_id = Self::airdrop_event_id(game_index, airdrop_index as u8);
						T::Airdrop::participate_with_account(acct.clone(), event_id, sig)?;
					}
				},
				AirdropVrfs::Alias { proofs, ring_index, revision } => {
					ensure!(recognized, Error::<T>::InvalidAirdropVrfVariantForRecognition);
					let participant_origin = into_registration_entry(who.clone());
					for (airdrop_index, proof) in proofs.into_iter().enumerate() {
						let event_id = Self::airdrop_event_id(game_index, airdrop_index as u8);
						T::Airdrop::participate_with_alias(
							event_id,
							participant_origin.clone(),
							proof,
							ring_index,
							revision,
						)?;
					}
				},
			}
			Ok(())
		}

		/// Writes into `ShuffleRecognized` and `ShuffleNotRecognized`.
		/// Update the `last_player_key` to the inserted player.
		/// Update the `pending_attendance` for the game when a registered player is inserted.
		pub(crate) fn shuffle_step_insert(
			last_player_key: &mut Option<AccountOrPerson<T::AccountId>>,
			pending_attendance: &mut u32,
			rounds: u8,
			parent_hash: &T::Hash,
		) -> StepResult {
			let next_player = last_player_key
				.clone()
				.map(Players::<T>::iter_from_key)
				.unwrap_or_else(Players::<T>::iter)
				.next();

			let Some((player_id, player_info)) = next_player else {
				// No more players to shuffle.
				return StepResult::Finished;
			};

			// Ideally we should iterate on registered players only, or at least refund the weight
			// when skipping this part.
			if player_info.is_registered() {
				*pending_attendance = pending_attendance.saturating_add(1);

				let player_recognized_as_person =
					indiv_pallet_score::Pallet::<T>::reached_personhood(&player_id);

				// Snapshot the player's vote weight so it stays consistent across the
				// reporting phase even if their personhood changes mid-game (e.g. via
				// early attendance enactment).
				let vote_weight = if player_recognized_as_person {
					T::PeopleVoteWeight::get()
				} else {
					T::CandidateVoteWeight::get()
				};
				Players::<T>::mutate(&player_id, |maybe_player| {
					if let Some(player) = maybe_player.as_mut() {
						player.vote_weight = vote_weight;
					} else {
						defensive!("indiv-pallet-game: player should exist");
					}
				});

				for round in 0..rounds {
					let hash = sp_io::hashing::blake2_256(
						(&parent_hash, &player_id, round).encode().as_ref(),
					);

					if player_recognized_as_person {
						ShuffleRecognized::<T>::insert(round, hash, &player_id);
					} else {
						ShuffleNotRecognized::<T>::insert(round, hash, &player_id);
					}

					log::trace!(target: LOG_TARGET, "Shuffle: 1 player inserted in round {round}");
				}
			}

			*last_player_key = Some(player_id.clone());

			StepResult::Continue
		}

		/// Reads from and writes to `PlayerToIndex`, `IndexToPlayer`, `ShuffleRecognized` and
		/// `ShuffleNotRecognized`.
		/// Update the `next_player_index` to the next index if one is processed.
		/// Update the `phase` from [`ShuffleRetrievePhase::Recognized`] to
		/// [`ShuffleRetrievePhase::NotRecognized`] when the recognized population is exhausted.
		/// Update the `resume_cursors` to the last drained key for each round, to optimize the
		/// retrieval of the next player.
		///
		/// `resume_cursors` **MUST** be passed with one entry per round (all initially `None`).
		// `resume_cursors` is a pure optimization cache: it lets each step resume draining right
		// after the previous key instead of iterating from the beginning of the trie prefix, which
		// would require skipping over all the keys already removed (and still buffered in the
		// overlay) this block.
		pub(crate) fn shuffle_step_retrieve(
			next_player_index: &mut PlayerIndex,
			phase: &mut ShuffleRetrievePhase,
			resume_cursors: &mut [Option<ShufflePositionKey>],
			rounds: u8,
		) -> StepResult {
			for round in 0..rounds {
				let last_key = resume_cursors.get(usize::from(round)).copied().flatten();

				// Resuming after the last key drained.
				let player_iter = match (&*phase, last_key) {
					(ShuffleRetrievePhase::NotRecognized { .. }, Some(key)) =>
						ShuffleNotRecognized::<T>::iter_prefix_from(
							round,
							ShuffleNotRecognized::<T>::hashed_key_for(round, key),
						),
					(ShuffleRetrievePhase::NotRecognized { .. }, None) =>
						ShuffleNotRecognized::<T>::iter_prefix(round),
					(ShuffleRetrievePhase::Recognized, Some(key)) =>
						ShuffleRecognized::<T>::iter_prefix_from(
							round,
							ShuffleRecognized::<T>::hashed_key_for(round, key),
						),
					(ShuffleRetrievePhase::Recognized, None) =>
						ShuffleRecognized::<T>::iter_prefix(round),
				};

				// Drain the next entry.
				let next_player = player_iter.drain().next();

				let Some((hash, player_id)) = next_player else {
					// One iteration is done, reset the cache.
					resume_cursors.iter_mut().for_each(|key| *key = None);
					match phase {
						// Not-recognized phase drained. All is done.
						ShuffleRetrievePhase::NotRecognized { .. } => return StepResult::Finished,
						// Recognized phase drained. Transition to the not-recognized phase.
						// `next_player_index` is exactly the number of recognized players.
						ShuffleRetrievePhase::Recognized => {
							*phase = ShuffleRetrievePhase::NotRecognized {
								recognized_count: *next_player_index,
							};
							return StepResult::Continue;
						},
					}
				};

				// Cache the drained key to resume after it on the next step.
				if let Some(cached) = resume_cursors.get_mut(usize::from(round)) {
					*cached = Some(hash);
				} else {
					defensive!("indiv-pallet-game: resume_cursors should have one entry per round");
				}

				let mut indices = PlayerToIndex::<T>::get(&player_id).unwrap_or_else(|| {
					let mut indices = BoundedVec::default();
					indices.bounded_resize(usize::from(rounds), 0);
					indices
				});
				if let Some(index) = indices.get_mut(usize::from(round)).defensive_proof(
					"indiv-pallet-game: indices are initialized with length = rounds",
				) {
					*index = *next_player_index;
				}
				PlayerToIndex::<T>::insert(&player_id, &indices);
				IndexToPlayer::<T>::insert((round, *next_player_index), &player_id);

				log::trace!(target: LOG_TARGET, "Shuffle: player {player_id:?}, indices: {indices:?}");
			}

			*next_player_index = next_player_index.saturating_add(1);

			StepResult::Continue
		}

		/// Compute the exact `expected_max_vote_weight` for one registered player by summing
		/// the personhood-derived vote weights of all their co-players across every round.
		pub(crate) fn shuffle_step_compute_weights(
			last_iteration: &mut Option<AccountOrPerson<T::AccountId>>,
			rounds: u8,
			player_count: u32,
			recognized_count: u32,
			full_group_size: u32,
		) -> StepResult {
			let mut remaining_players = match last_iteration.clone() {
				None => PlayerToIndex::<T>::iter(),
				Some(last) => PlayerToIndex::<T>::iter_from_key(last),
			};

			let Some((player_id, round_indices)) = remaining_players.next() else {
				return StepResult::Finished;
			};

			let groups_setting = GroupsSetting { full_group_size, player_count };
			let people_vote_weight = u32::from(T::PeopleVoteWeight::get());
			let candidate_vote_weight = u32::from(T::CandidateVoteWeight::get());
			let mut total_weight: u32 = 0;

			for round in 0..rounds {
				let Some(&player_idx) = round_indices
					.get(usize::from(round))
					.defensive_proof("indiv-pallet-game: round_indices have one entry per round")
				else {
					continue;
				};

				let group_index = groups_setting.group_index_from_player_index(player_idx);
				for member_idx in groups_setting.group_members(group_index) {
					// Skip because a player does not vote on themselves at report time
					if member_idx == player_idx {
						continue;
					}
					// Recognized players occupy indices `[0, recognized_count-1]` in every round,
					// so we can determine the vote weight of a member by their index alone.
					let member_weight = if member_idx < recognized_count {
						people_vote_weight
					} else {
						candidate_vote_weight
					};
					total_weight = total_weight.saturating_add(member_weight);
				}
			}

			let expected_max_vote_weight: u16 = total_weight.try_into().unwrap_or(u16::MAX);

			Players::<T>::mutate(&player_id, |maybe_player| {
				if let Some(player) = maybe_player.as_mut() {
					player.expected_max_vote_weight = expected_max_vote_weight;
				} else {
					defensive!("indiv-pallet-game: player should exist");
				}
			});

			log::trace!(
				target: LOG_TARGET,
				"Shuffle: expected weight for {player_id:?} is {expected_max_vote_weight}",
			);

			*last_iteration = Some(player_id);

			StepResult::Continue
		}

		/// Shuffle the players for the game given the available weight.
		/// Arguments:
		/// - `weight_meter`: The available weight.
		/// - `game`: The current game; caller must guarantee its state is `Shuffle`.
		pub(crate) fn shuffles(weight_meter: &mut WeightMeter, mut game: GameInfo<T::AccountId>) {
			let base_weight = <T as Config>::WeightInfo::shuffles_base().saturating_add(
				<T as Config>::WeightInfo::on_game_cancelled(game.airdrops_scheduled.into()),
			);
			if weight_meter.try_consume(base_weight).is_err() {
				return;
			}

			let GameState::Shuffle { ref mut step } = game.state else {
				defensive!("game state is not shuffle");
				return;
			};

			let now = T::UnixTime::now();
			if now > Duration::from_secs(game.shuffle_deadline.into()) {
				// The configured phases leave no room for the steps this shuffle needs, so this is
				// an error introduced by an operator (who configured the pallet).
				log::error!(
					target: LOG_TARGET,
					"game {}: shuffle deadline {} passed at {}, the shuffle phase is too short",
					game.index,
					game.shuffle_deadline,
					now.as_secs(),
				);
				Self::on_game_cancelled(&game, CancelReason::ShuffleDeadlineMissed);
				game.state = GameState::Cancelling { step: CancellingStep::Step1DrainShuffle };
				Game::<T>::put(game);
				return;
			}

			let parent_hash = frame_system::Pallet::<T>::parent_hash();

			// Per-round cache of the last drained key, used by `shuffle_step_retrieve` to resume
			// iteration. Only meaningful within this single `shuffles` invocation.
			let mut resume_cursors = vec![None; usize::from(game.rounds)];

			for _ in 0..OP_UPPER_BOUND {
				match step {
					ShuffleStep::Step1Insert { ref mut last_iteration } => {
						if weight_meter
							.try_consume(<T as Config>::WeightInfo::shuffle_step_insert(
								game.rounds.into(),
							))
							.is_err()
						{
							break;
						}

						let step_result = Self::shuffle_step_insert(
							last_iteration,
							&mut game.pending_attendance,
							game.rounds,
							&parent_hash,
						);

						match step_result {
							StepResult::Finished => {
								*step = ShuffleStep::Step2Retrieve {
									next_player_index: 0,
									phase: ShuffleRetrievePhase::Recognized,
								};
							},
							StepResult::Continue => {},
						}
					},
					ShuffleStep::Step2Retrieve { ref mut next_player_index, ref mut phase } => {
						if weight_meter
							.try_consume(<T as Config>::WeightInfo::shuffle_step_retrieve(
								game.rounds.into(),
							))
							.is_err()
						{
							break;
						}

						let step_result = Self::shuffle_step_retrieve(
							next_player_index,
							phase,
							&mut resume_cursors,
							game.rounds,
						);

						match step_result {
							StepResult::Finished => {
								// Retrieve reports `Finished` after the not-recognized phase,
								// so `recognized_count` is available.
								let recognized_count = match phase {
									ShuffleRetrievePhase::NotRecognized { recognized_count } =>
										*recognized_count,
									ShuffleRetrievePhase::Recognized => {
										defensive!(
											"indiv-pallet-game: retrieve finished before the \
											recognized phase completed"
										);
										*next_player_index
									},
								};
								*step = ShuffleStep::Step3ComputeWeights {
									last_iteration: None,
									player_count: *next_player_index,
									recognized_count,
								};
							},
							StepResult::Continue => {},
						}
					},
					ShuffleStep::Step3ComputeWeights {
						ref mut last_iteration,
						player_count,
						recognized_count,
					} => {
						if weight_meter
							.try_consume(<T as Config>::WeightInfo::shuffle_step_compute_weights(
								// Per-call cost scales with the inner iterations
								// `rounds * (group_size - 1)`; charge `rounds * max_group_size` as
								// a tight upper bound (a single component avoids the n*r
								// interaction that a separable `f(n, r)` weight cannot
								// model).
								u32::from(game.rounds).saturating_mul(game.max_group_size),
							))
							.is_err()
						{
							break;
						}

						let step_result = Self::shuffle_step_compute_weights(
							last_iteration,
							game.rounds,
							*player_count,
							*recognized_count,
							game.max_group_size,
						);

						match step_result {
							StepResult::Finished => {
								*step =
									ShuffleStep::Step4AwaitSession { player_count: *player_count };
							},
							StepResult::Continue => {},
						}
					},
					ShuffleStep::Step4AwaitSession { player_count } => {
						if weight_meter
							.try_consume(<T as Config>::WeightInfo::shuffle_step_start_session())
							.is_err()
						{
							break;
						}

						if !indiv_pallet_score::Pallet::<T>::can_start_attendance_report_session() {
							break;
						}
						let Ok(()) =
							indiv_pallet_score::Pallet::<T>::start_attendance_report_session()
						else {
							defensive!(
								"indiv-pallet-game: could not start attendance report \
								session, but was validated beforehand"
							);
							break;
						};
						game.state = GameState::Reporting { player_count: *player_count };
						log::trace!(target: LOG_TARGET, "Game is now in reporting phase");
						break;
					},
				}
			}

			Game::<T>::put(game);
		}

		/// Ends the reporting phase once the deadline has passed or every attendance is settled.
		pub(crate) fn end_reporting_inner(mut game: GameInfo<T::AccountId>) {
			let GameState::Reporting { player_count } = game.state else {
				defensive!("indiv-pallet-game: game state is not reporting phase");
				return;
			};

			// Reporting ends when the window closes, or earlier once the game has started and
			// every registered player's attendance is settled.
			let now = T::UnixTime::now().as_secs();
			let window_closed = now >= u64::from(game.report_ends);
			let settled_early = now >= u64::from(game.game_date) && game.pending_attendance == 0;
			if !window_closed && !settled_early {
				return;
			}

			game.state = GameState::PlayerProcess {
				step: PlayerProcessStep::Step1ProcessPlayers { last_iteration: None, player_count },
			};
			Game::<T>::put(game);
		}

		/// Attempt to enact the attendance of a player early.
		///
		/// This is a no-op if the player does not exist, has already been early-enacted,
		/// or if their attendance is still pending. Reads and writes `Game` storage
		/// directly.
		///
		/// Returns `true` if the full enactment path ran (attendance was applied and the
		/// result cached on the player), `false` for every early-bail case. Claim credit
		/// materialization is *not* done here: it is deferred to
		/// `process_player_attendance_outcome` so `report`'s weight stays linear.
		pub(crate) fn try_early_attendance_enactment(
			player_id: &AccountOrPerson<T::AccountId>,
		) -> bool {
			let Some(player) = Players::<T>::get(player_id) else { return false };
			if player.early_attendance_enactment.is_some() {
				return false;
			}
			let Some(mut game) = Game::<T>::get() else {
				defensive!("indiv-pallet-game: game should exist");
				return false;
			};
			let attendance = match Self::determine_attendance(&player) {
				AttendanceStatus::Attended => true,
				AttendanceStatus::NotAttended => false,
				AttendanceStatus::Pending => return false,
			};

			let GameState::Reporting { .. } = game.state else {
				defensive!("indiv-pallet-game: early enactment outside reporting phase");
				return false;
			};

			let result = Self::apply_attendance(
				player_id,
				attendance,
				player.is_registered(),
				game.index,
				&mut game.pending_attendance,
			);

			Game::<T>::put(game);

			// Cache the result on the player so `player_process_step1` can reuse it instead
			// of calling the score pallet a second time.
			Players::<T>::mutate(player_id, |maybe_player| {
				if let Some(player) = maybe_player.as_mut() {
					player.early_attendance_enactment = Some(result);
				} else {
					defensive!("indiv-pallet-game: player should exist");
				}
			});

			log::trace!(
				target: LOG_TARGET,
				"Player {player_id:?} early-enacted, attendance: {attendance}",
			);

			true
		}

		/// Apply the attendance of `player_id` to `indiv_pallet_score`, record the
		/// attendance if any, update `game_pending_attendance` for registered players,
		/// and return the [`EarlyAttendanceEnactment`] the caller needs to continue
		/// processing.
		pub(crate) fn apply_attendance(
			player_id: &AccountOrPerson<T::AccountId>,
			attendance: bool,
			registered: bool,
			game_index: GameIdx,
			game_pending_attendance: &mut u32,
		) -> EarlyAttendanceEnactment {
			let res =
				indiv_pallet_score::Pallet::<T>::set_attendance(player_id, attendance, game_index);
			defensive_assert!(res.is_ok(), "player is registered in pallet score");
			if attendance {
				Self::note_attendance(game_index, player_id);
			}

			let (externally_recognized, zero_score) = if let Ok(participant) = res {
				(participant.recognition.is_externally_recognized(), participant.score == 0)
			} else {
				defensive!("player is registered in pallet score");
				(false, false)
			};

			// Only registered players contribute to `game_pending_attendance`:
			// non-registered holdovers were never counted at shuffle time.
			if registered {
				*game_pending_attendance = game_pending_attendance.saturating_sub(1);
			}

			let disposition = if externally_recognized && (zero_score || !attendance) {
				// Externally-recognized players cannot be kicked because their personhood
				// was established elsewhere.
				PlayerDisposition::ArchiveUnkickable
			} else if zero_score {
				PlayerDisposition::ArchiveKickable
			} else {
				PlayerDisposition::Keep
			};

			EarlyAttendanceEnactment { attendance, disposition }
		}

		/// Determine the attendance status of a player given a partial vote state.
		pub(crate) fn determine_attendance(player: &Player) -> AttendanceStatus {
			if !player.is_registered() {
				return AttendanceStatus::NotAttended;
			}

			let expected_max_weight = player.expected_max_vote_weight as u32;

			let yes = player.yes_person as u32;
			let no = player.no_not_person as u32;
			let received = yes.saturating_add(no);
			let remaining = expected_max_weight.saturating_sub(received);

			// Best case for the player (all remaining votes are `Person`): if the
			// attendance vote still fails, the player cannot attend regardless of future
			// reports.
			let best_case_yes = yes.saturating_add(remaining);
			if best_case_yes.saturating_sub(1) < no {
				return AttendanceStatus::NotAttended;
			}

			// Worst case for the player (all remaining votes are `NotPerson`): if the
			// attendance vote still passes and the player already sent their report, they
			// are definitely attending.
			if player.sent_report {
				let worst_case_no = no.saturating_add(remaining);
				if yes.saturating_sub(1) >= worst_case_no {
					return AttendanceStatus::Attended;
				}
			}

			AttendanceStatus::Pending
		}

		/// Process one player's attendance outcome and advance the storage iterator.
		///
		/// Side effects:
		/// - May call into `indiv_pallet_score::Pallet::set_attendance`.
		/// - Routes attendance NFT claim credits, settles the player's tenure claim, and archives
		///   or resets player state.
		/// - Updates `last_iteration` and returns the next item from `iterator`.
		/// - Adds the number of NFT claim credits recorded for this player to `credits_awarded`, so
		///   the caller can debit the block capacity it reserved.
		pub(crate) fn process_player_attendance_outcome(
			game_index: GameIdx,
			rounds: u8,
			max_group_size: u32,
			pending_attendance: &mut u32,
			player_count: u32,
			last_iteration: &mut Option<AccountOrPerson<T::AccountId>>,
			next_player: (AccountOrPerson<T::AccountId>, Player),
			iterator: &mut impl Iterator<Item = (AccountOrPerson<T::AccountId>, Player)>,
			award_time: u32,
			credits_awarded: &mut u32,
		) -> Option<(AccountOrPerson<T::AccountId>, Player)> {
			let (player_id, player) = next_player;

			let EarlyAttendanceEnactment { attendance, disposition } =
				if let Some(cached) = player.early_attendance_enactment {
					cached
				} else {
					let half_plus_one = player.yes_person.saturating_sub(1) >= player.no_not_person;
					let attendance = player.is_registered() && player.sent_report && half_plus_one;

					Self::apply_attendance(
						&player_id,
						attendance,
						player.is_registered(),
						game_index,
						pending_attendance,
					)
				};

			// `report` defers NFT claim credit materialization to here so its weight stays linear
			// in `(e, n)` rather than `O(e · n)`. An attendee earns one credit per group
			// co-member in every round played; a non-attendee earns none, and unearned
			// credits were never awarded, so there is nothing to undo.
			if attendance {
				*credits_awarded =
					credits_awarded.saturating_add(T::NftClaimCredits::award_attendance_credits(
						game_index,
						rounds,
						max_group_size,
						player_count,
						&player_id,
						award_time,
					));
			}
			// A non-attendee can still receive tenure credits, so every player settles.
			let attendance_outcome =
				if attendance { Attendance::Attended } else { Attendance::Absent };
			*credits_awarded = credits_awarded.saturating_add(Self::settle_tenure_claim(
				game_index,
				&player_id,
				attendance_outcome,
				award_time,
			));

			let archived_player = match disposition {
				PlayerDisposition::ArchiveKickable => Some(ArchivedPlayer::Kickable {
					first_game: player.first_game,
					archived_since: frame_system::Pallet::<T>::block_number(),
				}),
				PlayerDisposition::ArchiveUnkickable =>
					Some(ArchivedPlayer::Unkickable { first_game: player.first_game }),
				PlayerDisposition::Keep => None,
			};

			if let Some(archived_player) = archived_player {
				let stmt_account = match &player_id {
					AccountOrPerson::Person(alias) => AliasToStmtAccount::<T>::take(alias)
						.defensive_proof(
							"indiv-pallet-game: alias player must have a statement account",
						)
						.inspect(|stmt_account| StmtAccountToAlias::<T>::remove(stmt_account)),
					AccountOrPerson::Account(account) => Some(account.clone()),
				};

				if let Some(stmt_account) = stmt_account {
					PlayerStatementLimitManager::<T>::revoke(&stmt_account);
					Self::deposit_event(Event::<T>::StmtUsageRemoved { who: stmt_account.into() });
				}

				Players::<T>::remove(&player_id);
				ArchivedPlayers::<T>::insert(&player_id, archived_player);
			} else {
				PlayerStatementLimitManager::<T>::move_to_next(&player_id);
				Players::<T>::insert(
					&player_id,
					Player {
						first_game: player.first_game,
						registration: PlayerRegistration::NotRegistered,
						sent_report: false,
						early_attendance_enactment: None,
						yes_person: 0,
						no_not_person: 0,
						expected_max_vote_weight: 0,
						vote_weight: 0,
						credibility: player.credibility,
					},
				);
			}

			log::trace!(
				target: LOG_TARGET,
				"Player {player_id:?} processed, attendance: {attendance}",
			);

			*last_iteration = Some(player_id);
			iterator.next()
		}

		pub(crate) fn player_process_step1(weight_meter: &mut WeightMeter) {
			if weight_meter
				.try_consume(<T as Config>::WeightInfo::player_process_step1())
				.is_err()
			{
				return;
			}

			let Some(mut game) = Game::<T>::get() else {
				defensive!("game should exist while processing players");
				return;
			};

			let GameState::PlayerProcess {
				step:
					PlayerProcessStep::Step1ProcessPlayers { ref mut last_iteration, player_count },
			} = game.state
			else {
				defensive!("game state is not process player");
				return;
			};

			if last_iteration.is_none() {
				PlayerStatementLimitManager::<T>::stage_next();
			}

			let mut iterator = match last_iteration.clone() {
				None => Players::<T>::iter(),
				Some(last) => Players::<T>::iter_from_key(last),
			};

			let per_player_weight =
				<T as Config>::WeightInfo::player_process_step1_inner_loop(game.rounds as u32);
			let award_time = T::UnixTime::now().as_secs() as u32;
			// A player's backfill cannot be split across blocks, so a player is only processed
			// while its worst case still fits what the credit buffers can hold and no credit ever
			// has to be dropped. The remaining players are processed in a later block, by which
			// time a committed tree has freed a buffer. Only the credits really awarded are
			// debited, so players that award nothing (most non-attendees) or less than their worst
			// case (credits already awarded during reporting or by the tenure claim) do not shorten
			// the block.
			let max_credits_per_player =
				Self::max_credits_per_player(game.rounds.into(), game.max_group_size);
			let mut credit_capacity = T::NftClaimCredits::remaining_capacity(game.index);
			let mut next_player = iterator.next();

			for _ in 0..OP_UPPER_BOUND {
				let Some(next_player_to_process) = next_player.take() else { break };
				if credit_capacity < max_credits_per_player {
					Game::<T>::put(game);
					return;
				}
				if weight_meter.try_consume(per_player_weight).is_err() {
					Game::<T>::put(game);
					return;
				}

				let mut credits_awarded = 0;
				next_player = Self::process_player_attendance_outcome(
					game.index,
					game.rounds,
					game.max_group_size,
					&mut game.pending_attendance,
					player_count,
					last_iteration,
					next_player_to_process,
					&mut iterator,
					award_time,
					&mut credits_awarded,
				);
				credit_capacity = credit_capacity.saturating_sub(credits_awarded);
			}

			if next_player.is_none() {
				let _ = indiv_pallet_score::Pallet::<T>::end_attendance_report_session()
					.defensive_proof(
						"indiv-pallet-game: session was started before the process players phase",
					);

				PlayerStatementLimitManager::<T>::apply_next();

				game.state =
					GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices };
			}
			Game::<T>::put(game);
		}

		/// The chunks of weight `chunk_weight` that `weight_meter` can pay for, at most
		/// [`OP_UPPER_BOUND`].
		///
		/// The count sizes the limit of one `clear` per map. A storage `clear` does not support
		/// its cursor argument: a second `clear` of a map in the same block starts at the first
		/// key again, so a loop of clears with a cursor does not advance.
		pub(crate) fn affordable_chunks(weight_meter: &WeightMeter, chunk_weight: Weight) -> u32 {
			weight_meter
				.remaining()
				.checked_div_per_component(&chunk_weight)
				.map_or(OP_UPPER_BOUND, |chunks| {
					u32::try_from(chunks).unwrap_or(u32::MAX).min(OP_UPPER_BOUND)
				})
		}

		/// Clears up to `chunks` chunks of [`PLAYER_PROCESS_STEP2_CHUNK`] entries from each
		/// per-game index <-> player map and from the game's [`AwardedNftClaimCredits`].
		///
		/// Call it at most once per block. A second call in the same block walks the same keys
		/// again, so continue a [`StepResult::Continue`] in a later block.
		///
		/// The awarded-credit slots go with the maps, being positions in groups only those maps
		/// resolve. Step 1 has finished the attendance backfill by now, so no award can name
		/// this game again and the slots have no reader left.
		pub(crate) fn clear_index_chunks(game_index: GameIdx, chunks: u32) -> ChunkedClear {
			let limit = chunks.saturating_mul(PLAYER_PROCESS_STEP2_CHUNK);
			ChunkedClear::from_removals(
				&[
					IndexToPlayer::<T>::clear(limit, None),
					PlayerToIndex::<T>::clear(limit, None),
					T::NftClaimCredits::clear_game_credits(game_index, limit),
				],
				PLAYER_PROCESS_STEP2_CHUNK,
				chunks,
			)
		}

		pub(crate) fn player_process_step2(weight_meter: &mut WeightMeter) {
			if weight_meter
				.try_consume(<T as Config>::WeightInfo::player_process_step2())
				.is_err()
			{
				return;
			}

			let Some(game) = Game::<T>::get() else {
				defensive!("indiv-pallet-game: game should exist while processing players");
				return;
			};

			let GameState::PlayerProcess { step: PlayerProcessStep::Step2ClearIndices } =
				game.state
			else {
				defensive!("indiv-pallet-game: game state is not process player step 2");
				return;
			};

			let chunk_weight = <T as Config>::WeightInfo::player_process_step2_inner_loop();
			let affordable = Self::affordable_chunks(weight_meter, chunk_weight);
			if affordable == 0 {
				return;
			}
			let cleared = Self::clear_index_chunks(game.index, affordable);
			weight_meter.consume(chunk_weight.saturating_mul(cleared.chunks.into()));

			// A later call continues while a map still holds entries.
			if cleared.result == StepResult::Continue {
				return;
			}

			Self::deposit_event(Event::<T>::GameEnded { index: game.index });
			Game::<T>::kill();
		}

		/// Process the cancelling of the game, one single step, return true if finished.
		pub(crate) fn process_cancelling_step_player(
			game_index: GameIdx,
			last_iteration: &mut Option<AccountOrPerson<T::AccountId>>,
			rounds: u8,
		) -> bool {
			let mut iterator = match last_iteration {
				None => Players::<T>::iter(),
				Some(last) => Players::<T>::iter_from_key(last),
			};

			if let Some((player_id, player)) = iterator.next() {
				// Reset the player info.
				Players::<T>::insert(
					&player_id,
					Player {
						first_game: player.first_game,
						registration: PlayerRegistration::NotRegistered,
						sent_report: false,
						early_attendance_enactment: None,
						yes_person: 0,
						no_not_person: 0,
						expected_max_vote_weight: 0,
						vote_weight: 0,
						credibility: player.credibility,
					},
				);

				// The credit mask names group positions, so it is only readable through the
				// index maps and goes with them.
				T::NftClaimCredits::forget_player_credits(game_index, &player_id);
				TenureClaims::<T>::remove(&player_id);

				// Clean index <-> player mapping.
				if let Some(indices) = PlayerToIndex::<T>::take(&player_id) {
					for round in 0..rounds {
						if let Some(index) = indices.get(round as usize).defensive_proof(
							"indiv-pallet-game: indices are consistent with rounds",
						) {
							IndexToPlayer::<T>::remove((round, index));
						}
					}
				}

				*last_iteration = Some(player_id);
				false
			} else {
				true
			}
		}

		/// Process the cancelling of the game.
		pub(crate) fn process_cancelling(weight_meter: &mut WeightMeter) {
			if weight_meter
				.try_consume(<T as Config>::WeightInfo::process_cancelling())
				.is_err()
			{
				return;
			}

			let Some(mut game) = Game::<T>::get() else {
				defensive!("game should exist in order to be cancelled");
				return;
			};
			let GameState::Cancelling { ref mut step } = game.state else {
				defensive!("game state is not cancelling");
				return;
			};

			let rounds = game.rounds;
			let game_index = game.index;
			if let CancellingStep::Step1DrainShuffle = step {
				let chunk_weight = <T as Config>::WeightInfo::process_cancelling_step_shuffle();
				let affordable = Self::affordable_chunks(weight_meter, chunk_weight);
				if affordable == 0 {
					return;
				}
				let cleared = Self::clear_shuffle_chunks(affordable);
				weight_meter.consume(chunk_weight.saturating_mul(cleared.chunks.into()));

				// A later call continues while a shuffle map still holds entries.
				if cleared.result == StepResult::Continue {
					return;
				}
				*step = CancellingStep::Step2DrainPlayers { last_iteration: None };
			}

			let mut finished = false;
			if let CancellingStep::Step2DrainPlayers { last_iteration } = step {
				for _ in 0..OP_UPPER_BOUND {
					if weight_meter
						.try_consume(<T as Config>::WeightInfo::process_cancelling_step_player(
							rounds as u32,
						))
						.is_err()
					{
						break;
					}
					finished =
						Self::process_cancelling_step_player(game_index, last_iteration, rounds);
					if finished {
						break;
					}
				}
			}

			if finished {
				Game::<T>::kill();
				GameHistory::<T>::remove(game.index);
			} else {
				Game::<T>::put(game);
			}
		}

		/// Clears up to `chunks` chunks of [`CANCELLING_SHUFFLE_CHUNK`] entries from each shuffle
		/// map ([`ShuffleRecognized`] and [`ShuffleNotRecognized`]).
		///
		/// Call it at most once per block. A second call in the same block walks the same keys
		/// again, so continue a [`StepResult::Continue`] in a later block.
		pub(crate) fn clear_shuffle_chunks(chunks: u32) -> ChunkedClear {
			let limit = chunks.saturating_mul(CANCELLING_SHUFFLE_CHUNK);
			ChunkedClear::from_removals(
				&[
					ShuffleRecognized::<T>::clear(limit, None),
					ShuffleNotRecognized::<T>::clear(limit, None),
				],
				CANCELLING_SHUFFLE_CHUNK,
				chunks,
			)
		}

		/// The number of attestations one player is involved in over a game with these
		/// settings: one per co-member of their group (they never report on themselves), in
		/// every round played.
		///
		/// The same count in every direction, which is why it has one definition: the votes a
		/// player can receive, the co-players a single `report` covers and the NFT claim
		/// credits an attendee can earn. Pass a game's own `rounds`/`max_group_size` for that
		/// game's bound, or the configured maxima for the worst case over any game
		/// ([`Self::max_received_votes`]).
		pub(crate) fn max_attestations(rounds: u32, max_group_size: u32) -> u32 {
			rounds.saturating_mul(max_group_size.saturating_sub(1))
		}

		/// The most NFT claim credits one player can receive while the players of a game with
		/// these settings are processed: their attestations plus one credit per tenure threshold.
		///
		/// The processing loop and [`Self::game_awaits`] use the same bound, so that the offchain
		/// worker does not submit a `process_players` call that processes no player.
		pub(crate) fn max_credits_per_player(rounds: u32, max_group_size: u32) -> u32 {
			Self::max_attestations(rounds, max_group_size)
				.saturating_add(T::MaxTenureThresholds::get())
		}

		/// Add a game to a player's attendance historical record.
		pub fn note_attendance(game_index: GameIdx, player: &AccountOrPerson<T::AccountId>) {
			let mut attended_games = PlayerAttendanceHistory::<T>::get(player);
			if attended_games.try_push(game_index).is_err() {
				attended_games.remove(0);
				let _ = attended_games
					.try_push(game_index)
					.defensive_proof("attended game list must hold one more game after pop");
			}
			PlayerAttendanceHistory::<T>::insert(player, attended_games);
			GameParticipantCount::<T>::mutate(game_index, |count| {
				*count = count.saturating_add(1);
			});
		}
	}
}
