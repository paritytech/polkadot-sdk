#!/usr/bin/env bash
# Run the spec-msg zombienet tests, each in its own process.
#
# Usage: run-spec-msg.sh [test ...]
#   With no names, runs every spec-msg test that is not ignored. A named test runs even if it is
#   ignored. Logs go to $SPEC_MSG_E2E_LOGS (target/spec-msg-e2e by default), one file per test.
#   The relay chain is rococo-local, or westend-local with SPEC_MSG_RELAY=westend.
#   A passing test's network directory is deleted unless SPEC_MSG_KEEP_NETWORK=1.
#
# The networks bind the same fixed ports, which stay in TIME-WAIT for about a minute after a
# network stops, so the next test waits for them instead of failing at spawn.
set -u

cd "$(dirname "$(cargo locate-project --workspace --message-format plain)")" || exit 1
LOGS=${SPEC_MSG_E2E_LOGS:-$PWD/target/spec-msg-e2e}
mkdir -p "$LOGS"
PORTS='305(0[0-2]|1[0-3])'

cargo build --release -p polkadot --bin polkadot --bin polkadot-prepare-worker \
	--bin polkadot-execute-worker -p polkadot-parachain-bin --bin polkadot-parachain || exit 1
export PATH=$PWD/target/release:$PATH ZOMBIE_PROVIDER=native RUST_LOG=${RUST_LOG:-info}

TEST=(cargo test -q --release -p cumulus-zombienet-sdk-tests --features zombie-ci --test tests)
list() { "${TEST[@]}" -- --list "$@" 2>/dev/null | sed -n 's/^\(.*::spec_msg::[a-z_]*::spec_msg_[a-z0-9_]*\): test$/\1/p'; }
all=$(list) || exit 1
[ -n "$all" ] || { echo "no spec-msg tests found"; exit 1; }

if [ $# -gt 0 ]; then
	tests=()
	for name in "$@"; do
		path=$(grep -x ".*::$name" <<< "$all") || { echo "no spec-msg test $name"; exit 1; }
		tests+=("$path")
	done
else
	tests=()
	while read -r path; do tests+=("$path"); done < <(grep -vxF -f <(list --ignored) <<< "$all")
fi

failed=()
for path in "${tests[@]}"; do
	name=${path##*::}
	for _ in $(seq 1 60); do
		# Only a socket bound locally to one of the ports blocks the next network.
		{ ss -Htan 2>/dev/null || netstat -an; } | awk '{print $4}' | grep -qE "[.:]$PORTS\$" || break
		sleep 5
	done
	start=$SECONDS
	"${TEST[@]}" "$path" -- --exact --include-ignored --nocapture > "$LOGS/$name.log" 2>&1
	status=$?
	# Cargo exits 0 when nothing ran: count a test as passed only if one did.
	if [ $status = 0 ] && grep -qE "^test result: ok\. [1-9][0-9]* passed" "$LOGS/$name.log"; then
		echo "ok   $name $((SECONDS - start))s"
		# Each network keeps every node's database: drop a passing test's, or they fill the disk.
		dir=$(grep -oEm1 '/[^ ]*/zombie-[0-9a-f-]{36}' "$LOGS/$name.log" | head -1)
		[ -n "$dir" ] && [ "${SPEC_MSG_KEEP_NETWORK:-0}" != 1 ] && rm -rf "$dir"
	else
		echo "FAIL $name $((SECONDS - start))s, see $LOGS/$name.log"
		failed+=("$name")
	fi
done

[ ${#failed[@]} = 0 ] || { echo "failed: ${failed[*]}"; exit 1; }
