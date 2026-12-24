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

//! Storage migrations for the game pallet.

extern crate alloc;

use crate::{
	Config, EarlyAttendanceEnactment, Game, GameAirdrop, GameIdx, GameInfo, GameSchedule,
	GameSchedules, GameState, Pallet, PlayerRegistration, PlayerStatementLimits,
	PlayerStatementLimitsRecord, Players, WeightInfo,
};
use alloc::vec::Vec;
use frame_support::{
	migrations::{MigrationId, SteppedMigration, SteppedMigrationError, VersionedMigration},
	pallet_prelude::*,
	storage::{storage_prefix, unhashed},
	storage_alias,
	traits::{Consideration, PalletInfoAccess, UncheckedOnRuntimeUpgrade},
	weights::WeightMeter,
};
use indiv_pallet_score::AccountOrPerson;
use sp_statement_store::StatementAllowance;

#[cfg(feature = "try-runtime")]
use codec::DecodeAll;
#[cfg(feature = "try-runtime")]
use frame_support::storage::{with_transaction, TransactionOutcome};

const LOG_TARGET: &str = "runtime::game::migration";

/// The tenure claim window the migration gives every game that is already scheduled or running,
/// in seconds before the game play time.
pub const MIGRATED_TENURE_CLAIM_WINDOW: u32 = 30 * 60;

/// Adds a tenure claim window to every [`GameSchedule`] in [`GameSchedules`] and to the
/// [`GameInfo`] in [`Game`].
///
/// Each of them gets [`MIGRATED_TENURE_CLAIM_WINDOW`].
pub type MigrateV0ToV1<T> = VersionedMigration<
	0,
	1,
	v1::AddTenureClaimWindow<T>,
	Pallet<T>,
	<T as frame_system::Config>::DbWeight,
>;

pub mod v0 {
	use super::*;

	/// A game schedule as stored before tenure claims.
	#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Clone, PartialEq, Debug)]
	pub struct GameSchedule<AssetId, Balance> {
		pub game_play_time: u32,
		pub rounds: u8,
		pub max_group_size: u32,
		pub airdrops: BoundedVec<
			GameAirdrop<AssetId, Balance>,
			ConstU32<{ crate::MAX_GAME_AIRDROPS as u32 }>,
		>,
	}

	/// A game as stored before tenure claims.
	#[derive(Encode, Decode, MaxEncodedLen, TypeInfo, Debug)]
	pub struct GameInfo<AccountId: Into<sp_statement_store::AccountId>> {
		pub index: GameIdx,
		pub registration_ends: u32,
		pub shuffle_deadline: u32,
		pub game_date: u32,
		pub report_ends: u32,
		pub state: GameState<AccountId>,
		pub max_group_size: u32,
		pub rounds: u8,
		pub pending_attendance: u32,
		pub airdrops_scheduled: u8,
	}

	pub type GameScheduleOf<T> =
		GameSchedule<<T as Config>::AirdropAssetId, <T as Config>::AirdropAssetBalance>;

	/// The [`crate::GameSchedules`] queue under the old schedule layout.
	#[storage_alias]
	pub type GameSchedules<T: Config> = StorageValue<
		Pallet<T>,
		BoundedVec<GameScheduleOf<T>, <T as Config>::MaxGameSchedules>,
		ValueQuery,
	>;

	/// The [`crate::Game`] value under the old game layout.
	#[storage_alias]
	pub type Game<T: Config> =
		StorageValue<Pallet<T>, GameInfo<<T as frame_system::Config>::AccountId>>;
}

pub mod v1 {
	use super::*;

	/// Use [`MigrateV0ToV1`] rather than this directly.
	pub struct AddTenureClaimWindow<T>(PhantomData<T>);

	impl<T: Config> UncheckedOnRuntimeUpgrade for AddTenureClaimWindow<T> {
		fn on_runtime_upgrade() -> Weight {
			let schedules = GameSchedules::<T>::translate::<
				BoundedVec<v0::GameScheduleOf<T>, T::MaxGameSchedules>,
				_,
			>(|old| {
				let old = old.unwrap_or_default();
				let new = old
					.into_iter()
					.map(|schedule| GameSchedule {
						game_play_time: schedule.game_play_time,
						rounds: schedule.rounds,
						max_group_size: schedule.max_group_size,
						airdrops: schedule.airdrops,
						tenure_claim_window: MIGRATED_TENURE_CLAIM_WINDOW,
					})
					.collect::<Vec<_>>();
				Some(BoundedVec::truncate_from(new))
			});
			if schedules.is_err() {
				log::error!(target: LOG_TARGET, "game schedules do not decode, so they are removed");
				GameSchedules::<T>::kill();
			}

			let game = Game::<T>::translate::<v0::GameInfo<T::AccountId>, _>(|old| {
				old.map(|game| GameInfo {
					index: game.index,
					registration_ends: game.registration_ends,
					shuffle_deadline: game.shuffle_deadline,
					game_date: game.game_date,
					report_ends: game.report_ends,
					state: game.state,
					max_group_size: game.max_group_size,
					rounds: game.rounds,
					pending_attendance: game.pending_attendance,
					airdrops_scheduled: game.airdrops_scheduled,
					tenure_claim_opens: game.game_date.saturating_sub(MIGRATED_TENURE_CLAIM_WINDOW),
				})
			});
			if game.is_err() {
				// An entry that does not decode reads as no game but still exists, so `new_game`
				// would refuse every later game.
				log::error!(target: LOG_TARGET, "the game does not decode, so it is removed");
				Game::<T>::kill();
			}

			log::info!(target: LOG_TARGET, "added the tenure claim window");
			T::DbWeight::get().reads_writes(2, 2)
		}

		#[cfg(feature = "try-runtime")]
		fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
			let schedules = v0::GameSchedules::<T>::get().len() as u32;
			let game = v0::Game::<T>::get().map(|game| game.index);
			Ok((schedules, game).encode())
		}

		#[cfg(feature = "try-runtime")]
		fn post_upgrade(state: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
			let (schedules, game) = <(u32, Option<GameIdx>)>::decode(&mut &state[..])
				.map_err(|_| "pre-upgrade state must decode")?;
			let new_schedules = GameSchedules::<T>::get();
			ensure!(new_schedules.len() as u32 == schedules, "the schedule count must not change");
			ensure!(
				new_schedules
					.iter()
					.all(|schedule| schedule.tenure_claim_window == MIGRATED_TENURE_CLAIM_WINDOW),
				"every schedule must have the migrated window"
			);
			ensure!(Game::<T>::get().map(|game| game.index) == game, "the game must not change");
			Ok(())
		}
	}
}

/// Stores `Granted` as [`PlayerStatementLimitsRecord::granted`].
///
/// `Granted` must be the allowance that live players hold before the upgrade.
pub type MigrateV1ToV2<T, Granted> = VersionedMigration<
	1,
	2,
	v2::InitialisePlayerStatementLimits<T, Granted>,
	Pallet<T>,
	<T as frame_system::Config>::DbWeight,
>;

pub mod v2 {
	use super::*;

	/// Use [`super::MigrateV1ToV2`] rather than this directly.
	pub struct InitialisePlayerStatementLimits<T, Granted>(PhantomData<(T, Granted)>);

	impl<T: Config, Granted: Get<StatementAllowance>> UncheckedOnRuntimeUpgrade
		for InitialisePlayerStatementLimits<T, Granted>
	{
		fn on_runtime_upgrade() -> Weight {
			PlayerStatementLimits::<T>::put(PlayerStatementLimitsRecord {
				granted: Granted::get().into(),
				next: None,
			});
			log::info!(target: LOG_TARGET, "initialised PlayerStatementLimits");
			T::DbWeight::get().writes(1)
		}

		#[cfg(feature = "try-runtime")]
		fn post_upgrade(_state: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
			ensure!(PlayerStatementLimits::<T>::exists(), "PlayerStatementLimits is not set");
			Ok(())
		}
	}
}

pub mod v3 {
	use super::*;

	/// The storage as version 2 sees it.
	pub mod v2 {
		use super::*;

		/// The name of the map from an inviter to the number of invites they can distribute.
		pub const AVAILABLE_INVITES: &[u8] = b"AvailableInvites";
		/// The name of the double map from an inviter and an invite ticket to a pending invite.
		pub const PENDING_INVITES: &[u8] = b"PendingInvites";
		/// The name of the value that holds the balance of a new play deposit.
		pub const PLAY_DEPOSIT_AMOUNT: &[u8] = b"PlayDepositAmount";

		/// The credibility of a player, which is a play deposit for some players.
		#[derive(Encode, Decode, Debug)]
		pub enum PlayerCredibility<PlayDeposit> {
			Invited,
			Recognized,
			Deposit(PlayDeposit),
		}

		/// A player with the credibility of version 2.
		#[derive(Encode, Decode, Debug)]
		pub struct Player<PlayDeposit> {
			pub first_game: GameIdx,
			pub registration: PlayerRegistration,
			pub sent_report: bool,
			pub early_attendance_enactment: Option<EarlyAttendanceEnactment>,
			pub yes_person: u8,
			pub no_not_person: u8,
			pub expected_max_vote_weight: u16,
			pub vote_weight: u8,
			pub credibility: PlayerCredibility<PlayDeposit>,
		}

		impl<PlayDeposit> Player<PlayDeposit> {
			/// Returns the player as version 3 stores it and the play deposit to release.
			pub fn into_v3(self) -> (crate::Player, Option<PlayDeposit>) {
				let (credibility, deposit) = match self.credibility {
					PlayerCredibility::Invited => (crate::PlayerCredibility::Invited, None),
					PlayerCredibility::Recognized => (crate::PlayerCredibility::Recognized, None),
					PlayerCredibility::Deposit(deposit) =>
						(crate::PlayerCredibility::Invited, Some(deposit)),
				};
				let player = crate::Player {
					first_game: self.first_game,
					registration: self.registration,
					sent_report: self.sent_report,
					early_attendance_enactment: self.early_attendance_enactment,
					yes_person: self.yes_person,
					no_not_person: self.no_not_person,
					expected_max_vote_weight: self.expected_max_vote_weight,
					vote_weight: self.vote_weight,
					credibility,
				};
				(player, deposit)
			}
		}

		/// The [`crate::Players`] map under the player layout of version 2.
		#[storage_alias]
		pub type Players<T: Config, PlayDeposit> = StorageMap<
			Pallet<T>,
			Blake2_128Concat,
			AccountOrPerson<<T as frame_system::Config>::AccountId>,
			Player<PlayDeposit>,
		>;

		/// Returns the prefix of every key of the storage `name` of this pallet.
		///
		/// The key of a storage value is the prefix itself.
		pub fn storage_prefix_of<T: Config>(name: &[u8]) -> [u8; 32] {
			storage_prefix(<Pallet<T> as PalletInfoAccess>::name().as_bytes(), name)
		}
	}

	/// The progress of [`MigrateV2ToV3`].
	#[derive(Encode, Decode, Clone, PartialEq, Eq, Debug, TypeInfo, MaxEncodedLen)]
	pub enum Cursor<AccountId> {
		/// The last player that the migration visited, `None` before the first player.
		Players(Option<AccountOrPerson<AccountId>>),
		/// No player has a play deposit. The migration removes the available invites.
		AvailableInvites,
		/// No available invite remains. The migration removes the pending invites.
		PendingInvites,
	}

	impl<AccountId> Cursor<AccountId> {
		/// The weight of one step at this cursor.
		fn step_weight<T: Config>(&self) -> Weight {
			match self {
				Cursor::Players(_) => <T as Config>::WeightInfo::migrate_v3_player_step(),
				Cursor::AvailableInvites | Cursor::PendingInvites =>
					<T as Config>::WeightInfo::migrate_v3_invite_step(),
			}
		}
	}

	/// Releases the play deposits and removes the invites of version 2 over several blocks.
	///
	/// A player with a play deposit gets the invited credibility and keeps every other field. The
	/// migration sets the storage version to 3 when it completes. It does nothing if the storage
	/// version is not 2.
	///
	/// `PlayDeposit` must be the `Config::PlayDeposit` of version 2 and `Footprint` its footprint.
	/// The runtime must still decode [`crate::HoldReason::PlayDeposit`] when the migration runs.
	pub struct MigrateV2ToV3<T, PlayDeposit, Footprint>(PhantomData<(T, PlayDeposit, Footprint)>);

	impl<T, PlayDeposit, Footprint> MigrateV2ToV3<T, PlayDeposit, Footprint>
	where
		T: Config,
		PlayDeposit: Consideration<T::AccountId, Footprint>,
	{
		/// Migrates the player after `last`.
		///
		/// Returns the migrated player, or `None` when no player remains.
		fn migrate_player(
			last: Option<AccountOrPerson<T::AccountId>>,
		) -> Option<AccountOrPerson<T::AccountId>> {
			let mut players = match last {
				Some(last) => v2::Players::<T, PlayDeposit>::iter_from(
					v2::Players::<T, PlayDeposit>::hashed_key_for(last),
				),
				None => v2::Players::<T, PlayDeposit>::iter(),
			};
			let (who, player) = players.next()?;
			let (player, deposit) = player.into_v3();
			// The encoding of a player without a play deposit is the same in both versions.
			let Some(deposit) = deposit else {
				return Some(who);
			};
			match &who {
				AccountOrPerson::Account(account) =>
					if let Err(error) = deposit.drop(account) {
						log::error!(
							target: LOG_TARGET,
							"the play deposit of {account:?} is not released: {error:?}"
						);
					},
				AccountOrPerson::Person(_) => log::error!(
					target: LOG_TARGET,
					"the person {who:?} has a play deposit, which is not released"
				),
			}
			Players::<T>::insert(&who, player);
			Some(who)
		}

		/// Removes the next key of the storage `name` of version 2.
		///
		/// The search starts after `previous` if the previous call removed it from `name`. Returns
		/// the removed key, or `None` when no key remains.
		fn remove_invite_key(name: &[u8], previous: Option<&[u8]>) -> Option<Vec<u8>> {
			let prefix = v2::storage_prefix_of::<T>(name);
			let start = previous.filter(|key| key.starts_with(&prefix)).unwrap_or(&prefix[..]);
			let key = sp_io::storage::next_key(start).filter(|key| key.starts_with(&prefix))?;
			unhashed::kill(&key);
			Some(key)
		}
	}

	impl<T, PlayDeposit, Footprint> SteppedMigration for MigrateV2ToV3<T, PlayDeposit, Footprint>
	where
		T: Config,
		PlayDeposit: Consideration<T::AccountId, Footprint>,
	{
		type Cursor = Cursor<T::AccountId>;
		type Identifier = MigrationId<17>;

		fn id() -> Self::Identifier {
			MigrationId { pallet_id: *b"indiv-pallet-game", version_from: 2, version_to: 3 }
		}

		fn step(
			cursor: Option<Self::Cursor>,
			meter: &mut WeightMeter,
		) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
			if Pallet::<T>::on_chain_storage_version() != 2 {
				return Ok(None);
			}
			let mut cursor = cursor.unwrap_or(Cursor::Players(None));
			let required = cursor.step_weight::<T>();
			if meter.remaining().any_lt(required) {
				return Err(SteppedMigrationError::InsufficientWeight { required });
			}
			// A search that starts after the last removed key does not visit the removed keys
			// again.
			let mut last_invite_key = None;
			loop {
				if meter.try_consume(cursor.step_weight::<T>()).is_err() {
					return Ok(Some(cursor));
				}
				cursor = match cursor {
					Cursor::Players(last) => match Self::migrate_player(last) {
						Some(who) => Cursor::Players(Some(who)),
						None => {
							unhashed::kill(&v2::storage_prefix_of::<T>(v2::PLAY_DEPOSIT_AMOUNT));
							log::info!(target: LOG_TARGET, "released every play deposit");
							Cursor::AvailableInvites
						},
					},
					Cursor::AvailableInvites => {
						let previous = last_invite_key.as_deref();
						match Self::remove_invite_key(v2::AVAILABLE_INVITES, previous) {
							Some(key) => {
								last_invite_key = Some(key);
								Cursor::AvailableInvites
							},
							None => Cursor::PendingInvites,
						}
					},
					Cursor::PendingInvites => {
						let previous = last_invite_key.as_deref();
						match Self::remove_invite_key(v2::PENDING_INVITES, previous) {
							Some(key) => {
								last_invite_key = Some(key);
								Cursor::PendingInvites
							},
							None => {
								log::info!(target: LOG_TARGET, "removed every invite");
								StorageVersion::new(3).put::<Pallet<T>>();
								return Ok(None);
							},
						}
					},
				};
			}
		}

		#[cfg(feature = "try-runtime")]
		fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
			if Pallet::<T>::on_chain_storage_version() != 2 {
				return Ok(None::<PreUpgradeState<T::AccountId>>.encode());
			}
			let mut players = Vec::new();
			for (who, player) in v2::Players::<T, PlayDeposit>::iter() {
				let (player, deposit) = player.into_v3();
				if let Some(deposit) = deposit {
					let AccountOrPerson::Account(account) = &who else {
						return Err("a person must not have a play deposit".into());
					};
					// `PlayDeposit` cannot report a hold after the migration. The check releases
					// the deposit here and rolls the release back.
					with_transaction(|| TransactionOutcome::Rollback(deposit.drop(account)))
						.map_err(|_| "the migration must be able to release every play deposit")?;
				}
				players.push((who, player.encode()));
			}
			Ok(Some(players).encode())
		}

		#[cfg(feature = "try-runtime")]
		fn post_upgrade(state: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
			let state = Option::<PreUpgradeState<T::AccountId>>::decode_all(&mut &state[..])
				.map_err(|_| "the pre-upgrade state must decode")?;
			let Some(players) = state else {
				log::info!(target: LOG_TARGET, "the storage version was not 2; nothing to check");
				return Ok(());
			};

			ensure!(
				Players::<T>::iter_keys().count() == players.len(),
				"the migration must keep every player"
			);
			for (who, expected) in players {
				let player = Players::<T>::get(&who).ok_or("a player must decode")?;
				ensure!(
					player.encode() == expected,
					"a player must keep its fields and must not have a play deposit"
				);
			}
			for name in [v2::AVAILABLE_INVITES, v2::PENDING_INVITES, v2::PLAY_DEPOSIT_AMOUNT] {
				let prefix = v2::storage_prefix_of::<T>(name);
				ensure!(
					!unhashed::exists(&prefix) && !unhashed::contains_prefixed_key(&prefix),
					"the migration must remove the storage of the invites and the play deposit"
				);
			}
			ensure!(
				Pallet::<T>::on_chain_storage_version() == 3,
				"the storage version must be 3 after the migration"
			);
			Ok(())
		}
	}

	/// The players as version 3 must store them, as [`MigrateV2ToV3`] records them before it runs.
	#[cfg(feature = "try-runtime")]
	type PreUpgradeState<AccountId> = Vec<(AccountOrPerson<AccountId>, Vec<u8>)>;
}
