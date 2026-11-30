# JAMKB Release and Return on Asset Hub

---

## Table of Contents

1. [Overview](#1-overview)
2. [Architecture Overview](#2-architecture-overview)
3. [Asset Hub Components](#3-asset-hub-components)
   - 3.1 [The JAMKB Asset](#31-the-jamkb-asset)
   - 3.2 [`pallet-jamkb`](#32-pallet-jamkb)
     - 3.2.1 [pallet-jamkb precompile](#321-pallet-jamkb-precompile)
   - 3.3 [pallet-assets access](#33-pallet-assets-access)
   - 3.4 [The Generic AH→JAM Transport](#34-the-generic-ahjam-transport)
4. [Protocols](#4-protocols)
   - 4.1 [Permanent Release](#41-permanent-release)
   - 4.2 [Voluntary Return](#42-voluntary-return)
5. [Message Protocol](#5-message-protocol)
   - 5.1 [Operations, Correlation](#51-operations-correlation)
   - 5.2 [Memo Requirements](#52-memo-requirements)
6. [References](#6-references)
7. [Open Issues](#7-open-issues)

---

## 1. Overview

This document specifies how JAMKB is managed on Asset Hub.

JAMKB is JAM's resource-access token for state footprint: a JAM service may keep
state up to what its balance covers. Asset Hub maintains a 1:1 representation of
that token and provides the management layer for distribution, release, and
return.

### Motivation

The DAO distributes JAMKB, but not on JAM directly. JAM has no user accounts
or transactions, and a service balance moves only through the service's own
code. So JAMKB is represented 1:1 on Asset Hub. There, the DAO can distribute
it by referendum or through contracts that automate distribution. The
managing pallet is exposed to contracts through a precompile, which also lets
them redeem. That allows a secondary market to form around the asset. The
scenarios:

- The DOT DAO deploys an adapter contract that sells JAMKB into private
  ownership; the revenue is burned per Referendum 1926.
- A JAM service team buys JAMKB with DOT and redeems it to its service's
  regular balance. After reducing the service's footprint, the team may
  return the units and sell them.
- A parachain team buys JAMKB to back its parachain's state. After
  freeing the state, the team may sell the units.
- A holder keeps and trades JAMKB in ordinary Asset Hub wallets and DEXes.

### Scope

This document covers:

- The flows: permanent release and return of funds
- The components they use: the JAMKB asset, `pallet-jamkb` and its precompile

This document does not cover leases.

This document does not cover economic policy: how JAMKB is priced, sold or
distributed. Pricing and distribution could live in policy adapters: separate
contracts deployed and replaced by the DAO, holding only a DAO-granted JAMKB
budget. An adapter can implement auctions, broker-style sales, or other
distribution rules. The pallet stays policy-neutral.

---

## 2. Architecture Overview

A JAM service has two balances: a regular balance and a supervisor balance. Both
back the service's state footprint. The service can transfer its regular
balance, but the supervisor balance can be transferred only by the effective
supervisor.

At JAM genesis, the Parachain Service is the only service and holds all
JAMKB units. Asset Hub manages distribution on behalf of the DAO.

Units sent to JAM are burned on Asset Hub; units that come back are minted.
Once every operation has settled and every recorded incoming transfer is
delivered and booked, this holds:

```
PS regular balance = Asset Hub supply + Σ Unclaimed
```

`Unclaimed` holds units booked on Asset Hub and not yet minted (§3.2).

The equation can drift in three cases:

- The Parachain Service does not record an incoming transfer: it cannot pay
  for its queue entry, or its processing fails. The funds stay on the
  Parachain Service and Asset Hub does not see them.
- A failure entry is lost before Asset Hub reads it, because it was evicted
  from `parachain_log`. Asset Hub settles a transfer that never happened.
- A holder burns units on Asset Hub with the `pallet-assets` call `refund`.
  The units stay on the Parachain Service.

The first and the third are detected by comparing the Parachain Service
balance with the Asset Hub supply plus `Unclaimed`, and fixed by governance
with `force_mint`; the second is prevented by the log bound (§3.4).

A deferred transfer is discarded if its destination was ejected before it
was accumulated. The units are burned on JAM. The equation still holds; the
units are gone.

Example flow of a governance permanent release, from enactment through
settlement:

```
━━ Asset Hub block B: execution ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

Governance (Root)
   │  release(target, amount, memo)
   ▼
pallet-jamkb
   │  burns amount from custody, records the operation and adds a
   │  TransferOut to the send queue of the messaging pallet
   ▼
messaging pallet
   │  calls the Parachain Service's
   │  send_upward_message(message_id, TransferOut{..})

━━ B's work report: Accumulate, on-chain on JAM ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

Parachain Service
   │  transfer its balance → target's regular balance
   │  on failure it writes TransferFailed { error } with the message_id
   │  to Asset Hub's parachain_log
   │  records B's header as Asset Hub's para head

━━ Asset Hub block C: a later block, its anchor at or past B's accumulation ━━━━

messaging pallet
   │  reads the para head and parachain_log; the head is B or later, so B
   │  is accumulated; delivers the operation's outcome with log entries
   ▼
pallet-jamkb
   │  records the outcome against the operation; then settles it:
   │  - Failed → amount is minted back to custody
   │  - Confirmed → no further state change
```

---

## 3. Asset Hub Components

### 3.1 The JAMKB Asset

JAMKB is an asset in `pallet-assets`. It is the representation of the DAO's
balance on the Parachain Service. JAMKB has 3 decimals. One plank is one JAM
balance unit, so 1 JAMKB is 1000 units. `CAP` equals 21_000_000 JAMKB
(21 * 10^9 planks). The asset is non-sufficient with `min_balance` 1 plank.

This asset is managed by `pallet-jamkb`, which holds the four privileged
roles (Owner, Issuer, Admin, Freezer).

Governance creates the asset before `pallet-jamkb` deployment, with custody
(§3.2) holding the four roles, and its metadata. It sends custody the DOT
existential deposit and mints `CAP` into it. The deposit creates the
account, so it can receive the asset, and pallet-revive maps it
automatically. Each call that needs a role is dispatched as custody. When
the pallet is deployed, the runtime configures it with the asset id.

Parachain state footprint is backed by the Parachain Service balance; the
Coretime chain sets each parachain's quota. JAMKB moves to the Coretime chain
by reserve transfer. The units stay on Asset Hub in the Coretime chain's
sovereign account. The Coretime chain never grants more quota than the JAMKB
it holds, and lowers the quota before the units backing it leave, so a
release cannot take the Parachain Service below the parachain quotas.

### 3.2 `pallet-jamkb`

`pallet-jamkb` manages JAMKB on Asset Hub and executes asynchronous
cross-system operations through the messaging pallet (§3.4).

It keeps the DAO's undistributed units in one keyless account derived from
its `PalletId`, `py/jamkb`: `custody`, `into_account_truncating()`.

A call that records a transfer to JAM burns the units it sends. Units that
come back to the Parachain Service are minted (§4.2). A mint can fail, for
example into an account with no JAMKB account and no native balance to
create one. The pallet books the amount of a failed mint as `Unclaimed` for
that account (`UnclaimedBooked`), minted later by `claim`. A return below
`MIN_UNCLAIMED` whose mint fails is minted to custody instead. Every
cross-system operation is asynchronous and is finalized by settlement. On
failure the pallet undoes what the call did.

To resolve operations, the pallet receives each operation's outcome from the
messaging pallet (§3.4): its `parachain_log` entries. A failure entry
marks it `Failed`, otherwise it is `Confirmed` (§5.1). The operations are
settled in `on_poll` within its weight budget. A settlement cannot fail. At
most `MAX_UNSETTLED_OPERATIONS` operations are unsettled; past the limit a
call that records one is rejected with `TooManyOperations`.

For voluntary return (§4.2) it receives each `incoming_transfers` bucket
and stores its transfers, in order. `on_poll` books them after settlement,
oldest first, within `RETURN_WEIGHT`. A booking cannot fail, and a stored
return is never dropped. At most `MAX_PENDING_RETURNS` transfers are stored;
the pallet takes a bucket only while there is room for
`MAX_TRANSFERS_PER_BUCKET` (Parachain Service design §3.1) more, and the
others wait on the Parachain Service. The bound, `RETURN_WEIGHT` and the
per-block limit (§3.4) are sized so that in normal operation the Parachain
Service queue stays below `MAX_INCOMING_TRANSFERS`.

After JAM launch, governance checks that the Parachain Service's regular
balance, read from public JAM state at a defined block, equals the Asset Hub
supply (§3.1), and records that block with `attest(anchor)`. The pallet
stores the anchor. Until attested, every call tied to JAM state (`release`,
`redeem`, `force_resolve`, `force_mint`) is rejected with `NotAttested`.
`grant` works before `attest`.

```rust
/// The header hash of the JAM block whose state the balances were checked
/// against. The pallet records it and does not verify it.
type Anchor = Hash;

/// The JAMKB units on JAM at genesis, in planks (§3.1).
const CAP: Balance;

/// The minimum `amount` that can be transferred by `release` and `redeem`.
/// A smaller `amount` is rejected.
const MIN_TRANSFER: Balance;

/// The gas every deferred `TransferOut` carries (§5.2). A destination whose
/// `min_memo_gas` is above it refuses with `GasBelowDestinationMinimum`, and
/// the operation fails.
const MEMO_GAS: u64;

/// The weight `on_poll` spends per block settling operations (§3.2). At
/// least the settlement of the operations one block's send share can carry
/// (§3.4).
const SETTLEMENT_WEIGHT: Weight;

/// The most operations unsettled at once (§3.2): a bound on storage. Above
/// what the messaging pallet can have queued and in flight (§3.4) and what
/// can be resolved and not yet settled (`SETTLEMENT_WEIGHT`), so it is reached
/// only while `on_poll` falls behind. During a multi-block migration
/// `on_poll` does not run. Everything in flight can be resolved and wait;
/// the bound covers it.
const MAX_UNSETTLED_OPERATIONS: u32;

/// The weight `on_poll` spends per block booking returns, after settlement
/// (§3.2). At least the bookings of the transfers one block can deliver
/// (§3.4).
const RETURN_WEIGHT: Weight;

/// The most returns stored at once (§3.2): a bound on storage. At least
/// `MAX_TRANSFERS_PER_BUCKET`. During a multi-block migration `on_poll`
/// does not run; stored returns wait, and further buckets wait on the
/// Parachain Service.
const MAX_PENDING_RETURNS: u32;

/// The least a return whose mint failed must carry to be booked as
/// `Unclaimed` (§3.2); a smaller one is minted to custody.
const MIN_UNCLAIMED: Balance;

/// The id a message is sent with, returned by the messaging pallet (§3.4).
/// It identifies the operation the message belongs to.
type MessageId = u64;

/// A JAM service index.
type ServiceId = u32;

/// Units whose mint to the beneficiary failed (§3.2), awaiting `claim`.
type Unclaimed = Map<AccountId, Balance>;

/// One cross-system operation between Asset Hub and JAM.
struct Operation {
    id: MessageId,                    // the id of its message (§5.1)
    payload: OperationPayload,
    state: OperationState,
}

/// The operation's data payload.
enum OperationPayload {
    /// A governance permanent release (§4.1.1).
    /// One deferred `TransferOut` from the Parachain Service's regular balance
    /// to `target`'s regular balance, with the memo and gas of §5.2.
    ///
    /// Confirmed: no further state change.
    /// Failed: `amount` is minted back to custody (§3.2).
    Release {
        target: ServiceId,
        amount: Balance,              // the units burned for the transfer
        memo: [u8; 128],              // governance's memo (§5.2)
    },
    /// A redemption of holder funds (§4.1.2).
    /// One deferred `TransferOut` from the Parachain Service's regular balance
    /// to `target`'s regular balance, with the memo and gas of §5.2.
    ///
    /// Confirmed: no further state change.
    /// Failed: `amount` is minted back to the holder (§3.2).
    Redemption {
        holder: AccountId,            // the redeemer
        target: ServiceId,
        amount: Balance,              // the units burned for the transfer
        memo: [u8; 128],              // the redeemer's memo (§5.2)
    },
}

/// The state of an unsettled operation; a settled one is removed.
enum OperationState {
    Requested,                        // recorded and queued
    Confirmed,                        // resolved to success; not settled yet
    Failed(TransferError),            // resolved to failure, with the error
                                      // of its `TransferFailed { error }`
                                      // entry (Parachain Service design);
                                      // not settled yet
}

/// The booking class of a return (§4.2).
enum ReturnClass {
    Credited(AccountId),  // minted to the beneficiary
    Unclaimed(AccountId), // the beneficiary cannot receive a mint; `claim`
    Custody,              // owner unknown, or a failed mint below
                          // `MIN_UNCLAIMED`; minted to custody
}

/// Errors.
enum Error {
    NotAttested, Paused, BelowMinTransfer,
    TargetIsParachainService,
    TooManyOperations, Transport, UnknownOperation, WrongState,
    InsufficientBalance, NothingToClaim,
    AlreadyAttested,
}
```

Typed events:

```rust
enum Event {
    /// The genesis attestation is recorded.
    Attested { anchor: Anchor },
    /// Emitted for every operation recorded.
    OperationRequested { id: MessageId, kind: OperationKind },
    OperationConfirmed { id: MessageId },
    /// `error` carries the Parachain Service failure.
    OperationFailed { id: MessageId, error: TransferError },
    /// An amount was booked (§4.2) as `class`, with the raw `memo` of the
    /// incoming transfer. A return booked as `Unclaimed` also emits
    /// `UnclaimedBooked` (§3.2).
    ReturnBooked { source: ServiceId, amount: Balance, class: ReturnClass,
                   memo: [u8; 128] },
    /// A mint to `beneficiary` failed (§3.2); the amount awaits `claim`.
    UnclaimedBooked { beneficiary: AccountId, amount: Balance },
    /// A beneficiary's unclaimed balance was claimed.
    Claimed { beneficiary: AccountId, amount: Balance },
    BudgetGranted { beneficiary: AccountId, amount: Balance },
    ForceMinted { anchor: Anchor, beneficiary: AccountId, amount: Balance },
    Paused,
    Resumed,
}

/// What an operation transfers, as reported in `OperationRequested`: its
/// payload without the memo.
enum OperationKind {
    Release { target: ServiceId, amount: Balance },
    Redemption { holder: AccountId, target: ServiceId, amount: Balance },
}
```

Every call returns `DispatchResult`. The message ids of new operations are
reported in the events. A signed call that records an operation pays the
delivery fee of its message (§3.4) in DOT; through the precompile the
calling contract pays it. A governance call pays no fee.

The common errors are listed in `Error`; a call's doc names only the errors
specific to it.

```rust
// ── Setup and control ──────────────────────────────────────────────────────

/// Records the genesis attestation against JAM state. Origin: governance
/// (Root). At `anchor` the Parachain Service's regular balance equals the
/// Asset Hub supply (§3.2). Mints nothing. Enables operations. Rejected with
/// `AlreadyAttested` when called again.
fn attest(anchor: Anchor);

/// Sets the pallet pause flag. Origin: governance (Root). While set, a call
/// that records an operation or distributes units from custody is rejected.
/// Messages already in the send queue are still processed.
fn pause();

/// Clears the pallet pause flag. Origin: governance (Root).
fn resume();

/// Corrects the Asset Hub supply (§2): an unrecorded return or a holder's
/// burn. Origin: governance (Root). Mints `amount` to `beneficiary`.
/// `anchor` is the JAM block whose balances show the difference; it is
/// reported in `ForceMinted`.
fn force_mint(anchor: Anchor, beneficiary: AccountId, amount: Balance);

/// Resolves an operation whose outcome will never arrive, for example after
/// a forced head (§7). Origin: governance (Root). Sets it to `Confirmed`
/// when `error` is `None`, and to `Failed(error)` otherwise; it then settles
/// as usual. Governance uses it only once the message can no longer be
/// accumulated. A later outcome for the id is ignored. Rejected with
/// `UnknownOperation` when the pallet does not hold `id`, and with
/// `WrongState` when it is not `Requested`.
fn force_resolve(id: MessageId, error: Option<TransferError>);

// ── Distribution from custody ──────────────────────────────────────────────

/// Grants a budget to a policy adapter contract (§1). Origin: governance
/// (Root). Transfers `amount` of undistributed units from the pallet's
/// custody to `beneficiary` on Asset Hub. A budget can return by an
/// ordinary transfer to `custody`.
fn grant(beneficiary: AccountId, amount: Balance);

// ── Permanent release ──────────────────────────────────────────────────────

/// Releases `amount` from custody to `target`. Origin: governance (Root).
/// Burns `amount` from custody and records a `Release` operation. `memo`
/// goes to `target` unchanged (§5.2). Rejected with
/// `TargetIsParachainService` when `target` is the Parachain Service, and
/// with `InsufficientBalance` when custody cannot cover `amount`. A rejected
/// or Failed release is not retried; governance releases again.
fn release(target: ServiceId, amount: Balance, memo: [u8; 128]);

/// Moves the caller's own units to `target`. Origin: any signed account. Burns
/// `amount` from the caller and records a `Redemption` operation with the
/// caller as `holder`. `memo` goes to `target` unchanged (§5.2). Rejected
/// with `TargetIsParachainService` when `target` is the Parachain Service,
/// and with `InsufficientBalance` when the caller cannot cover `amount`.
fn redeem(target: ServiceId, amount: Balance, memo: [u8; 128]);

// ── Returns ────────────────────────────────────────────────────────────────

/// Claims the unclaimed balance to `beneficiary`'s account (§3.2).
/// Origin: any signed account. Mints `Unclaimed[beneficiary]` to
/// `beneficiary`. Rejected with `NothingToClaim` when it is zero, and with
/// the mint's error when the mint fails (§3.2); the unclaimed balance stays
/// booked.
fn claim(beneficiary: AccountId);
```

#### 3.2.1 pallet-jamkb precompile

Contracts access the pallet through a precompile at a fixed address. It
exposes the calls and reads a contract needs. Each precompile function calls
the internal pallet method that holds the logic shared with the dispatchable
of the same name. The call origin is the account that calls the precompile.
Every account in the interface is an AccountId32 passed as `bytes32`. For a
contract, and any unmapped Ethereum account, it is `H160 ++ 0xEE * 12`,
which the System precompile's `toAccountId` returns. A left-padded
`bytes32(uint256(uint160(a)))` is a different account that nobody controls;
a voluntary return with it as the beneficiary loses the units.

No governance call is exposed, and a Root caller is rejected. The precompile
rejects a delegate call and a state-changing call in a read-only frame. A
function that records an operation returns its id. On failure the call
reverts with the pallet error name. The precompile does not emit Solidity
events. A contract follows its operation with `operationState`. A settled
operation is removed. Its outcome is read from the state it changed: the
caller's balance or `claimableOf`.

```solidity
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

address constant JAMKB_ADDR = 0x0000000000000000000000000000000009030000;

interface IJamkb {
    enum OperationState { NotFound, Requested, Confirmed, Failed }

    // -- Holder release --
    function redeem(uint32 target, uint128 amount, bytes32[4] calldata memo)
        external returns (uint64 messageId);

    // -- Returns --
    function claim(bytes32 beneficiary) external returns (uint128 claimed);

    // -- Reads. --
    /// `NotFound` for an id the pallet does not hold: settled, or never issued.
    function operationState(uint64 messageId)
        external view returns (OperationState);
    function claimableOf(bytes32 beneficiary) external view returns (uint128);
    function minTransfer() external view returns (uint128);
}
```

### 3.3 pallet-assets access

`pallet-assets` holds JAMKB. `pallet-jamkb` administers it through the
runtime-internal fungibles traits: `transfer`, `burn_from` and `mint_into`.
Every transfer or burn from custody uses `Preserve`, so custody keeps
`min_balance` and its asset account is never removed. Policy adapters move
their JAMKB balances through the ERC20 precompile.

### 3.4 The Generic AH→JAM Transport

`pallet-jamkb` reaches the Parachain Service through a messaging pallet
that is still to be designed.

#### The messaging pallet requirements

The design of that pallet is outside the scope of this document. The
requirements below are what `pallet-jamkb` needs from it to operate. The
interface is proposed in
[parachain-service#66](https://github.com/paritytech/parachain-service/issues/66).

`pallet-jamkb` queues messages in the messaging pallet, which reports each
operation's outcome to `pallet-jamkb` and delivers the `incoming_transfers`
buckets to it through a hook.

The messaging pallet provides:

- **Outcomes:** the outcome of each operation, once and in send order, in
  the first block whose anchor has the sending block accumulated, with its
  `AccumulateLog` events from the log entries past the parent's anchor.
- **Returns:** the `incoming_transfers` buckets, delivered whole, each once,
  in order, only while `pallet-jamkb` has room (§3.2), and within a
  per-block limit. A bucket not delivered stays in the Parachain Service
  state.
- **Clean-up:** `CleanUpBucketsUpTo`, sent after the delivered
  `incoming_transfers` buckets.
- **Send queue:** FIFO, within 1024 messages and 40 KiB per block, with a
  maximum queued size and a sharing policy between pallets. A pallet's
  share fits any single operation.
- **Delivery fee:** a fee factor that grows geometrically with the queued
  size, as `UpwardDeliveryFeeFactor` does for upward messages. The fee of a
  message is nonzero even when the queue is empty. Every sending pallet
  charges the fee to its signed caller.
- **Gas:** the base cost and the messages of one block fit the accumulate
  gas its work item declares, shared between pallets; a block over it is
  skipped whole. Each message costs its replay; a `TransferOut` adds
  `C_gasT` (Gray Paper), plus the memo gas if deferred. The limit is large
  enough for any single operation, so every queued message is sent;
  messages that do not fit in one block are sent in a later one.
- **Log bound:** on the log entries not yet pruned. Each message counts the
  largest `AccumulateLog` event it can cause, and each block its
  `LogEntry::Accumulate`, until an Asset Hub block whose anchor is past
  them is accepted. The total stays within the 64 KiB log, so no entry is
  evicted before Asset Hub reads it.

---

## 4. Protocols

This section shows the end-to-end protocol only. Origins, validity rules and
immediate local effects are defined in the call reference in §3.2.
Unless stated otherwise, once a call records an operation, the messaging
pallet (§3.4) later sends the queued message and the operation settles
(§3.2).

### 4.1 Permanent Release

A permanent release credits a target service's regular balance.

Units reach a regular balance by two routes: the DAO releases them to a named
service (§4.1.1), or a holder releases their own units (§4.1.2). A market sale
uses the second route: the DAO grants an adapter contract a budget (`grant`),
the adapter sells the units on the Hub, and the buyer releases them.

#### 4.1.1 Governance-initiated Release

Governance releases units from DAO custody.

```
Phase 1: Release      `release(target, amount, memo)` starts delivery to the
                      target's regular balance.
Phase 2: Confirm      The operation settles with one of two outcomes:
                      Confirmed: the credit sits on the target's regular
                      balance, outside DAO control.
                      Failed: JAM rejected the transfer; the units are minted
                      back to custody.
```

#### 4.1.2 Holder-initiated Release

Any holder of spendable units may release their own units to a JAM service,
bypassing governance:

```
Phase 1: Redeem       `redeem(target, amount, memo)` starts delivery to
                      the target's regular balance.
Phase 2: Confirm      The operation settles with one of two outcomes:
                      Confirmed: the credit sits on the target's regular
                      balance.
                      Failed: JAM rejected the transfer; the units are minted
                      back to the holder.
```

### 4.2 Voluntary Return

Any service may return regular JAMKB by a deferred transfer to the Parachain
Service.

```
Phase 1: Submit       A service sends a deferred transfer to the Parachain
                      Service (memo names the beneficiary, §5.2); the
                      Parachain Service queues it in `incoming_transfers`.
Phase 2: Book         pallet-jamkb stores the transfer and later mints
                      the amount:
                      Valid memo: to the beneficiary's Asset Hub account.
                      Any other memo: to custody (§5.2).
```

---

## 5. Message Protocol

### 5.1 Operations, Correlation

An operation is identified by the `MessageId` of its message, unique and
never reused. An operation is resolved when the messaging pallet reports its
outcome and its log entries (§3.4).

A `Release` or `Redemption` sends one `TransferOut` with
`TransferAmount::Exact`. A `TransferFailed` entry in its outcome means it
failed.

### 5.2 Memo Requirements

JAM transfer memos are 128 octets. A redemption and a release carry the
memo their caller supplies, in a format the destination service defines.
Every deferred `TransferOut` carries `MEMO_GAS`. A service that
receives JAMKB from Asset Hub keeps its `min_memo_gas` at or below
`MEMO_GAS`; a transfer to a service above it is refused and undone.

The memo of a transfer to the Parachain Service is a SCALE-encoded
`MemoReason`
([parachain-service#63](https://github.com/paritytech/parachain-service/issues/63)),
the rest zero. Any other memo is malformed. A memo of all zero bytes is
missing. A voluntary return carries `MemoReason::Transfer { target }`, with
the beneficiary account as `target`; an H160 beneficiary is encoded as in
§3.2.1. The amount of any other transfer is minted to custody. This covers
a missing or malformed memo, another `MemoReason` variant, whose amount is
normally 0, and a transfer to the supervisor balance of the Parachain
Service, which arrives with its memo dropped.

---

## 6. References

- [Referendum 1926](https://polkadot.polkassembly.io/referenda/1926):
  burn of all DAO proceeds from JAMKB; no grants, gifts, or below-market loans
- [JAM Gray Paper](https://graypaper.com): formal JAM specification (Gavin
  Wood); this document follows revision
  [`f01d06d`](https://github.com/gavofyork/graypaper/tree/f01d06d5ca6aa10a4a123e185f57f18df908eb12),
  which includes the unreleased junior services change
- [Parachain Service on JAM](https://github.com/paritytech/polkadot-sdk/pull/11883)
- [parachain-service#66](https://github.com/paritytech/parachain-service/issues/66):
  the AH→JAM transport interface
- [DOT DAO and the need for $JAMKB](https://medium.com/polkadot-network/dot-dao-and-the-need-for-jamkb-a069e72e9728):
  Gavin Wood
- [DOT DAOism under JAM: An Island Story](https://medium.com/polkadot-network/dot-daoism-under-jam-an-island-story-efe0d02ee084):
  Gavin Wood

---

## 7. Open Issues

1. **Launch distribution.** At launch the existing parachains receive the JAMKB
   they need; the distribution contract comes later. Referendum 1926 allows
   only selling JAMKB for DOT at market price, with no exception for system
   chains, so a grant to any parachain, system chains included, conflicts with
   it. How the launch allocation is paid for is open.
2. **Forced head.** Coretime's `ParachainSetHead` (Parachain Service design
   §6.3) moves Asset Hub's head, and its state, without accumulating
   anything. JAM's state does not follow, so the accounting diverges.
3. **Transfer to Coretime.** The Coretime chain needs `pallet-assets` with a
   JAMKB asset, its XCM config trusting Asset Hub as the JAMKB reserve, and a
   call that returns units to Asset Hub after lowering the quota. The
   Coretime sovereign account on Asset Hub and each parachain sovereign
   account on Coretime need a DOT balance before the first deposit.
