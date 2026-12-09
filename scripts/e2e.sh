#!/usr/bin/env bash
# Runs the end-to-end suite (crates/server/tests/e2e) against a throwaway
# ClickHouse in Docker, and removes it afterwards.
#
#   scripts/e2e.sh                     everything, on the `tiny` profile
#   scripts/e2e.sh reports::           only the tests whose name contains this
#   PROFILE=small scripts/e2e.sh       on another profile: tiny, small or lean
#   INSIGHTFY_E2E_BIN=/path/to/insightfy scripts/e2e.sh --skip improvements::
#                                      another build, e.g. the previous release
#   INSIGHTFY_E2E_BLESS=1 scripts/e2e.sh the_fixed_week
#                                      rewrite the golden answers (with a build you trust)
#
# To use a ClickHouse that is already running, skip this script and set
# INSIGHTFY_E2E_CLICKHOUSE_URL, _USER and _PASSWORD yourself:
#   cargo test --release -p insightfy --test e2e -- --ignored
set -euo pipefail
cd "$(dirname "$0")/.."

profile=${PROFILE:-tiny}
# The loopback port ClickHouse is published on. Unset: any free one.
port=${E2E_CLICKHOUSE_PORT:-}
image=${CLICKHOUSE_IMAGE:-clickhouse/clickhouse-server:25.8}
name=insightfy-e2e-clickhouse-$$
password=e2e-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')

mounts=(-v "$PWD/clickhouse/lean.xml:/etc/clickhouse-server/config.d/lean.xml:ro")
limits=()
case "$profile" in
  tiny)
    mounts+=(-v "$PWD/clickhouse/tiny.xml:/etc/clickhouse-server/config.d/tiny.xml:ro"
             -v "$PWD/clickhouse/tiny-users.xml:/etc/clickhouse-server/users.d/tiny-users.xml:ro")
    # The same ceiling as deploy/small/compose.yml.
    limits=(--memory 768m --cpus 2) ;;
  small)
    mounts+=(-v "$PWD/clickhouse/small.xml:/etc/clickhouse-server/config.d/small.xml:ro"
             -v "$PWD/clickhouse/small-users.xml:/etc/clickhouse-server/users.d/small-users.xml:ro") ;;
  lean) ;;
  *) echo "PROFILE must be tiny, small or lean" >&2; exit 2 ;;
esac

trap 'docker rm -f -v "$name" >/dev/null 2>&1 || true' EXIT
docker run -d --name "$name" -p "127.0.0.1:${port}:8123" --ulimit nofile=262144:262144 "${limits[@]}" "${mounts[@]}" \
  -e CLICKHOUSE_USER=insightfy -e CLICKHOUSE_PASSWORD="$password" -e CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1 "$image" >/dev/null

port=$(docker port "$name" 8123/tcp | head -1 | sed 's/.*://')
export INSIGHTFY_E2E_CLICKHOUSE_URL="http://127.0.0.1:$port"
export INSIGHTFY_E2E_CLICKHOUSE_USER=insightfy
export INSIGHTFY_E2E_CLICKHOUSE_PASSWORD="$password"
for _ in $(seq 1 60); do
  if curl -fsS -m 2 "$INSIGHTFY_E2E_CLICKHOUSE_URL/?user=insightfy&password=$password" --data-binary 'SELECT 1' >/dev/null 2>&1; then ready=1; break; fi
  sleep 1
done
[ "${ready:-}" = 1 ] || { echo "ClickHouse did not start:" >&2; docker logs --tail 30 "$name" >&2; exit 1; }

echo "ClickHouse $(curl -fsS "$INSIGHTFY_E2E_CLICKHOUSE_URL/?user=insightfy&password=$password" --data-binary 'SELECT version()') on port $port, profile $profile"
status=0
cargo test --release -p insightfy --test e2e -- --ignored --test-threads="${E2E_THREADS:-4}" "$@" || status=$?
# What ClickHouse itself complained about while the suite ran. Refusals the
# tests provoke on purpose (bad rows, unknown tables during an outage) are
# expected; a memory limit is not.
memory_errors=$(docker exec "$name" sh -c 'grep -c "MEMORY_LIMIT_EXCEEDED" /var/log/clickhouse-server/clickhouse-server.err.log 2>/dev/null || true')
echo "ClickHouse memory-limit errors during the run: ${memory_errors:-0}"
if [ "${memory_errors:-0}" != 0 ] && [ "$status" = 0 ]; then status=3; fi
exit "$status"
