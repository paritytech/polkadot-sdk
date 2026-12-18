# Coinage benchmark proof cache

`proof_cache.rs` stores cached alias proofs used by coinage benchmarks.

A ring-VRF proof takes over a second to create in WASM, and the unload
benchmarks need up to `MaxConsolidation` of them per run. A warm cache avoids
repeating that proof generation during benchmark setup.

The durations below were observed with the `next-people-paseo` runtime of the
Individuality repository, which the pallet was benchmarked with before it moved
here. With a warm cache, the production-WASM smoke test at `--steps 2 --repeat 1
--min-duration 0` took about three minutes on a local macOS host. This is not
the duration of a full weight-generation run. The [successful CI command job
on September 14, 2026](https://github.com/paritytech/individuality-community/actions/runs/34807856617)
took about 7 hours 49 minutes, including setup and building, for
`next-people-paseo` / `indiv_pallet_coinage` at `--steps 50 --repeat 20`.
These are observed durations, not limits; the machine, build cache and proof
cache coverage affect subsequent runs.

A miss is logged at warn level as `alias proof cache miss`, so a run under
`RUNTIME_LOG=warn` shows directly whether the cache still matches. A run that
is slower than expected is the same symptom.

## What is cached

Each cache entry stores:

- the hash of `(member, all_members, msg)`
- the encoded proof bytes
- the alias

The lookup in [proof_cache.rs](./proof_cache.rs) uses binary search, so entries
must stay sorted by the first hash key.

## Current ring exponent

A cache key hashes the ring's whole member list, so entries only ever match one
`RecyclerRingExponent`. `kitchensink-runtime`, the runtime the cache is
generated with, uses `R2e10`, and `CACHE_ENTRIES_R2E10` is the single table. A
runtime on another exponent misses every lookup and logs a warning.

## When to regenerate

Regenerate whenever a benchmark setup changes what a proof commits to: the ring
member set, the proven message, or the accounts and values feeding into it.
Those all feed the cache key, so a stale entry does not go wrong, it simply
never matches, and the run pays full ring-VRF proof generation instead.

The proofs of the four `as_unload_token_*_tx_ext` benchmarks sign the runtime
call, and its encoding starts with the index of the pallet in the runtime. Three
of them sign the same call for the same member, so the four share two entries.
Those two entries are made for the pallet index that Coinage has in
`kitchensink-runtime`, and a move of the pallet to another index stales them.

The unload benchmarks sample the alias count at the fixed values 1, 2, 4, 8, 16, 32 and
the maximum (`unload_recycler_into_coin_1`, ..., `unload_recycler_into_coin_max`)
rather than sweeping a `Linear` component, and the pallet interpolates between
them (see `weight_interpolation.rs`). The proofs a run needs are therefore the
same at any `--steps` and `--repeat`, and one harvest is warm for every run.
The remaining `Linear` components (split outputs, ring cleaning, ...) do not
feed a proof.

The `_16` and `_32` benchmarks measure exactly 16 and 32 aliases. They return
`BenchmarkError::Skip` before setup if the count exceeds the call's configured
maximum. The mock maximum is 16, so its `_32` cases skip; kitchensink supports
both counts and measures all seven samples. A skipped benchmark produces no
weight measurement and must not be treated as coverage for that sample.

The output-sweep benchmarks build a fixed member list large enough for
`max_aliases_per_unload()`, rather than filling every slot in the ring. They
seal the ring to retain the expiration check and next-ring state. Proof
verification still uses the configured ring exponent, and cleaning benchmarks
still fill the ring because their measured work depends on its members.
The output-fee extension signs a fixed maximum denomination and fee limit, so
regenerating weights does not change its cached proof's message.

## Regeneration feature flags

Two feature flags toggle the regeneration mode. The harvest commands below
already enable them; you only need to know what they do.

- pallet: `benchmark-proof-cache-regenerate`
- runtime shim of `kitchensink-runtime`: `coinage-benchmark-proof-cache-regenerate`

With either flag enabled, `generate_alias_proof(...)` emits each proof it uses,
including matching cached proofs. Only missing entries need proof generation:

```rust
CACHE_ENTRY: (hex!("..."), &hex!("..."), hex!("...")),
```

Drop the flags after you've updated `proof_cache.rs` so the normal cache
lookup path is active again.

## Cache coverage check

A benchmark run of `kitchensink-runtime` built with `coinage-benchmark-proof-cache-check`
(pallet: `benchmark-proof-cache-check`) fails on an `alias proof cache miss`. The failure
reports the ring exponent, member count and cache key. It tells you to run
`python3 substrate/frame/individuality/pallets/coinage/src/benchmarking/scripts/regen_proof_cache.py`,
commit the regenerated `proof_cache.rs` and see this README. A benchmark change that preserves
coverage needs no cache change.

The `check-frame-omni-bencher` CI workflow builds kitchensink with this feature, so a miss fails
it on every pull request that changes Rust code. Other runs, such as `/cmd bench` and the native
`quick-benchmarks` job, build without it: there a miss creates the missing proof, which costs
time.

## Regenerating the cache

There are two paths: a scripted one that wraps steps 2–4 below, and the
underlying manual commands. Step 1 (smoke test) and step 5 (verification)
must still be run by hand in either case.

### Scripted regeneration

```bash
python3 substrate/frame/individuality/pallets/coinage/src/benchmarking/scripts/regen_proof_cache.py
```

The script builds the R2e10 runtime with the regeneration feature and `frame-omni-bencher`,
runs the benchmarks, deduplicates and sorts the captured `CACHE_ENTRY:` lines, and splices the
result into `CACHE_ENTRIES_R2E10` in `proof_cache.rs`. Existing matching proofs
are reused, but missing proofs are generated and can make a harvest slow.
The harvest runs only the `indiv_pallet_coinage` benchmarks, without `--extra`. Only
Coinage benchmarks create alias proofs.

Flags:

- `--no-build` — skip the cargo build and reuse the existing WASM and `frame-omni-bencher`.
- `--no-write` — run the full harvest and print the entry count without
  modifying `proof_cache.rs`. Useful for dry runs.
- `--profile <profile>` — cargo profile for the runtime and `frame-omni-bencher` builds,
  `release` by default, matching CI. Cached proofs do not depend on the profile. `release`
  avoids `production`'s fat LTO and single codegen unit. Unless overridden,
  `dev` also builds release-mode WASM but skips normal compaction and
  compression, so it can build faster. No timing comparison establishes
  which profile gives the shortest build-and-harvest run.

After the script finishes, still run the step 5 verification below.

The `/cmd bench` command generates weights, not the proof cache. Regenerate
and commit the cache before requesting new weights after proof-input changes.
That command uses `RUNTIME_LOG=off`, which hides cache-miss warnings.

### Manual regeneration

If you want to run the underlying commands yourself, the rest of this
document walks through them step by step.

Run the commands below from the repository root.

They build `frame-omni-bencher` from this workspace, as the CI does. The runtime and the bencher
have to agree on the host interface of the benchmarks, and an installed release of the bencher can
be older than the runtime. Such a bencher fails every benchmark on a hostcall argument that it
cannot decode.

### 1. Smoke test first

Before a full run, verify the logging path with a small run.

Pallet:

```bash
cargo test -p indiv-pallet-coinage \
  --features runtime-benchmarks,benchmark-proof-cache-regenerate \
  bench_unload_recycler_into_external_asset_prepaid_1 -- --nocapture
```

Runtime:

```bash
cargo build --release -p kitchensink-runtime -p frame-omni-bencher \
  --features runtime-benchmarks,coinage-benchmark-proof-cache-regenerate \
  --locked

RUNTIME_LOG=error ./target/release/frame-omni-bencher v1 benchmark pallet \
  --runtime ./target/release/wbuild/kitchensink-runtime/kitchensink_runtime.compact.compressed.wasm \
  --pallet indiv_pallet_coinage \
  --extrinsic unload_recycler_into_external_asset_prepaid_1 \
  --steps 2 \
  --repeat 1 \
  --min-duration 0 \
  --genesis-builder runtime \
  --quiet 2>&1 | tee /tmp/coinage-small-runtime.log
```

`RUNTIME_LOG=error` is used to include the `CACHE_ENTRY:` lines. `RUNTIME_LOG=off` hides them.

### 2. Harvest full runtime entries

```bash
cargo build --release -p kitchensink-runtime -p frame-omni-bencher \
  --features runtime-benchmarks,coinage-benchmark-proof-cache-regenerate \
  --locked

RUNTIME_LOG=error ./target/release/frame-omni-bencher v1 benchmark pallet \
  --runtime ./target/release/wbuild/kitchensink-runtime/kitchensink_runtime.compact.compressed.wasm \
  --pallet indiv_pallet_coinage \
  --extrinsic '*' \
  --steps 2 \
  --repeat 1 \
  --min-duration 0 \
  --genesis-builder runtime \
  --quiet 2>&1 \
  | tee /tmp/coinage-proof-cache.log
```

### 3. Extract, sort, dedup

```bash
rg 'CACHE_ENTRY:' /tmp/coinage-proof-cache.log \
  | sed -E 's/.*CACHE_ENTRY: //; s/[[:space:]]+$//' \
  | LC_ALL=C sort -u \
  > /tmp/coinage-r2e10-cache-entries.txt
```

`s/[[:space:]]+$//` strips trailing whitespace — `frame-omni-bencher`'s
log lines end with 4 padding spaces, and without this the spliced entries
carry them.

`LC_ALL=C sort -u` sorts by the first `hex!("...")` key and removes exact duplicates
with deterministic byte-order.

### 4. Update `proof_cache.rs`

Paste the entries from `/tmp/coinage-r2e10-cache-entries.txt` into
`CACHE_ENTRIES_R2E10`. The block must stay sorted and deduplicated.

### 5. Verify

```bash
cargo test -p indiv-pallet-coinage --features runtime-benchmarks benchmarking::benches
```

Then rerun the runtime benchmark under `RUNTIME_LOG=warn` and check that no
`alias proof cache miss` line appears.
