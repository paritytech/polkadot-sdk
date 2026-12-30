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

use super::*;
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use frame_support::{defensive, pallet_prelude::Get, traits::ConstU32, BoundedVec};
use indiv_pallet_airdrop::{types::AirdropPrize, RegistrationEntry};
use indiv_pallet_score::AccountOrPerson;
use indiv_support::{
	statement_allowance::BoundedStatementAllowance,
	traits::{Alias, RevisionIndex, RingIndex},
};
use scale_info::TypeInfo;
use sp_core::sr25519::vrf::VrfSignature;
use sp_io::MultiRemovalResults;

/// The index of a player in a round in a game.
///
/// A player has one index per round, this index determines the group the players play in.
pub type PlayerIndex = u32;

/// The index of a round in a game.
pub type RoundIndex = u8;

/// The index of a group in a round of a game.
pub type GroupIndex = u32;

/// The position of one of a claimant's co-players among their group's other members, which is
/// what makes the co-player's credit distinct from the rest of the round's.
pub type AttesterPosition = u32;

/// The index of a game, handed out by the `GameIndex` storage value and used as the game's
/// identifier.
///
/// Game indices are unique. The abbreviated name leaves the plain one to that storage value,
/// which both this module and the pallet module export from the crate root.
pub type GameIdx = u32;

/// 32-byte ordering key used as the second key of `ShuffleRecognized`/
/// `ShuffleNotRecognized`.
///
/// Computed as `blake2_256((parent_hash, player_id, round))` — randomises position within a round
/// while remaining deterministic.
pub type ShufflePositionKey = [u8; 32];

/// The report made by one player about another player.
#[derive(
	Encode,
	Decode,
	MaxEncodedLen,
	TypeInfo,
	Clone,
	Copy,
	Debug,
	Eq,
	PartialEq,
	DecodeWithMemTracking,
)]
pub enum Report {
	/// Reported as a real person.
	Person,
	/// Reported as not a real person.
	NotPerson,
}

/// The full report of a player about other players in a game. This includes the report about all
/// the other players the player played with, in all the rounds, order by
/// `(round index, player index)`.
// Optimization: This can be a bitvec
pub type FullReport<T> =
	BoundedVec<BoundedVec<Report, <T as Config>::MaxGroupSize>, <T as Config>::MaxRounds>;

/// The registration of a player for the current game.
///
/// The variant indices are part of the storage layout of [`Player`], so they are explicit.
#[derive(
	Encode,
	Decode,
	MaxEncodedLen,
	TypeInfo,
	Debug,
	DecodeWithMemTracking,
	Clone,
	Copy,
	PartialEq,
	Eq,
)]
pub enum PlayerRegistration {
	/// The player did not sign up for the current game.
	#[codec(index = 0)]
	NotRegistered,
	/// The player signed up for the current game.
	#[codec(index = 1)]
	Registered,
	/// The player signed up for the current game, then unregistered.
	///
	/// Their airdrop entries stay in the draws. They can neither sign up again nor offboard
	/// until the game ends.
	#[codec(index = 2)]
	Unregistered,
}

/// The information of a player.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, DecodeWithMemTracking)]
pub struct Player {
	/// The index of the first game this player was eligible to play.
	pub first_game: GameIdx,
	/// The registration of the player for the current game.
	pub registration: PlayerRegistration,
	/// The player sent a report for the current game.
	pub sent_report: bool,
	/// When the player's attendance was determined early during the reporting phase, the
	/// result of the early `set_attendance` call is cached here so the player-process phase
	/// can reuse it without calling the score pallet again. Reset to `None` at the end of the
	/// player-process phase so the next game starts fresh.
	pub early_attendance_enactment: Option<EarlyAttendanceEnactment>,
	/// The number of positive report the player received.
	pub yes_person: u8,
	/// The number of negative report the player received.
	pub no_not_person: u8,
	/// The maximum total vote weight this player can receive across all rounds, computed
	/// during the shuffle phase from the actual group composition using each co-player's
	/// snapshotted [`Self::vote_weight`].
	pub expected_max_vote_weight: u16,
	/// The vote weight this player casts when reporting, snapshotted during the shuffle
	/// phase from the score pallet's personhood status. Using a frozen value keeps the
	/// received tallies consistent with [`Self::expected_max_vote_weight`] even if the
	/// player's personhood changes mid-game (e.g. via early attendance enactment).
	pub vote_weight: u8,
	/// The credibility, the reason the player can play.
	pub credibility: PlayerCredibility,
}

impl Player {
	/// Whether the player is registered for the current game.
	pub fn is_registered(&self) -> bool {
		self.registration == PlayerRegistration::Registered
	}
}

/// The cached outcome of an early `set_attendance` call.
///
/// Stored in [`Player::early_attendance_enactment`] so the player-process phase can finish
/// the player's state transitions.
#[derive(
	Encode,
	Decode,
	MaxEncodedLen,
	TypeInfo,
	Debug,
	Clone,
	Copy,
	PartialEq,
	Eq,
	DecodeWithMemTracking,
)]
pub struct EarlyAttendanceEnactment {
	/// The attendance applied to the player during the early processing.
	pub attendance: bool,
	/// Whether the player should be kept in `Players` or archived after the player-process
	/// phase finishes their state transitions.
	pub disposition: PlayerDisposition,
}

/// What to do with the player record once the player-process phase runs.
///
/// Computed when attendance is applied, from the attendance outcome together with the score
/// pallet's response (externally-recognized status and post-attendance score).
#[derive(
	Encode,
	Decode,
	MaxEncodedLen,
	TypeInfo,
	Debug,
	Clone,
	Copy,
	PartialEq,
	Eq,
	DecodeWithMemTracking,
)]
pub enum PlayerDisposition {
	/// Keep the player in `Players`.
	Keep,
	/// Move the player to `ArchivedPlayers` as an account that can later be kicked.
	ArchiveKickable,
	/// Move the player to `ArchivedPlayers` as an externally-recognized person.
	ArchiveUnkickable,
}

/// The outcome of the attendance check for a player.
///
/// The attendance can be determined from partial results during the reporting phase: as soon as
/// all possible remaining votes cannot change the outcome, the attendance becomes final.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttendanceStatus {
	/// The player attendance is definitely successful: even if every yet-to-be-received vote
	/// counted as `NotPerson`, the player would still attend.
	Attended,
	/// The player attendance is definitely unsuccessful: even if every yet-to-be-received vote
	/// counted as `Person`, the player would still not attend.
	NotAttended,
	/// The attendance cannot yet be decided: some future votes could still flip the outcome.
	Pending,
}

/// The airdrop registration entries supplied by the player at game sign-up.
///
/// The variant picks the identity path: if the player is recognized (pallet-score `Recognition` is
/// `Recognized` or `ExternallyRecognized`) then they must provide the alias variant, otherwise they
/// must provide the account variant. A newly recognized player (pallet-score `Recognition` is
/// `Recognized` with `newly_recognized` set) may provide either variant, because their member key
/// may not be in a ring yet. The variant holds at most one entry, bound to the event id of the
/// game's airdrop (see `Pallet::airdrop_event_id`).
///
/// The number of entries must equal `airdrops_scheduled` of the `Game`. A sign-up fails if the
/// number differs or an airdrop event rejects its entry. A sign-up with `None` enters no draw.
#[derive(Encode, Decode, TypeInfo, Debug, Clone, PartialEq, Eq)]
#[scale_info(skip_type_params(P))]
pub enum AirdropVrfs<P> {
	/// VRFs for non-recognized and newly recognized players.
	///
	/// When used with `indiv-pallet-airdrop`, each entry is the sr25519 VRF signature from the
	/// player's account key (meaning only account id from sr25519 keys are supported) for the
	/// transcript built by `indiv_pallet_airdrop::vrf::transcript_for_event`. So the transcript
	/// has the data "domain" with the value `VRF_TRANSCRIPT_LABEL ++ event_id` (`event_id` is
	/// the id of the entry's airdrop event, see `Pallet::airdrop_event_id`) and the data
	/// "signer" with the value the sr25519 public key.
	///
	/// This is used by `Config::Airdrop::participate_with_account`.
	Account(BoundedVec<VrfSignature, ConstU32<{ MAX_GAME_AIRDROPS as u32 }>>),
	/// VRFs for recognized players.
	///
	/// When used with `indiv-pallet-airdrop`, each entry is the proof of membership in the
	/// collection `PEOPLE_IDENTIFIER` of the participant. It verifies the proof in the collection
	/// `PEOPLE_IDENTIFIER` at ring `ring_index` and revision `revision` for the context
	/// `indiv_pallet_airdrop::Pallet::context_for_event(PRODUCT_NAME, event_id)` (`event_id` is
	/// the id of the entry's airdrop event, see `Pallet::airdrop_event_id`) for the message the
	/// scale encoded registration entry of the participant (so for alias-based player
	/// `0u8 ++ alias`, for account-based player `1u8 ++ account_id`).
	///
	/// This is used by `Config::Airdrop::participate_with_alias` and
	/// `Config::Airdrop::participate_with_account`.
	Alias {
		proofs: BoundedVec<P, ConstU32<{ MAX_GAME_AIRDROPS as u32 }>>,
		ring_index: RingIndex,
		revision: RevisionIndex,
	},
}

impl<P> AirdropVrfs<P> {
	/// The number of per-event entries.
	pub fn count(&self) -> usize {
		match self {
			Self::Account(vrfs) => vrfs.len(),
			Self::Alias { proofs, .. } => proofs.len(),
		}
	}
}

// `VrfSignature` doesn't derive `DecodeWithMemTracking`, but it decodes from fixed-size arrays
// without heap allocation, so we can implement `DecodeWithMemTracking` for `AirdropVrfs`.
impl<P: DecodeWithMemTracking> DecodeWithMemTracking for AirdropVrfs<P> {}

/// The sign-up variants for the call `sign_up_inner`.
pub(crate) enum SignUpArgs<AccountId, Signature, Proof> {
	/// The player is an alias.
	Alias {
		who: Alias,
		identifier_key: CommunicationIdentifier,
		statement_account: AccountId,
		statement_account_signature: Signature,
		airdrops: Option<AirdropVrfs<Proof>>,
	},
	/// The player is an account.
	Account {
		who: AccountId,
		identifier_key: CommunicationIdentifier,
		sign_up: AccountSignUp,
		airdrops: Option<AirdropVrfs<Proof>>,
	},
}

/// How an account-based player signs up.
pub(crate) enum AccountSignUp {
	/// A lite person invites the account. The account is new or archived.
	LiteInvite,
	/// The account is an active player.
	ActivePlayer,
}

/// The credibility of a player.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, DecodeWithMemTracking)]
pub enum PlayerCredibility {
	/// An account that a lite person invites. An account that signed up with an invite ticket in
	/// storage version 2, or whose play deposit the migration to version 3 releases, also has it.
	#[codec(index = 0)]
	Invited,
	/// A person that another DIM recognizes and that signs up with their alias. An account
	/// that reached personhood with a play deposit in storage version 2 also has it.
	#[codec(index = 1)]
	Recognized,
}

/// The information for a player that has been archived, when its score is zero.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug)]
pub enum ArchivedPlayer<BlockNumber> {
	Kickable { first_game: GameIdx, archived_since: BlockNumber },
	Unkickable { first_game: GameIdx },
}

impl<BlockNumber> ArchivedPlayer<BlockNumber> {
	/// Return the index of the first game of this archived player.
	pub fn first_game(&self) -> u32 {
		match self {
			Self::Kickable { first_game, .. } | Self::Unkickable { first_game } => *first_game,
		}
	}
}

/// The statement allowances that the pallet grants to live players.
#[derive(
	Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo, Clone, PartialEq, Eq, Debug,
)]
pub struct PlayerStatementLimitsRecord {
	/// The allowance that each live player holds.
	pub granted: BoundedStatementAllowance,
	/// The allowance that player processing moves each live player to.
	///
	/// Player processing sets it at its start if `PlayerStatementLimit` differs from `granted`,
	/// and moves it to `granted` at its end.
	pub next: Option<BoundedStatementAllowance>,
}

/// The information of a game.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, DecodeWithMemTracking)]
pub struct GameInfo<AccountId: Into<sp_statement_store::AccountId>> {
	/// The index of the game, used as an identifier.
	pub index: GameIdx,
	/// The end of the registration period in seconds since Unix epoch.
	pub registration_ends: u32,
	/// The shuffle deadline in seconds since Unix epoch.
	/// If the deadline is missed, the game is cancelled.
	pub shuffle_deadline: u32,
	/// The start of the game in seconds since Unix epoch.
	pub game_date: u32,
	/// The end of the reporting period in seconds since Unix epoch.
	pub report_ends: u32,
	/// The current state of the game.
	pub state: GameState<AccountId>,
	/// The maximum number of players in a group.
	pub max_group_size: u32,
	/// The number of rounds in this game.
	pub rounds: u8,
	/// The number of registered players whose attendance has not yet been determined.
	///
	/// Initialized to the registered-player count by `shuffle_step_insert` and
	/// decremented in `apply_attendance` each time a player's attendance is
	/// settled. Settlement happens *early* when an incoming `report` makes a
	/// named player's tally decisive (via `try_early_attendance_enactment`),
	/// or *late* when `player_process_step1` resolves the rest after `report_ends`.
	/// When the counter is zero between `game_date` and `report_ends`, the `end_reporting` step
	/// leaves the reporting phase early instead of waiting for the deadline.
	pub pending_attendance: u32,
	/// The number of airdrop events successfully scheduled for this game; the events carry the
	/// airdrop indices `0..airdrops_scheduled`. Scheduling stops at the first failure, so this
	/// can be less than the schedule's airdrop count. Bounded by `MAX_GAME_AIRDROPS`.
	pub airdrops_scheduled: u8,
	/// The time from which a registered player can claim tenure credits, in seconds
	/// since Unix epoch. Tenure claims close at `game_date`.
	pub tenure_claim_opens: u32,
}

/// The state of a game.
///
/// State transitions:
///
/// ```text
///   Registration ──► Shuffle ──► Reporting ──► PlayerProcess ──► (game killed)
///         │             │
///         └─────────────┴────────────► Cancelling ──► (game killed)
/// ```
///
/// - [`Self::Registration`] → [`Self::Shuffle`] when the registration deadline passes and the
///   player count is acceptable for grouping.
/// - [`Self::Registration`] → [`Self::Cancelling`] when the deadline passes but the player count is
///   not acceptable.
/// - [`Self::Shuffle`] → [`Self::Reporting`] when all shuffle sub-steps complete and the
///   attendance-report session is successfully started.
/// - [`Self::Shuffle`] → [`Self::Cancelling`] when starting the attendance-report session fails.
/// - [`Self::Reporting`] → [`Self::PlayerProcess`] when the reporting deadline passes, or earlier
///   if every player's attendance has already been settled.
/// - [`Self::PlayerProcess`] → (game killed) after all three sub-steps complete (see
///   [`PlayerProcessStep`] for the internal transitions).
/// - [`Self::Cancelling`] → (game killed) after every player has been reset.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, PartialEq)]
pub enum GameState<AccountId: Into<sp_statement_store::AccountId>> {
	/// The game is in registration period. Players can sign-up.
	Registration { next_player_index: PlayerIndex },
	/// The game finished registration and is shuffling the players.
	Shuffle { step: ShuffleStep<AccountId> },
	/// The game is in the reporting period. Players can report each other.
	Reporting { player_count: u32 },
	/// The game finished the reporting period and is processing the result.
	/// See [`PlayerProcessStep`] for the internal sub-steps.
	PlayerProcess { step: PlayerProcessStep<AccountId> },
	/// The game is cancelled and cleaning itself. See [`CancellingStep`].
	Cancelling { step: CancellingStep<AccountId> },
}

/// The steps for the cancellation phase. Cancellation drains the shuffle
/// maps first, then drains players.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, PartialEq)]
pub enum CancellingStep<AccountId: Into<sp_statement_store::AccountId>> {
	/// Drain `ShuffleRecognized` and `ShuffleNotRecognized` in bounded chunks.
	Step1DrainShuffle,
	/// Drain [`Players`], `PlayerToIndex` and `IndexToPlayer`, one player
	/// per iteration.
	Step2DrainPlayers { last_iteration: Option<AccountOrPerson<AccountId>> },
}

/// The steps for the player-process phase.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, PartialEq)]
pub enum PlayerProcessStep<AccountId: Into<sp_statement_store::AccountId>> {
	/// Iterate every player to settle attendance.
	Step1ProcessPlayers { last_iteration: Option<AccountOrPerson<AccountId>>, player_count: u32 },
	/// Drain the per-game index <-> player maps (`IndexToPlayer` and
	/// `PlayerToIndex`) in bounded chunks, then kill the game.
	Step2ClearIndices,
}

/// The steps for the shuffle phase
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, PartialEq)]
pub enum ShuffleStep<AccountId: Into<sp_statement_store::AccountId>> {
	/// Insertion of players into storage.
	Step1Insert { last_iteration: Option<AccountOrPerson<AccountId>> },
	/// Retrieval of player from storage to get their order.
	/// First we index recognized players, then not recognized players; see
	/// [`ShuffleRetrievePhase`].
	Step2Retrieve { next_player_index: PlayerIndex, phase: ShuffleRetrievePhase },
	/// Iterate over each registered player and compute their `expected_max_vote_weight`
	/// from the actual group composition produced by [`Self::Step2Retrieve`].
	///
	/// `recognized_count` is the number of recognized players registered in the current game.
	/// Because recognized players have the first indices, it is also the index boundary between
	/// recognized and not-recognized players.
	Step3ComputeWeights {
		last_iteration: Option<AccountOrPerson<AccountId>>,
		player_count: u32,
		recognized_count: u32,
	},
	/// All players have been indexed. We now try to start the attendance report session.
	Step4AwaitSession { player_count: u32 },
}

/// Which population the shuffle retrieve step (`Pallet::shuffle_step_retrieve`) is currently
/// draining.
///
/// Recognized players are indexed first, then not-recognized players. Once the recognized
/// population is drained, `recognized_count` is known and the not-recognized players are drained.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, PartialEq)]
pub enum ShuffleRetrievePhase {
	/// The first phase: draining `ShuffleRecognized`, assigning the lowest indices to recognized
	/// players.
	Recognized,
	/// The second phase: draining `ShuffleNotRecognized`. `recognized_count` is the number of
	/// recognized players that were indexed.
	NotRecognized { recognized_count: u32 },
}

/// A setting for a distribution of players in groups.
pub struct GroupsSetting {
	/// The number of players in a full group, which is the game's `max_group_size`.
	///
	/// Every group holds this many players or one fewer, see [`Self::acceptable_player_count`].
	pub full_group_size: u32,
	/// The total number of players.
	pub player_count: u32,
}

impl GroupsSetting {
	/// Whether there is at least one player and every group holds at least `full_group_size - 1`
	/// players.
	///
	/// Players are dealt round-robin, so the smallest group holds `player_count / number_of_group`
	/// players, rounded down. On a testnet any non-zero player count is acceptable.
	pub fn acceptable_player_count<T: Config>(&self) -> bool {
		if self.player_count == 0 {
			return false;
		}

		// A testnet game often has few players. This lets it start with a realistic
		// `max_group_size`, which would otherwise require at least `max_group_size - 1` players.
		#[cfg(feature = "testnet")]
		if T::TESTNET {
			return true;
		}

		let min_group_size = self.full_group_size.saturating_sub(1);
		self.player_count >= min_group_size.saturating_mul(self.number_of_group())
	}

	/// Calculate the number of groups, it is the minimum number of groups that can contain all the
	/// players.
	pub fn number_of_group(&self) -> u32 {
		let div = self.player_count.checked_div(self.full_group_size).unwrap_or(self.player_count);
		let remainder = self.player_count.checked_rem(self.full_group_size).unwrap_or(0);
		if remainder > 0 {
			div.saturating_add(1)
		} else {
			div
		}
	}

	/// Calculate the group of a player, given its position.
	pub fn group_index_from_player_index(&self, shuffled_position: PlayerIndex) -> GroupIndex {
		shuffled_position.checked_rem(self.number_of_group()).unwrap_or(0)
	}

	/// Calculate the members of a group, given its index.
	pub fn group_members(&self, group_index: GroupIndex) -> impl Iterator<Item = PlayerIndex> {
		let number_of_group = self.number_of_group();
		let full_group_size = self.full_group_size;
		let number_of_player = self.player_count;
		(0..full_group_size)
			.map(move |i| group_index.saturating_add(i.saturating_mul(number_of_group)))
			.filter(move |&x| x < number_of_player)
	}
}

/// The maximum number of airdrop events that can be scheduled alongside one game.
pub const MAX_GAME_AIRDROPS: u8 = 1;

/// One airdrop event to schedule alongside a game, with its timing relative to the game play
/// time.
#[derive(
	Encode, Decode, MaxEncodedLen, TypeInfo, Debug, Clone, PartialEq, DecodeWithMemTracking,
)]
pub struct GameAirdrop<AssetId, Balance> {
	/// Seconds after the game play time at which the airdrop winners are drawn.
	pub draw_offset: u32,
	/// Claim-window duration in seconds; the airdrop event's `end_time` is set to
	/// `draw_time + claim_window`.
	///
	/// Claims only become possible once the claimant's attendance is recorded, which happens
	/// during the game's reporting phase at the earliest; pick `draw_offset` and `claim_window`
	/// such that the window extends past the reporting phase.
	pub claim_window: u32,
	/// The prize specification for the airdrop event.
	pub prize: AirdropPrize<AssetId, Balance>,
}

/// Defines the schedule of a game.
#[derive(
	Encode, Decode, MaxEncodedLen, TypeInfo, Debug, Clone, PartialEq, DecodeWithMemTracking, Default,
)]
pub struct GameSchedule<AssetId, Balance> {
	/// In seconds, since Unix epoch. Defines when the game should actually start.
	pub game_play_time: u32,
	/// The number of rounds in the scheduled game.
	pub rounds: u8,
	/// The maximum number of players in one group. Must be greater than `MinGroupSize`.
	///
	/// A game is cancelled if a group would hold fewer than `max_group_size - 1` players.
	pub max_group_size: u32,
	/// The airdrop events to schedule for this game, each drawn at its own offset relative to
	/// the game play time. Empty skips airdrop scheduling for this game.
	pub airdrops: BoundedVec<GameAirdrop<AssetId, Balance>, ConstU32<{ MAX_GAME_AIRDROPS as u32 }>>,
	/// The seconds before `game_play_time` from which a registered player can claim
	/// tenure credits. Zero gives the game no tenure claim window.
	///
	/// A player must be signed up to claim, so tenure claims open no earlier than the game's
	/// registration.
	pub tenure_claim_window: u32,
}

/// `GameSchedule` for the runtime.
pub type GameScheduleOf<T> =
	crate::types::GameSchedule<<T as Config>::AirdropAssetId, <T as Config>::AirdropAssetBalance>;

/// A trait for calculating various game phase timestamps based on a game play start time.
/// All returned times in seconds since Unix epoch.
pub trait GameTimes<T: Config> {
	/// Calculates the time at which game should start.
	fn game_play_time(&self) -> u32;

	/// Calculates the latest time at which registration phase of a game should start, if passed
	/// then the game should be skipped. The calculation assumes a maximum time that the
	/// registration phase should take.
	fn registration_start(&self) -> u32 {
		let phases = configured_phases::<T>();
		self.game_play_time()
			.saturating_sub(phases.shuffle)
			.saturating_sub(phases.post_shuffle_margin)
			.saturating_sub(phases.registration)
	}

	/// Calculates the time at which registration phase of a game should end. The calculation
	/// assumes a maximum time that the shuffle phase should take, which is the phase between
	/// registration and reporting.
	fn registration_end(&self) -> u32 {
		let phases = configured_phases::<T>();
		self.game_play_time()
			.saturating_sub(phases.shuffle)
			.saturating_sub(phases.post_shuffle_margin)
	}

	/// The time at which if the shuffle phase is not finished, the game will be cancelled.
	fn shuffle_deadline(&self) -> u32 {
		let phases = configured_phases::<T>();
		self.game_play_time().saturating_sub(phases.post_shuffle_margin)
	}

	/// Calculates the time at which reporting phase of a game should end. The calculation assumes a
	/// maximum time that the reporting phase should take.
	fn reporting_end(&self) -> u32 {
		let phases = configured_phases::<T>();
		self.game_play_time().saturating_add(phases.reporting)
	}

	/// Calculates the time at which player process phase of a game should end, which effectively
	/// means the end of the game. The calculation assumes a maximum time that the player process
	/// phase should take.
	fn player_process_end(&self) -> u32 {
		let phases = configured_phases::<T>();
		self.game_play_time()
			.saturating_add(phases.reporting)
			.saturating_add(phases.player_process)
	}
}

pub(crate) fn configured_phases<T: Config>() -> PhaseDurationValues {
	StoredPhaseDurations::<T>::get().unwrap_or_else(T::DefaultPhaseDurations::get)
}

impl<T: Config, AssetId, Balance> GameTimes<T> for GameSchedule<AssetId, Balance> {
	fn game_play_time(&self) -> u32 {
		self.game_play_time
	}
}

impl<T: Config, AccountId: Into<sp_statement_store::AccountId>> GameTimes<T>
	for GameInfo<AccountId>
{
	fn game_play_time(&self) -> u32 {
		self.game_date
	}
}

/// Why a game was cancelled.
#[derive(Encode, Decode, DecodeWithMemTracking, TypeInfo, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
	/// `end_registration` found too few registered players.
	TooFewPlayers,
	/// `advance_shuffle` ran after the shuffle deadline. The configured phases are too short.
	ShuffleDeadlineMissed,
	/// [`Config::ManagerOrigin`] called `cancel_game`.
	Manager,
}

/// Contains the duration values for each game phase in seconds.
#[derive(
	Encode, Decode, MaxEncodedLen, TypeInfo, Debug, Clone, PartialEq, DecodeWithMemTracking,
)]
pub struct PhaseDurationValues {
	/// Registration phase minimum duration in seconds
	pub registration: u32,
	/// Shuffle phase duration in seconds. At least `Config::MinStepPhaseDuration`.
	pub shuffle: u32,
	/// Minimum time between shuffle and game play time in seconds
	pub post_shuffle_margin: u32,
	/// Reporting phase duration after game play time in seconds
	///
	/// The reporting phase will end after this duration after game play time.
	/// During this time, players will play the game and submit their reports.
	/// So the reporting duration must take into account the time needed for players to play the
	/// game and submit their reports.
	pub reporting: u32,
	/// Player process phase duration in seconds. At least `Config::MinStepPhaseDuration`.
	pub player_process: u32,
}

/// A step result for a process in multiple step.
#[must_use]
#[derive(Debug, PartialEq)]
pub enum StepResult {
	/// The step needs to be continued.
	Continue,
	/// The step is finished.
	Finished,
}

/// The outcome of one clear of several maps, each with a limit of whole chunks.
#[must_use]
pub(crate) struct ChunkedClear {
	/// The chunks that the clear used: the most keys it walked in one map, rounded up to whole
	/// chunks. At least one, because a clear reads a map that is already empty.
	pub(crate) chunks: u32,
	/// [`StepResult::Finished`] means that every map is empty. [`StepResult::Continue`] means
	/// that a map still holds entries. Clear it again in a later block, because a second clear
	/// in the same block walks the same keys again.
	pub(crate) result: StepResult,
}

impl ChunkedClear {
	/// The outcome of `removals`, one per map, each with a limit of `chunks` chunks of
	/// `chunk_size` entries.
	///
	/// A removal's `loops` counts the keys that the clear walks in committed storage. A clear
	/// removes the entries written in the current block without counting them. A removal that
	/// walks more keys than the limit is a defensive failure, and the outcome charges every chunk
	/// that it walked.
	pub(crate) fn from_removals(
		removals: &[MultiRemovalResults],
		chunk_size: u32,
		chunks: u32,
	) -> Self {
		let walked = removals.iter().map(|removal| removal.loops).max().unwrap_or(0);
		let limit = chunks.saturating_mul(chunk_size);
		if walked > limit {
			defensive!(
				"indiv-pallet-game: a clear walked more keys than its limit",
				(walked, limit)
			);
		}
		let result = if removals.iter().all(|removal| removal.maybe_cursor.is_none()) {
			StepResult::Finished
		} else {
			StepResult::Continue
		};
		Self { chunks: walked.div_ceil(chunk_size).max(1), result }
	}
}

/// The reason why a statement is invalid for indiv-pallet-game.
#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug, Clone, PartialEq)]
pub enum InvalidStatementReason {
	/// The game is not in the reporting phase, statements are valid only during the
	/// reporting phase of the game.
	NoReportingPhase,
	/// The statement is not signed, only signed statements are valid for usage in game.
	StatementIsNotSigned,
	/// The signature of the statement failed to verify.
	InvalidSignature,
	/// The topic 0 of the statement is invalid, it must be the topic for the current game.
	InvalidTopic0 { expected: Option<[u8; 32]>, actual: Option<[u8; 32]> },
	/// The signer of the statement is not a player.
	AccountIsNotAPlayer,
	/// The player is not registered for the current game.
	PlayerIsNotRegistered,
}

/// Helper to convert from AccountOrPerson to RegistrationEntry.
pub fn into_registration_entry<AccountId>(
	account_or_person: AccountOrPerson<AccountId>,
) -> RegistrationEntry<AccountId> {
	match account_or_person {
		AccountOrPerson::Account(account_id) => RegistrationEntry::Account { account_id },
		AccountOrPerson::Person(alias) => RegistrationEntry::Alias { alias },
	}
}

/// The number of games a player attended while recognised as a person.
pub type GamesAttended = u32;

/// Whether a player attended a game, as the game decides it once their attendance is final.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Attendance {
	/// The player attended.
	Attended,
	/// The player did not attend.
	Absent,
}
