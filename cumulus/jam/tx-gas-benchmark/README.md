# JAM transaction gas benchmark

Measures the refine gas parachain transactions cost on JAM, offline and fully in memory: no JAM
node, no collator, no network.

It builds two blocks of `parachain-template-runtime` on the same parent the way the JAM collator
builds them, one without transactions and one full of signed `Balances::transfer_keep_alive`s, and
runs `jam_validate_block` on each PoV the way the Parachain Service's refine runs it. The
difference, divided by the number of transactions, is the gas one transaction costs.

The full block takes transfers until the runtime rejects one for exhausting the block's weight or
length (`--transactions` builds a block with a fixed number instead). Every transfer carries the
template's transaction extensions, so `CheckWeight` meters it and `StorageWeightReclaim` reclaims
the unused proof size. Next to the gas, the benchmark prints what the relay chain budgets the same
block with:

- the block's weight after reclaim (`System::BlockWeight`) against the normal dispatch limit,
- per transaction: the benchmarked weight `CheckWeight` charges, the weight left after reclaim,
  the refine gas and its time on the Gray Paper's 4.7 GHz reference hardware, and the PoV bytes,
- how many transfers fit into a block: on the relay chain by ref time and by `MAX_POV_SIZE`, on
  JAM by the refine gas limit `G_R` (23,500,000,000) and the bundle size limit `W_B`.

## What runs where

- **Block building** (`src/block.rs`): the runtime blob runs through the node's executor on an
  in-memory client. Each block gets what the omni-node's JAM builder gives it: the refine context,
  the JAM state reader and additional-data finalizer over a JAM state proof, the Aura slot,
  `JamParent` and `BlockBundleInfo` digests, the timestamp inherent (a JAM block carries no parachain inherent), and the
  Aura seal.
- **JAM state** (`src/jam_state.rs`): the para's `ParaInfo` in a Gray Paper state trie. Its root is the refine context's state root and every block carries
  the proof, as against a real JAM node.
- **Refine** (`src/refine.rs`): the runtime blob runs as the Parachain Service's inner PVM, with
  the service's memory layout and child host calls, on polkavm 0.36 with the refine node's cost
  model (`Full(L2Hit)`, synchronous gas metering). A refine only counts if the runtime declares the
  built block as its head, so every reported number is from a block the runtime validated,
  including its signatures and its Aura seal.

The reported gas is the inner PVM's, the `invoke` part of a refine. The Parachain Service's own
work around it (loading and parsing the code, host call dispatch) is not included.

Everything is deterministic: slots, timestamps, anchors and signature nonces are fixed, so two runs
print the same numbers.

## Running it

The polkadot-sdk, parachain-service and polkajam2 checkouts have to sit next to each other.

1. Build the runtime blob for PolkaVM with the JAM configuration:

   ```sh
   SUBSTRATE_RUNTIME_TARGET=riscv WASM_BUILD_RUSTFLAGS=" --cfg jam" \
   	cargo build --release -p parachain-template-runtime
   ```

   The blob is `target/release/rbuild/parachain-template-runtime/parachain-template-runtime-blob.polkavm`.

2. Run the benchmark:

   ```sh
   SKIP_WASM_BUILD=1 cargo run --release -p cumulus-jam-tx-gas-benchmark -- \
   	--runtime target/release/rbuild/parachain-template-runtime/parachain-template-runtime-blob.polkavm
   ```

   `SKIP_WASM_BUILD` keeps the build from compiling the runtime to WASM: the benchmark only uses
   the runtime's types natively and runs the blob passed with `--runtime`.
