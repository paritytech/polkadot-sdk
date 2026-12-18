# Bootnode Discovery

Parachains need to communicate offchain using the p2p protocols to fetch messages.

On Polkadot, parachain nodes advertise themselves on the relay chain DHT
([RFC-0008](https://github.com/polkadot-fellows/RFCs/blob/main/text/0008-parachain-bootnodes-dht.md)).

Since JAM doesn't use a DHT, this document highlights the equivalent mechanism in the JAM ecosystem.

## Summary

Parachains publish their bootnodes in their own key-value store in the Parachain Service: a header
under `bootnodes/v1`, and one key per bootnode, `bootnodes/v1/<slot>`, holding a full multiaddress
ending with the `/p2p` suffix and a trusted flag.

Anyone can add a bootnode by placing a deposit; it starts untrusted.
Root can mark a bootnode trusted, after which only root can remove it.

When nodes from other parachains need to exchange offchain messages, they subscribe to the
header, read the slots from the finalized JAM state and use the entries to connect to the target
parachain's nodes.

## Pallet Bootnodes

The bootnodes pallet validates the provided multiaddresses, holds the deposits and keeps the JAM
KV store in step with its own storage.

```rust
#[pallet::config]
pub trait Config: frame_system::Config {
    /// Writes to and removes from the parachain's JAM KV store.
    type Publisher: PublishKv;

    /// Holds the bootnode deposits.
    type Currency: MutateHold<Self::AccountId, Reason = Self::RuntimeHoldReason>;

    /// The overarching hold reason; the deposits are held under `HoldReason::BootnodeDeposit`.
    type RuntimeHoldReason: From<HoldReason>;

    /// Receives slashed deposits, e.g. a treasury; `()` burns them.
    type OnSlash: OnUnbalanced<CreditOf<Self>>;

    /// Deposit held for each bootnode, released when the bootnode is removed.
    #[pallet::constant]
    type BootnodeDeposit: Get<BalanceOf<Self>>;

    /// Maximum number of bootnode slots.
    #[pallet::constant]
    type MaxBootnodes: Get<u32>;

    /// Fork ID of the chain, written to the header; `None` is written as an empty fork ID.
    type ForkId: Get<Option<ForkId>>;
}

pub trait PublishKv {
    /// Apply `writes` in order: set each key to its value, or remove it with `None`. Either all
    /// writes are sent or none are; an error fails the call.
    ///
    /// The implementation must not let any other caller write keys starting with `bootnodes/`,
    /// or the KV store could stop matching the pallet's storage.
    fn publish(writes: &[(&[u8], Option<&[u8]>)]) -> DispatchResult;
}

/// The multiaddress as UTF-8 text.
/// Obtained via: `address.to_string().into_bytes()`.
type TextMultiAddr = BoundedVec<u8, ConstU32<512>>;

/// Fork ID of the chain.
type ForkId = BoundedVec<u8, ConstU32<32>>;

/// Ed25519 public key of the bootnode's peer ID.
type PeerId = [u8; 32];

/// Signed. Adds a bootnode, or re-adds one the caller already owns.
pub fn add_bootnode(origin, address: TextMultiAddr, signature: [u8; 64])
/// Signed. Removes an untrusted bootnode the caller owns.
pub fn remove_bootnode(origin, peer_id: PeerId)
/// Root. Marks a bootnode trusted.
pub fn mark_bootnode_trusted(origin, peer_id: PeerId)
/// Root. Removes any bootnode, trusted or not, slashing its deposit if `slash`.
pub fn force_remove_bootnode(origin, peer_id: PeerId, slash: bool)
/// Signed, by anyone. Rewrites the header and every slot from the pallet's storage.
pub fn republish(origin)
```

### Slots

The pallet keeps one slot per bootnode, up to `MaxBootnodes`:

```rust
pub struct Bootnode<T: Config> {
    /// Account that placed the deposit.
    owner: T::AccountId,
    /// Deposit held from `owner`.
    deposit: BalanceOf<T>,
    /// Binary multiaddress (`address.to_vec()`).
    address: BoundedVec<u8, ConstU32<MAX_BINARY_LEN>>,
    /// Set by `mark_bootnode_trusted`.
    trusted: bool,
}

/// Bootnode in each slot.
type Slots<T> = StorageMap<_, Twox64Concat, u32, Bootnode<T>>;
/// Slot of each peer ID.
type SlotOf<T> = StorageMap<_, Blake2_128Concat, PeerId, u32>;
/// Number of bootnodes; slots `0..SlotCount` are all in use.
type SlotCount<T> = StorageValue<_, u32, ValueQuery>;
/// The header's `version`.
type Version<T> = StorageValue<_, u32, ValueQuery>;
```

Each peer ID in an address has at most one slot.
Slots are dense, so a slot can move when another bootnode is removed; the extrinsics take a peer
ID.

`add_bootnode` with a new peer ID takes slot `SlotCount`, holds `BootnodeDeposit` from the
caller and stores the bootnode as untrusted.
It fails when all `MaxBootnodes` slots are in use.
Lowering `MaxBootnodes` leaves existing slots in place, and new bootnodes are refused until
`SlotCount` drops below it.

`add_bootnode` with a peer ID the caller already owns reuses its slot and rewrites the slot key.
This is how a failed KV write is retried.
A re-add holds no further deposit.
An untrusted bootnode can change its address this way; a trusted one can't, or its owner could
drop the trust and remove it.
A peer ID owned by another account is refused.

`add_bootnode` checks that the bootnode agreed to be listed, so no one can claim a peer ID they
don't run.
The `signature` is the bootnode's Ed25519 signature, made with its peer ID key, over
`b"bootnodes/v1" ‖ genesis ‖ fork_id ‖ SCALE(caller) ‖ address`, where `‖` concatenates raw
bytes:
- `genesis` is the 32-byte genesis hash.
- `fork_id` is SCALE-encoded, so it carries its length.
- `SCALE(caller)` is the caller's account ID, e.g. 32 bytes for `AccountId32`.
- `address` is the binary multiaddress (`address.to_vec()`) with no length prefix, produced by
  the pallet's parser from the submitted text.

The caller, address and fork ID in the payload stop another account replaying the signature after
a removal, pairing the peer ID with a host the operator didn't choose, or replaying it on a fork
with the same genesis.
The pallet checks the signature on every `add_bootnode`, including re-adds, and doesn't store or
publish it.
Operators need a tool that signs this payload with the node key, and the pallet needs a test
vector for it.

`remove_bootnode` releases the deposit and swaps the last bootnode into the freed slot.
It fails on a trusted bootnode.
`force_remove_bootnode` removes any bootnode the same way, releasing the deposit or slashing it
if `slash`.

Each JAM KV key costs `49 + key length + value length` units of the parachain's state balance.
An overwrite charges or refunds only the difference in value length, and removing a key refunds
its whole cost.
The Parachain Service applies a block's upward messages in order, and each refund lands before
the next message is charged.

Removing the bootnode in slot `i`, with `n` bootnodes, writes to the KV store in this order:
1. Remove the key of slot `n - 1`.
2. Write the moved bootnode to slot `i`, unless `i` was the last slot.
3. Write the header with count `n - 1`; the header stays when the count reaches 0.

Step 1 refunds `49 + 17 + moved value length`.
Step 2 overwrites slot `i`, charging at most the moved value's length minus the removed value's;
if slot `i` has no key, it creates one, costing exactly what step 1 refunded.
With both keys present, a removal never needs more balance than the parachain has.

If a write failed earlier, slot `n - 1` or slot `i` may have no key, and step 2 can then fail.
JAM is left with the removed bootnode still in slot `i` and without the moved bootnode.
`republish` repairs this, and anyone can call it.

`mark_bootnode_trusted` sets the trusted flag and rewrites the slot key.

`republish` rewrites slots `0..SlotCount` from the pallet's storage, with a weight covering
`MaxBootnodes` slots.
Keys at or past `SlotCount` need no clean-up: removing a key never fails for lack of balance.

Before storing an address, the pallet parses it and checks that:
- The multiaddress follows the standard format:
  `/<ip4|ip6|dns|dns4|dns6>/<host>/tcp/<port>[/ws|/wss]/p2p/<peerId>`.
- The port is in range 1 to 65535.
- A DNS host is a valid name, not `localhost` and not an IP address.
- The peer ID is an Ed25519 peer ID.

The fork ID contains only letters, digits, `-` and `_`.

### KV Format

The pallet writes two kinds of SCALE-encoded values to the JAM KV store, a header and one per slot:

```rust
/// Under `bootnodes/v1`.
#[derive(Encode, Decode)]
pub struct BootnodesHeader {
    /// Genesis hash of the chain.
    genesis: [u8; 32],
    /// Fork ID of the chain.
    fork_id: ForkId,
    /// Number of slot keys to read, `SlotCount`.
    slot_count: u32,
    /// Incremented on every call that writes to the KV store.
    version: u32,
}

/// Under `bootnodes/v1/` followed by the slot index as a little-endian `u32`.
#[derive(Encode, Decode)]
pub struct BootnodeEntry {
    /// Binary representation of the multiaddress (`address.to_vec()`).
    address: BoundedVec<u8, ConstU32<MAX_BINARY_LEN>>,
    /// Whether root marked this bootnode trusted.
    trusted: bool,
}
```

The pallet has access to the genesis hash under `frame_system::Pallet::<T>::block_hash(0)`, which is
never pruned.
Addresses are stored in their binary format, where each protocol consists of a code number followed
by its raw value.
The format is similar to authority discovery on DHT records and is obtained by calling
`address.to_vec()`.
`MAX_BINARY_LEN` is 302 bytes, the longest address the validation rules allow.

Every call that writes to the KV store rewrites the header last, with `version` incremented,
even when only a slot changed.
A runtime upgrade that changes `ForkId` leaves the header stale until the next write or
`republish`.

At their largest, the header costs `49 + 12 + 73 = 134` units and a slot costs
`49 + 17 + 305 = 371` units.

`BootnodeDeposit` deters spam; it doesn't fund the parachain's JAM state balance.
The parachain team must keep enough state balance in the Parachain Service to cover
`134 + 371 × MaxBootnodes` units; a conservative deposit floor is `505` units in the parachain's
currency, counting the header, which the chain pays for only once.

A KV write that the parachain's state balance can't cover is skipped without failing the call.
The Parachain Service records it in the parachain's JAM log as
`InsufficientStateBalance { SetKV { key_hash } }`.
If the write failed, the owner re-adds the bootnode or calls `republish`; failures show in JAM or
that log.

A KV write is an upward message sent by an immediate host call and isn't undone if the call
fails, so `publish` checks the whole budget, in bytes and in messages (at most 1024 per work
report), and runs last in each call; otherwise a failed removal could delete a slot in JAM that
the pallet still holds.
`pallet-jam-kv` sends one message at a time, so it needs a `send_all` that checks the total first.

### Weights

Each call is benchmarked for its pallet storage accesses, the hold, release or slash, and up to
three KV messages with addresses of up to `MAX_BINARY_LEN` bytes.
`republish` is benchmarked for `MaxBootnodes + 1` writes.
`add_bootnode` also pays for the signature check.
The Parachain Service's gas for applying the messages is charged to the work report, not to the
call.

## Consumers

A node reads its own parachain's bootnodes to bootstrap its network, or another parachain's for
offchain messaging, by subscribing to that parachain's header.
When `version` changes, it reads the slot keys `0..slot_count` from the same finalized state as
that header, so a swap-remove between reads can't lose or duplicate an entry.
`slot_count` is set by another parachain, so the reader caps it at its own limit.
It skips missing slots, entries it can't decode, and duplicate peer IDs.
If any entry is trusted, the reader ignores the untrusted ones, though it may fall back to them
when no trusted bootnode can be dialled, depending on its use case.
Root should keep at least two bootnodes trusted, since an offline or stale trusted set leaves
strict readers nothing to dial.

By default, addresses containing non-global (private) IP addresses are ignored on production
networks unless the `--allow-private-ip` flag is specified.

For every external parachain a node wants to communicate with, a client-mode `Kademlia` instance is
created at runtime.
A client-mode Kademlia instance does not respond to inbound requests and is not advertised as a
supported protocol.
This prevents it from polluting the target parachain's DHT.

The header contains both the genesis hash and the fork ID of the target parachain.
These values are used to generate the `/<genesis>/<fork_id>/kad` protocol name for the `Kademlia`
instance, with the genesis hash in hex; an empty fork ID gives `/<genesis>/kad`.
The multiaddresses from the slots are used to populate the routing table, ensuring that discovery
queries use the bootnodes to find further peers on that network.

Finally, it is possible for peers to remain connected at the litep2p network backend, while being
evicted from the runtime `Kademlia` routing table.
The node maintains an independent record of discovered peers that is used to issue requests for
offchain messaging.

## Open Questions

- An owner can call `remove_bootnode`, and get the deposit back, while root's
  `force_remove_bootnode` with `slash` is still pending, e.g. in a referendum.
  Should the deposit be released only after an unbonding delay, during which root can still slash?
- A trusted bootnode can't change its address without root removing it and marking it trusted
  again.
  Should a trusted bootnode be able to change its address and stay trusted, perhaps as part of
  allowing several addresses per peer ID?
- Each peer ID has one slot with one address, so an operator can't publish both a `/tcp` and a
  `/wss` address for the same node.
  Should a slot hold several addresses for one peer ID?

## Other Ideas Explored

- **A non-refundable deposit that funds JAM.**
  `add_bootnode` would take `BootnodeDeposit` as a fee paid to a pallet account, and the team or an
  XCM transfer to the Coretime chain would use it to raise the parachain's state balance.
  Only the Coretime chain can change that balance, with `ParachainSetStateBalance`, which
  overwrites the total, and it has no call yet that sells state balance.
  Removing a bootnode would refund nothing, so there would be no slashing, and the fee would need
  to be close to a bootnode's JAM cost rather than a large deterrent.
- **Kademlia-style eviction of untrusted bootnodes.**
  When the slots are full, keep the bootnodes whose peer IDs are closest by XOR distance.
  Kademlia measures from each node's own peer ID and keeps only live peers; the slot list is
  shared by every reader, and the pallet can't check liveness.
  A fixed reference, such as a hash of the genesis and fork ID, doesn't help: Ed25519 keys are
  free, so an attacker can generate peer IDs close to it and evict real bootnodes.
