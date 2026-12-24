# Speculative Messaging on JAM: Inclusion Tier

Parachains on JAM's Parachain Service exchange messages offchain rather than routing payloads
through the relay or Parachain Service.
Receiving collators fetch messages directly from the sender's nodes, include them in a block, and
prove them against a cryptographic
root the sender previously committed to JAM.

The primitives and encoding rules described here are implemented in
`cumulus/primitives/spec-messaging`.

## 1. Architecture and Terminology

Throughout the document, A is the sending parachain and B is the receiving parachain.

| Term | Meaning |
|---|---|
| Stream | An append-only Merkle Mountain Range (MMR) of payloads, identified by a `StreamId`. |
| Register | B's latest `Register` leaf on an acknowledgment stream. It tells A how far B has consumed and the lane's current status. |
| Candidate | A single Parachain Service work item. Extrinsic 0 is its PoV, which holds its blocks and its lifts. |
| `TargetRoot` | A `StreamsRoot` selected from A's settlement ring at the anchor block, used to verify incoming messages for a candidate.  |
| Cursor | The next leaf position a chain will read from an inbound stream. |
| Lift | Work-item data (MMR extension and Patricia trie proof) proving that the stream state consumed by B is a valid prefix of A's stream under `TargetRoot`. |


### End-to-End Flow

```
┌─ Sender A ────────────────┐     ┌─ Parachain Service ───────┐     ┌─ Receiver B ──────────────┐
│                           │     │                           │     │                           │
│ Appends payloads to       │────▶│ Accumulates A's candidate │────▶│ Collator fetches messages │
│ stream MMRs               │     │ and pushes StreamsRoot    │     │ from A's serving nodes    │
│                           │     │ into A's settlement ring  │     │                           │
│ Emits StreamsRoot in      │     │                           │     │ Picks TargetRoot from A's │
│ SPMS header digest        │     │                           │     │ ring and verifies fetches │
│                           │     │                           │     │                           │
│ Refine declares root      │     │                           │     │ Builds block with         │
│ (host call 204)           │     │                           │     │ verified inherent data    │
└───────────────────────────┘     ├───────────────────────────┤     ├───────────────────────────┤
                                  │                           │     │                           │
                                  │ Accumulates B's candidate │◀────│ Refine verifies lifts     │
                                  │ only if every declared    │     │ under TargetRoot and      │
                                  │ root exists in sender's   │     │ declares (A, TargetRoot)  │
                                  │ settlement ring           │     │ (host call 205)           │
                                  └───────────────────────────┘     └───────────────────────────┘
```

## 2. Streams and Proofs

### Hashing

All hashes use **BLAKE2b-256** prefixed with a single-byte domain tag so hashes from one context
cannot collide with another.
Unless noted otherwise, integers use SCALE little-endian encoding.

| Tag | Name | Preimage | Notes |
|---|---|---|---|
| `0x01` | Message leaf | `0x01 ‖ 0x00 ‖ payload` | `0x00` is the leaf version. Source, stream, and position are bound by tree position rather than the preimage. |
| `0x02` | MMR inner node | `0x02 ‖ left ‖ right` | Merges two MMR child hashes. |
| `0x03` | Bagging step | `0x03 ‖ acc ‖ peak` | Folds MMR peaks into a single root. |
| `0x04` | `MmrRoot` | `0x04 ‖ leaf_count (u64) ‖ bag(peaks)` | Includes `leaf_count` because peak hashes do not encode height and could otherwise collide across different counts. |
| `0x05` | Trie leaf | `0x05 ‖ stream_key ‖ MmrRoot` | Binds a stream's `MmrRoot` to its 8-byte key. |
| `0x06` | Trie inner node | `0x06 ‖ split_bit (u8) ‖ left ‖ right` | `split_bit` is the key bit that selects left or right. Hashing it stops one root from committing two `MmrRoot`s for the same stream. |

Peak bagging `bag(peaks)`
- No peaks: 32 zero bytes (`[0u8; 32]`).
- One peak: The peak hash itself.
- Multiple peaks: Initialize `acc` to the lowest peak, then iterate upward through each higher peak
  `P` via `acc = H(0x03 ‖ acc ‖ P)`. Note that `acc` (the right side) comes first. This reverses the
  usual `left ‖ right` order on purpose to match `bagging_peaks_hashes` in `mmr_lib`.

### Stream Identifiers

```rust
enum StreamId {
    Channel { recipient: ParaId, domain: u8, num: u16 },
    Ack { recipient: ParaId, domain: u8, num: u16 },
    // All other variants are reserved and rejected
}
```

Trie keys use the compact 8-byte form (`to_bytes()`) with integers encoded in big-endian. SCALE
encoding is used only on the wire.

Each lane from A to B has two streams:
  1. A's `Channel { recipient: B, domain, num }` (carries messages from A to B).
  2. B's `Ack { recipient: A, domain, num }` (carries B's `Register` updates back to A).


Domains are assigned by this spec (section 4). Lane numbers are chosen by governance on both
chains. A chain cannot open a channel to itself.

### Frontiers, StreamsRoot, and Extension Proofs

- `MmrFrontier { leaf_count, peaks }` is the compact MMR state ordered largest peak first. A
  frontier from an untrusted source is only valid if `leaf_count <= 2^48` and it has one peak per
  set bit in `leaf_count`.
- `StreamsRoot` is a binary Patricia trie mapping every active 8-byte stream key to its `MmrRoot`.
  This includes every stream the chain has ever written to. An inner node splits its keys at
  `split_bit`, the first bit where they differ. Bit 0 is the most significant. Keys with a 0 at
  `split_bit` go left and the others go right.
- `StreamProof` is a path from a leaf up to the root made of `(split_bit, sibling)` pairs. Verifiers
  must reject any proof where the `split_bit` values are not strictly decreasing.
- A block that writes to at least one stream puts exactly one
  `DigestItem::Consensus(*b"SPMS", StreamsRoot)` in its header digest. Blocks with no stream writes
  add nothing.
- `MmrExtensionProof { leaf_count, connecting_nodes }` moves a stream frontier from `n1` leaves to
  its `MmrRoot` at `n2 = leaf_count` leaves.
  - Contains at most 48 nodes and no explicit positions, since positions are worked out from
    `(n1, n2)`.
  - If `n2 == n1`, `connecting_nodes` must be empty. This is the identity proof.
  - It is invalid if `n2 < n1`, or if `n2 == n1` but there are nodes, or if `n2 > 2^48`.
  - When `n1 == 0`, `connecting_nodes` is just the MMR peaks at `n2` highest first. Otherwise it
    follows the ancestry proof from `mmr_lib`, with the peaks to the right of the old frontier
    bagged into a single node (see `MmrExtensionProof::calculate_root`).

## 3. JAM Parachain Service Integration

### Host Calls

During candidate validation in Refine, validation code declares messaging roots to the Parachain
Service via two host calls:

1. `set_messages_streams_root(root)` (index 204) declares the last `StreamsRoot` published by
   the candidate.
2. `set_messages_requires_roots(entries)` (index 205) declares the `(ParaId, StreamsRoot)` pairs
   consumed by the candidate.

Refine fails if either call is made twice, or if `entries` in call 205 contain more than 32 sources
(`MAX_REQUIRES_SOURCES`), contains a duplicate `ParaId` or includes the candidate's own `ParaId`.

### Settlement Ring

During Accumulate, JAM pushes each enacted `StreamsRoot` into that parachain's settlement ring,
which holds its 64 most recently inserted distinct roots.

Accumulate rejects a candidate unless every `(ParaId, StreamsRoot)` pair declared via host call 205
exists in the source parachain's settlement ring at accumulation time.

## 4. Channel Protocol and Lifecycle

### Data Types

```rust
enum ChannelMessage {
    Data(Vec<u8>),
    Close,
}

struct Register {
    up_to: MessagePosition,
    status: RegisterStatus,
}

enum RegisterStatus {
    Open { max_message_size: u32 },
    Closing,
    Closed,
}
```

- Channel leaves are SCALE-encoded `ChannelMessage` values and register leaves are SCALE-encoded
  `Register` values. Trailing bytes are forbidden.
- Encoded leaves cannot exceed 102,400 bytes.
- `up_to` is the number of channel leaves B has consumed, including the final `Close`. B's
  execution queue may still hold messages below it.

### Domains and Lanes

A lane is a single-use channel from A to B, identified by `(domain, num)` for that direction. It is
opened once and closed once, and a closed lane never reopens.

- The `domain` fixes the application and the encoding of its leaves, which never changes and is
  the same on every chain. Domain 0 is XCM with the encoding in this section, which is version 0,
  and carries every XCM version inside `VersionedXcm`. A new encoding or application gets a new
  domain, assigned by this spec.
- `num` separates successive lanes of one domain. Each end keeps the highest `num` it has used per
  peer, direction and domain, and opens or accepts only numbers above it. Gaps are allowed, for
  example to skip a lane B never accepted or lanes used before a reset. Numbers never wrap, so a
  number is never reused and lanes are ordered.
- A chain that loses its lane state, through a forced head reset or a new genesis, opens or accepts
  only numbers above every number either end has used for that peer, direction and domain, because
  the old streams still verify under roots in the settlement ring.
- Once an end is done with a lane, it deletes its runtime state for it, except the MMR frontier of
  the stream it wrote. A is done once it has applied `Closed` or force-closed the lane. B is done
  once it has published `Closed`. The lane's stream keys stay in `StreamsRoot`, and a node that
  seeds its message store after warp sync rebuilds `StreamsRoot` from every stream's frontier.

Channel management calls require a runtime-configured privileged origin:

- A: `open(B, domain, num)`, `close(B, domain, num)` and `force_close(B, domain, num)`. `open()`
  also closes A's previous lane to B in that domain if A has not closed it.
- B: `accept_open_channel(A, domain, num, max_message_size)`,
  `raise_max_message_size(A, domain, num, max_message_size)`, `close_inbound(A, domain, num)` and
  `force_close_inbound(A, domain, num)`.

### Lifecycle

```
          accept_open_channel          close_inbound              Close leaf
  (none) ────────────────────▶ Open ───────────────────▶ Closing ─────────────▶ Closed
                               │ ↺ raise_max_message_size                       ▲
                               └──────── Close leaf, or force_close_inbound ────┘
                                         (force_close_inbound also from Closing)
```

### Receiver State Transitions

A size is valid if it is at most 102,400 bytes and at most the largest message B's message queue
accepts.

| B's lane state | Call or next leaf | New state | Effect |
|---|---|---|---|
| None | `accept_open_channel` with `num` above B's highest and a valid size | Open | Starts at position 0 and publishes `Open { max_message_size }`. |
| Open | `raise_max_message_size` with a valid size no smaller than the current one | Open | Publishes `Open` with the new size. |
| Open | `close_inbound` | Closing | Keeps consuming in order. |
| Open, Closing | `Data` within the lane's size | Unchanged | Consumed and queued for execution. |
| Open, Closing | `Close` | Closed | Consumed. Any later leaves in the same inherent item are inadmissible. |
| Open, Closing | Any other leaf | Unchanged | **Protocol violation.** The leaf is inadmissible and the lane halts until B upgrades or force-closes it. |
| Open, Closing | `force_close_inbound` | Closed | Stops at the current cursor. The unconsumed tail is abandoned, and queued messages stay. |
| Any | Any other call | Unchanged | The call fails. |

- B consumes the lanes of one peer and domain one at a time, in `num` order, into one execution
  queue for that peer and domain. It lists only the oldest Open or Closing lane in
  `consumed_streams()`, and only while that queue is under `MaxQueueFootprint`.
- B publishes `Register { up_to, status }` whenever `up_to`, the status or the size changes.
- A runtime upgrade of B must keep admitting every leaf A was entitled to send on an Open or
  Closing lane, under the domain's encoding and the lane's current size.

### Sender

- `open()` starts A reading B's register on the lane. A may skip intermediate registers, so its
  first applied register can be `Open`, `Closing` or `Closed`.
- `sent` is the number of leaves A has appended to a lane. A applies a register if it decodes and,
  unless it is `Closed`, `up_to` does not decrease and `up_to <= sent`. A applies `Open` only as
  its first register or after an `Open` with a size no larger. Any other register is inadmissible.
- A sends `Data` only while it has not appended `Close` on the lane, the latest applied register
  is `Open`, `sent - up_to < MaxInFlight`, and the encoded leaf fits the applied size.
- A appends `Close` once, on `close()` or on applying `Closing`. `MaxInFlight` does not hold it
  back. After appending `Close` or applying `Closed`, A appends nothing more on the lane.
- A reads B's register until it is done with the lane. `force_close()` ends a lane B never closes
  and abandons whatever B has not consumed.

### XCM Binding on Domain 0

- Only A's XCM router writes to domain 0. It sends on A's newest domain 0 lane toward B, and fails
  while A cannot send `Data` there.
- Each `Data` leaf holds one SCALE-encoded `VersionedXcm<()>`. A encodes it with its
  `SafeXcmVersion` until XCM version discovery, over a return route from B to A, finds B's
  supported version.
- B queues the XCM in order and executes it with origin `(1, Parachain(A))`. B does not parse the
  XCM when admitting the inherent, so malformed XCM is consumed and handled at execution.
- Queue order holds across all of A's domain 0 lanes, because B consumes them in `num` order into
  one queue. A forced close loses only the unconsumed tail.
- To move to a new lane, A's governance calls `open()` on it and B's governance accepts it, in
  either order. B consumes the new lane once the old one is Closed.

## 5. Parachain Runtime

### Runtime API (`SpecMsgApi` v1)

Defined in `cumulus-primitives-spec-messaging`, next to the types it returns. Runtimes that do not
expose this API have offchain messaging disabled.

```rust
trait SpecMsgApi {
  fn outbound_messages() -> Vec<(StreamId, Vec<Payload>)>;
  fn outbound_frontiers() -> Vec<(StreamId, MmrFrontier)>;
  fn consumed_streams() -> ConsumedStreams;
  fn max_touched_streams() -> u32;
  fn consumption_record() -> ConsumptionRecord;
  fn outbound_up_to() -> BTreeMap<OutChannelId, MessagePosition>;
}

struct ConsumedStreams {
    channels: BTreeMap<InChannelId, MmrFrontier>,       // cursor = frontier.leaf_count
    registers: BTreeMap<OutChannelId, MessagePosition>, // cursor = last read position + 1, or 0
    events: BTreeMap<BroadcastId, MessagePosition>,     // reserved (empty)
}

struct ConsumptionRecord {
    entries: BTreeMap<ParaId, Vec<(StreamId, Interval)>>, // sorted and unique
}

struct Interval {
    start: MmrRoot,
    end: MmrFrontier,
}
```

- `outbound_messages()` returns every stream written during the block in key order, with payloads in
  position order.
- `outbound_frontiers()` returns the frontier of every stream in the `StreamsRoot` trie after the
  block's sends, in key order. A node without earlier state seeds its message store from it.
- `outbound_up_to()` exposes the latest applied `up_to` for every outbound lane A is not done with,
  so serving nodes can prune acknowledged payloads at finalized blocks while keeping the frontier
  to serve proofs.

### Local Pallet Constants

| Constant | Meaning |
|---|---|
| `MaxInFlight` | Maximum unacknowledged leaves (`sent - up_to`) per outbound channel. |
| `MaxQueueFootprint` | Maximum ready pages in B's execution queue for one peer and domain. |
| `MaxTouchedStreams` | Maximum streams a single block's inherent may read. |
| `MaxInboundMessagesPerItem` | Maximum payloads allowed in a single inherent stream entry. |


### Outbound Finalization (`on_finalize`)

1. While the block runs, `send` appends each payload to a per-stream storage entry. These entries
   stay in the block's post-state, so `outbound_messages()` at a block hash can read them. The next
   block clears them at its first send or its `on_initialize`, whichever comes first. A payload's
   position is `frontier.leaf_count + pending_index`.
2. In `on_finalize`, the pallet:
  - publishes any changed registers
  - computes updated `MmrRoot`s
  - updates the `StreamsRoot` trie
  - emits the `SPMS` consensus digest
  - updates stored frontiers.

3. Callers pay the weight for their append and trie path updates. Any runtime-level per-block send
   cap must exclude sends triggered by the messaging inherent and register publications.

### Messaging Inherent (`specmsg0`)

```rust
struct MessagingInherentData {
    channels: BTreeMap<InChannelId, Vec<Payload>>,  // starting from cursor
    registers: BTreeMap<OutChannelId, LossyRead>,   // exactly 1 Register payload
    events: BTreeMap<BroadcastId, LossyRead>,       // must be empty
}

struct LossyRead {
    frontier: MmrFrontier,
    payloads: Vec<Payload>,
}
```

- The inherent's dispatch class is Mandatory. A block that consumes messages or registers carries it
  exactly once, and any other block omits it. `create_inherent` builds it and import accepts it
  only in the first block of a candidate, so one lift per stream proves everything the candidate
  consumed. Every `BTreeMap` must decode with strictly increasing keys.
- An item is one entry of `channels` or `registers`. Import rejects the block unless the inherent
  stays within `MaxTouchedStreams` and 32 sources, and every item meets these conditions:
  - It is listed in `consumed_streams()` and is non-empty
  - It stays within `MaxInboundMessagesPerItem` and `MaxQueueFootprint`
  - Its channel leaves follow the receiver B transition table, or its register is admissible
  - Register reads start at or above the stream's cursor
- Admission checks read only the messaging pallet's storage and queue ready pages. Earlier inherents
  must not modify these so block building and block import reach identical admission decisions.

### Weight and PoV Budgeting


- After `on_initialize`, the runtime calculates the inherent's budget for both `ref_time` and
  `proof_size`. It starts from the block's max weight and subtracts the weight already used, the
  reserves for other inherents, and `MaxServiceWeight` if a multi-block migration is running. FRAME
  does not cap the weight of Mandatory inherents, so import rejects any block that goes over this
  budget.
- The inherent's weight covers one register publish per inbound channel item and one send per
  register read. Its encoded bytes count toward the PoV size.
- Lifts sit in the PoV outside the blocks, so the inherent also reserves `proof_size` for them,
  using the Appendix A bounds: 3,660 B per stream it reads, 8 B per source and 2 B once. The
  reservation is Mandatory weight that is never refunded. Import rejects the block if the
  inherent's weight plus the reservation exceeds the budget. A block that reads no streams
  reserves nothing.
- `create_inherent` cuts each item to its longest prefix that meets the item conditions above, then
  trims the items to fit the stream and source limits, the weight budget (lift reservation included)
  and the remaining Mandatory block length. It drops any item that either step leaves empty.
- The runtime's maximum block `proof_size`, summed over a candidate's blocks, must leave enough room
  under the JAM work-package limit for resubmission data.

### Refine Validation (`jam_validate_block`)

The validation code runs the candidate's blocks in Refine:
- It reads the SPMS digests and consumption records during execution.
- After execution:
  - The validation code calls `set_messages_streams_root` with the last digest's root if present
  - If the first block's consumption record is not empty, the validation code decodes the PoV's
    lifts as `Vec<(ParaId, Vec<RequiresLift>)>` with sources strictly increasing and one lift per
    recorded stream
- For each `RequiresLift { advances, extension, tree_proof }`:
   - Verify `advances` is empty.
   - Apply `extension` to the stream's recorded interval `end` frontier, then walk `tree_proof`
     using the stream key.
   - Verify that all streams from the same source `ParaId` resolve to the exact same `StreamsRoot`,
     then pass all `(ParaId, StreamsRoot)` pairs to `set_messages_requires_roots` (205).
- Any decoding error, missing/extra lift, non-empty `advances`, consumption by a later block, or
  failed proof check causes Refine to panic without writing a log entry

## 6. Fetch Protocol

- Messages are fetched from the request-response protocol on `/{jam_genesis_hash}/spec-msg/fetch/1`.
- Receiving nodes dial sender nodes directly without opening block-announce substreams
- Requesters look up the sender's bootnode record under `bootnodes/v1` in the Parachain Service
  key-value store and use a static list if provided via `--spec-msg-peer <para_id>=<multiaddr>`
  flags. 

### Request and Response

Malformed requests without exact decoding receive no response.

```rust
enum MessagesRequest {
    Range { stream: StreamId, under: StreamsRoot, start: MessagePosition, max_bytes: u32 },
    Head { stream: StreamId, under: StreamsRoot },
}

enum MessagesResponse {
    Range {
        frontier: MmrFrontier,
        payloads: BoundedVec<Vec<u8>, ConstU32<1024>>,
        extension: MmrExtensionProof,
        tree_proof: StreamProof,
    },
    Head {
        frontier: MmrFrontier,
        payload: BoundedVec<u8, ConstU32<102_400>>,
        tree_proof: StreamProof,
    },
}

type FetchResponse = Result<MessagesResponse, FetchError>;

enum FetchError {
    UnknownStream,
    UnknownRoot,
    OutsideHorizon { lowest: MessagePosition },
    BeyondHead,
}
```

### Server Behavior

Let `N` be the stream's `leaf_count` under `under`:

1. Return `UnknownRoot` if `under` is unknown/pruned, or `UnknownStream` if `stream` is absent from
   the trie.
2. Let `s` be `start` for a `Range` and `N - 1` for a `Head`. Return `BeyondHead` if `s > N`, or
   `OutsideHorizon { lowest }` if `s` has been pruned.
3. For a `Head`, return `frontier` at `s`, the payload at `s` and `tree_proof`.
4. For a `Range`, return `frontier` at `s` and sequential payloads starting at `s` (empty if
   `max_bytes == 0`), stopping at `N`, `1,024` payloads, `max_bytes`, or a total encoded response
   size of 16 MiB. Attach `extension` (from `s + payloads.len()` to `N`) and `tree_proof`.

### Requester

A response is accepted only if:
1. It decodes within the limits as the requested variant, and every payload is at most 102,400 B.
2. For a `Range`, `frontier.leaf_count == start`. If the requester knows the local frontier at
   `start` (the channel cursor or recorded interval `end`), `frontier` must match it.
3. For a `Range`, total payload bytes are `<= max_bytes`, with no payloads when `max_bytes == 0`.
4. Appending the payloads to `frontier`, applying `extension` for a `Range`, and walking
   `tree_proof` with `stream` yields `under`.
5. If a `Range` stops before `extension.leaf_count` with fewer than 1,024 payloads, then
   `min(max_bytes, 15 MiB) - payload_bytes < 102,400`. This makes sure servers fill their responses,
   while leaving 1 MiB for proofs.

If a request fails or times out, the requester queries another peer. If a response with
`frontier.leaf_count == start` passes check 4 but does not match the local frontier, `under` commits
a different history. No other peer can change that, so the requester ends the request without
penalizing the peer, even if check 5 also fails.

### Message Retention

- Serving nodes store `outbound_messages()` for every imported block across all forks, verifying
  the recomputed `StreamsRoot` against the block's `SPMS` digest. Nodes serve verified blocks
  immediately without waiting for JAM accumulation.
- A node that lacks earlier state (e.g., after warp sync) seeds its message store from
  `outbound_frontiers()` at its latest finalized block. It then fetches the retained leaves below
  those frontiers from peer servers on its own chain, verifies them against its own digests, and
  responds with `OutsideHorizon` for them until caught up.
- Serving nodes must retain:
  - All roots in their chain's settlement ring at the latest finalized JAM block, plus all
    `StreamsRoot`s for stored blocks above finalized height (and trie nodes needed to serve
    `tree_proof`s for each).
  - Every channel leaf at or above `outbound_up_to()` at the latest finalized block, and every
    channel leaf written above that block.
  - Every register leaf at or above the stream head under the oldest retained root. A leaf that
    falls below that head is kept for another 64 JAM blocks, because a block that read it can be
    resubmitted for about that long and may need a new lift.
  - MMR frontiers at all retained positions and connecting nodes to each retained root.
- Any storage layout is valid provided it serves `k` payloads in `O(k + log N)` time.


## 7. Receiver Collator Workflow

1. **Fetch:** At the parent block, read `consumed_streams()`. For every active source that has a
   settlement ring at the JAM anchor, fetch under its newest ring root:
   - inbound channels, starting from `cursor`, with `max_bytes >= 512 KiB`, and
   - outbound channel registers, as `Head` requests.
2. **Select `TargetRoot`:** Wait for in-flight fetches for up to a configurable window (**250 ms**
   by default). Then, for each source, pick a `TargetRoot` from the **newest 48 roots** in its
   settlement ring at the anchor. Prefer the root with verified responses for the most streams, and
   if there's a tie, take the newest one.
3. **Build Block:** Only payloads verified under each source's `TargetRoot` go into the inherent
   data, trimmed as described in Appendix B. Responses that arrive late can be cached for later
   candidates, as long as their root is still among the newest 48 ring entries.
4. **Build Lifts:** Read the built block's `consumption_record()`. For each stream it touched, build
   a `RequiresLift` from the interval's `end` to `TargetRoot`. Do this by rebasing the fetch
   response's `MmrExtensionProof` over any tail leaves that weren't consumed, using
   `MmrExtensionProof::rebase`. A `Head` read uses the identity proof. Never submit a candidate
   unless every lift is there.
5. **Unaccumulated Parents:** Collators can build on a parent block that JAM hasn't accumulated yet,
   and they don't need the parent's lifts to do it. They must not drop blocks when a channel fetch
   fails check 2. Otherwise, a source that rewrites its history could fork B every time the author
   rotates.
6. **Resubmissions:** When resubmitting an unaccumulated block in a new work package, keep the block
   and pick a `TargetRoot` for each source from the newest 48 roots in its ring at the new anchor.
   Every stream the block read from that source must have a lift that verifies under this root.
   Missing lifts can be requested with `Range { start: end.leaf_count, max_bytes: 0, .. }`. If a
   source still has no such root, or the block's own anchor or lookup anchor can't be proved
   anymore, drop the block and everything built on it.


### Failure Matrix

| Failure Condition | Detected By | Action | Impact |
|---|---|---|---|
| Fetch error, timeout, or failed verification | Requester | Query another peer | Latency |
| Sender stream reset or rewritten below cursor | Collator | Stop consuming from stream | Channel halts (see below) |
| No usable `TargetRoot` or unprovable anchor on resubmission | Collator | Drop block and its descendants | Latency |
| Declared `TargetRoot` missing from source's ring | Accumulate | Reject candidate and descendants | Latency |
| Source parachain deregistered | Collator | Stop consuming; drop unlifted blocks | Unconsumed tail messages lost |
| Invalid channel leaf sequence/format | Receiver runtime | Reject leaf as inadmissible; stop channel | Lane halts until B upgrades or force-closes it |
| Host call misuse or invalid lift proof | Refine | Panic (misuse logged in `parachain_log`) | Candidate rejected |


### Known Limitations

- **Accumulation is not final:** A JAM reorg that reverts the accumulation of A's root invalidates
  receiver anchors referencing it, causing B's affected blocks to be dropped and rebuilt.
- **No import-time ring check:** B's runtime cannot read JAM's settlement ring during block import.
  A block consuming under an unaccumulated root imports and passes Refine, failing only at
  Accumulate.
- **Ring eviction window:** A work package is reported within 8 JAM blocks of its anchor and becomes
  available within 5 slots. Unless deferred due to Accumulate gas limits, it accumulates within **13
  JAM blocks**. A sender that enacts one candidate per JAM block leaves a `TargetRoot` from the
  newest 48 at worst 61st of 64 (`48 + 13 = 61`). A sender running on several cores pushes several
  roots per JAM block and can evict an older `TargetRoot` first. The receiver's candidate then
  fails the settlement check and is rebuilt, which costs latency.
- **Dead receivers:** If B stops consuming permanently, messages remain undelivered and A's lane
  eventually stalls at `MaxInFlight`. A ends the lane with `force_close()`.
- **Lost payloads:** If all of A's serving nodes lose unconsumed payloads, those messages are
  unrecoverable. B force-closes the lane and both chains move to a new lane. The unconsumed tail is
  lost.
- **Forced head resets:** `ParachainSetHead` preserves the settlement ring. If B accumulates
  consumption past A's reset point (or if A's runtime rewrites a stream), the channel halts once the
  histories diverge. Recovery is a forced close on both chains and a new lane, numbered as in
  section 4.
- **Unused lanes:** A lane B accepts and A never opens holds back B's later lanes from A in that
  domain until B force-closes it.
- **Governance through A:** A chain whose only privileged origin is XCM from A, such as a system
  chain governed from Asset Hub, cannot force-close a halted lane from A, because that XCM waits
  behind the halted leaf.
- **ParaId Reuse:** Coretime must never reassign a deregistered `ParaId` (to prevent inheriting
  stale channels/XCM origins) and must never assign IDs below `2000` to non-system chains.

## Appendix A. Constants

| Constant | Value | Section |
|---|---|---|
| Settlement ring capacity | 64 most recently inserted distinct roots | Parachain Service |
| `TargetRoot` age | Newest 48 ring roots at the anchor | Receiver collator |
| Requires sources per candidate | 32 | Parachain Service, Messaging inherent |
| Extension proof nodes | 48 | Extension proofs |
| Stream proof steps, trie path | 64 | Streams root and digest |
| Leaf and payload size | 102,400 B | Channels, Requester |
| Payloads per response | 1,024 | Server |
| Request size | 1 KiB | Transport and discovery |
| Response size | 16 MiB | Server |
| Channel fetch budget floor | 512 KiB | Receiver collator |
| Request timeout, dial included | 15 s | Transport and discovery |
| Lift size bound per stream, source, block | 3,660 B, 8 B, 2 B | Budget |
| Parachain Service id | 1337 | Reading the ring |

## Appendix B. Normative details

### Fetch Server Rate Limits

- Each incoming request is charged to the remote address of the peer's oldest open connection. An
  IPv4 address counts as a single `/48` with one `/64` inside it.
- Each `/64` can have at most 64 requests held at once and 32 MiB of total `max_bytes`. For this
  count, each request's `max_bytes` is capped at 16 MiB and a `Head` counts as 102,400 B. Anything
  over the limit is dropped right away.
- When the server holds more than 4,096 requests in total, or the total counted `max_bytes` goes
  over 320 MiB, it drops the newest request from the busiest `/64` in the busiest `/48`, measured by
  counted `max_bytes`.
- Responses are served round-robin across `/48` prefixes, and round-robin again across the `/64`
  subnets inside each `/48`.

### Requester Peer Policy

- Requesters send each request to up to 3 peers at once and take the first response that passes
  every check.
- Each requester keeps at most 64 requests in flight and 32 MiB of counted `max_bytes` per peer.
- Requesters prefer the peers that most recently sent back a verified response. Peers that timed out
  or failed verification go to the back of the line until they succeed again. Ties are broken at
  random. If no peer responds before the collator's wait timer runs out, every peer that was asked
  is marked as timed out.

### Inherent Trim Order

When `create_inherent` has to trim items to fit the stream, source, weight or length limits, it
should add items in three passes. The starting key index comes from a hash of the block number and
wraps around, so no message class or low-ID peer can starve the others:

1. Register reads, for up to `MaxTouchedStreams / 2` streams and 16 sources (half of 32).
2. Inbound channel items, up to whatever is left of the stream, source and byte budgets.
3. The remaining register reads, up to whatever budget is left.

Block import checks the final limits and admission rules, but not the order items were trimmed in.
