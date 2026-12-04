# Bootnode Discovery

Parachains need to communicate offchain using the p2p protocols to fetch messages.

On Polkadot, parachain nodes advertise themselves on the relay chain DHT
([RFC-0008](https://github.com/polkadot-fellows/RFCs/blob/main/text/0008-parachain-bootnodes-dht.md)).

Since JAM doesn't use a DHT, this document highlights the equivalent mechanism in the JAM ecosystem.

## Summary

Parachains publish their bootnodes in their own key-value store in the Parachain Service.
A header under the key `bootnodes/v1` holds the chain's genesis hash, its fork ID and the number of
bootnode slots.
Each bootnode lives in its own slot key, `bootnodes/v1/<slot>`, as a full multiaddress ending with
the `/p2p` suffix and a trusted flag.

Adding a bootnode is permissionless: anyone can add one by placing a deposit, and the new bootnode
is untrusted.
Root can mark a bootnode trusted, after which only root can remove it.

When nodes from other parachains need to exchange offchain messages, they read the header and the
slots from the finalized JAM state and use the entries to connect to the target parachain's nodes.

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

    /// The overarching hold reason.
    type RuntimeHoldReason: From<HoldReason>;

    /// Deposit held for each bootnode, released when the bootnode is removed.
    #[pallet::constant]
    type BootnodeDeposit: Get<BalanceOf<Self>>;

    /// Maximum number of bootnode slots.
    #[pallet::constant]
    type MaxBootnodes: Get<u32>;

    /// Fork ID of the chain, written to the header.
    type ForkId: Get<Option<ForkId>>;
}

pub trait PublishKv {
    /// Apply `writes` in order: set each key to its value, or remove it with `None`. Either all
    /// writes are sent or none are; an error fails the call.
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
```

A bootnode is identified by the peer ID in its address, so each peer ID has at most one slot.
The slots are dense: a bootnode's slot can change when another bootnode is removed, so the
extrinsics take a peer ID rather than a slot.

`add_bootnode` with a new peer ID takes slot `SlotCount`, holds `BootnodeDeposit` from the
caller and stores the bootnode as untrusted.
It fails when all `MaxBootnodes` slots are in use.
Lowering `MaxBootnodes` leaves existing slots in place, and new bootnodes are refused until
`SlotCount` drops below it.
The pallet writes the new slot key, then the header with the new count.

`add_bootnode` with a peer ID the caller already owns reuses its slot and rewrites the slot key,
then the header, in the KV store.
This is how a failed KV write is retried.
A re-add doesn't hold the deposit again; the caller pays only the call's weight.
An untrusted bootnode can change its address this way.
A trusted bootnode's address can't be changed: only root can remove a trusted bootnode, and
changing its address would let the owner drop its trust and remove it.
A peer ID owned by another account is refused.

`add_bootnode` checks that the bootnode agreed to be listed.
The `signature` is the bootnode's Ed25519 signature, made with its peer ID key, over
`b"bootnodes/v1" ‖ genesis ‖ SCALE(caller) ‖ binary address`.
The pallet checks it on every `add_bootnode`, including re-adds, and doesn't store or publish it.
A new address needs a new signature.
Without the check, anyone could list a peer ID they don't run and block its operator from adding
it.
The caller's account is part of the payload, so after a removal no one else can re-add the
bootnode by replaying the signature from the earlier call.
The address is part of the payload, so the caller can't pair the peer ID with a host the
operator didn't choose.

`remove_bootnode` releases the deposit and swaps the last bootnode into the freed slot.
It fails on a trusted bootnode.
`force_remove_bootnode` removes any bootnode the same way.
It releases the deposit to the owner, or slashes it when `slash` is set, so root can make filling
the slots with throwaway keys cost the deposit.

Removing the bootnode in slot `i`, with `n` bootnodes, writes to the KV store in this order:
1. Remove the key of slot `n - 1`.
2. Write the moved bootnode to slot `i`, unless `i` was the last slot.
3. Write the header with count `n - 1`, or remove it when `n - 1` is 0.

Step 1 refunds `49 + 17 + moved value length`.
Step 2 charges at most the moved value's length minus the removed value's, which that refund
covers.
Step 3 keeps the header the same size.
So when slot `n - 1` has a key, a removal never needs more JAM balance than the parachain already
has.

If the add of the last bootnode failed, slot `n - 1` has no key and step 1 refunds nothing.
Step 2 can then fail, leaving the removed bootnode in slot `i` in JAM.
The moved bootnode's owner repairs this by re-adding it, which rewrites slot `i`.

`mark_bootnode_trusted` sets the trusted flag and rewrites the slot key.
Calling it again on a trusted bootnode rewrites the key, which retries a failed write.

Before storing an address, the pallet parses it and ensures it is valid:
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

The header is rewritten on every add and removal.
A runtime upgrade that changes `ForkId` leaves the header stale until then, so it should republish
the header.

A failed add can leave a slot below `slot_count` with no key, so readers skip missing slots.

Each key costs `49 + key length + value length` units of the parachain's JAM state balance.
An overwrite charges or refunds only the difference in value length, so an overwrite of equal
length is free, and removing a key refunds its whole cost.
The Parachain Service applies a block's upward messages in order, and each refund lands before
the next message is charged.

At their largest, the header costs `49 + 12 + 69 = 130` units and a slot costs
`49 + 17 + 305 = 371` units.

`BootnodeDeposit` is an anti-spam deposit.
It doesn't fund the parachain's JAM state balance, which the parachain keeps topped up.
A sensible floor is the JAM cost a bootnode adds, `130 + 371 = 501` units, converted to the
parachain's currency.

Because setting a value in the KV store can fail silently with insufficient balance, the owner of
a bootnode is responsible for checking the state in JAM and re-adding the bootnode if the write
failed.

A KV write is sent as an upward message by an immediate host call, so it isn't undone if the call
later fails.
`PublishKv` therefore checks the block's message budget for all of a call's writes before sending
any of them, and `publish` is the last step of each call that can fail.
Otherwise a removal could send the deletion of the last slot, then fail and roll back the
pallet's storage, leaving JAM without a bootnode the pallet still holds.
`pallet-jam-kv` sends one message at a time, so it needs a `send_all` that checks the total first.

### Weights

The deposit deters spam; the weight pays for executing the call on the parachain.
Each call is benchmarked for its pallet storage accesses, the hold, release or slash, and up to
three KV messages with addresses of up to `MAX_BINARY_LEN` bytes.
`add_bootnode` also pays for the signature check.
The Parachain Service's gas for applying the messages is charged to the work report, not to the
call.

## Consumers

A node can read its own parachain's bootnodes and use them to bootstrap its own network.
A reader reads the header, then the slot keys `0..slot_count`, all from the same finalized state,
so a swap-remove between reads can't lose or duplicate an entry.
`slot_count` is set by another parachain, so the reader caps it at its own limit.
It skips missing slots, entries it can't decode, and duplicate peer IDs.
If any entry is trusted, the reader ignores the untrusted ones; untrusted entries are used only
when the chain has no trusted bootnodes.
For offchain messaging with other parachains, a node subscribes to JAM's KV store changes,
tracking the keys of any parachain it needs to fetch payloads from.

By default, addresses containing non-global (private) IP addresses are ignored on production
networks unless the `--allow-private-ip` flag is specified.

For every external parachain a node wants to communicate with, a client-mode `Kademlia` instance is
created at runtime.
A client-mode Kademlia instance does not respond to inbound requests and is not advertised as a
supported protocol.
This prevents it from polluting the target parachain's DHT.

The header contains both the genesis hash and the fork ID of the target parachain.
These values are used to generate the `/genesis/fork_id/kad` protocol name for the `Kademlia`
instance.
The multiaddresses from the slots are used to populate the routing table, ensuring that discovery
queries use the bootnodes to find further peers on that network.

Finally, it is possible for peers to remain connected at the litep2p network backend, while being
evicted from the runtime `Kademlia` routing table.
The node maintains an independent record of discovered peers that is used to issue requests for
offchain messaging.

## Open Questions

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
  In Kademlia each node measures distance from its own peer ID, so every routing table differs,
  and peers are kept only while they answer.
  The slot list is one list shared by every reader, so there is no peer ID to measure from.
  A fixed reference, such as a hash of the genesis and fork ID, doesn't help: Ed25519 keys are
  free, so an attacker can generate peer IDs close to it and evict real bootnodes.
  The pallet also can't check whether a peer is alive.
