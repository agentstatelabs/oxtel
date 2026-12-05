#!/usr/bin/env bash
# The opamp example against opamp-go's example server, the reference OpAMP
# server: the service shows up on the server's page with its description,
# health and effective configuration, and a configuration sent from that
# page is applied at once, over a WebSocket. Spans stop with
# `sampler: always_off`, info lines with `logs_filter: warn`; a bad
# configuration fails and changes nothing; an empty one undoes it all.
# Over plain HTTP, a second instance reports itself too.
#
# CI's `opamp` job runs it; so can you, with Go, git and curl, and ports
# 4320 and 4321 free:
#
#   examples/opamp/check.sh
set -euo pipefail

OPAMP_GO_VERSION="${OPAMP_GO_VERSION:-v0.25.0}"
INSTANCE=0b6f1a52-3d1c-4e0a-9f7e-5c2d8a4b1e90
OVER_HTTP=6d0c4b8e-2f7a-4c1d-8e3b-9a5f1c7d2e64
cd "$(dirname "$0")/../.."
work="$(mktemp -d)"
pids=()
finish() {
  status=$?
  if [ ${#pids[@]} -gt 0 ]; then
    kill "${pids[@]}" 2>/dev/null || true
    wait 2>/dev/null || true
  fi
  if [ "$status" -ne 0 ]; then
    echo "--- the server's log"; tail -40 "$work/server.log" 2>/dev/null || true
    echo "--- the service's log lines"; tail -20 "$work/lines.txt" 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap finish EXIT
fail() { echo "FAILED: $*"; exit 1; }

# Up to 30 s for a command to succeed.
wait_for() {
  local what="$1"; shift
  for _ in $(seq 1 60); do
    if "$@"; then return 0; fi
    sleep 0.5
  done
  fail "timed out waiting for $what"
}

echo "Building opamp-go ${OPAMP_GO_VERSION}'s example server"
git -c advice.detachedHead=false clone -q --depth 1 --branch "$OPAMP_GO_VERSION" \
  https://github.com/open-telemetry/opamp-go.git "$work/opamp-go"
(cd "$work/opamp-go/internal/examples" && go build -o "$work/opamp-server" ./server)

echo "Building the example"
example="$(cargo build -q -p oxtel-examples --example opamp --message-format=json \
  | grep -o '"executable":"[^"]*"' | cut -d'"' -f4 | grep 'opamp$' | tail -1)"
[ -x "$example" ] || fail "no example binary"

(cd "$work" && exec "$work/opamp-server" -no-tls) > "$work/server.log" 2>&1 &
pids+=($!)
wait_for "the server" curl -sf -o /dev/null http://localhost:4321/

OTEL_RESOURCE_ATTRIBUTES="service.instance.id=$INSTANCE" \
  OTEL_TRACES_EXPORTER=console OTEL_BSP_SCHEDULE_DELAY=100 OXTEL_LOG_FORMAT=json \
  "$example" > "$work/spans.txt" 2> "$work/lines.txt" &
pids+=($!)

page() { curl -sf "http://localhost:4321/agent?instanceid=$INSTANCE"; }
on_page() { page | grep -qF "$1"; }
# The effective configuration the service reported, from its page.
effective() { page | sed -n '/Current Effective Configuration/,/<\/pre>/p'; }
in_force() { effective | grep -qF "$1"; }
spans() { grep -c ' span "order"' "$work/spans.txt" || true; }
infos() { grep -c '"order placed"' "$work/lines.txt" || true; }
send() {
  curl -sf -o /dev/null --data-urlencode "instanceid=$INSTANCE" \
    --data-urlencode "config=$1" http://localhost:4321/save_config
}

echo "The service reports itself"
wait_for "the service on the server's page" \
  on_page '<td>service.name</td><td>string_value:&#34;orders&#34;</td>'
on_page '<td>Up:</td><td>true</td>' || fail "the service isn't reported up"
on_page '<td>telemetry.sdk.name</td><td>string_value:&#34;oxtel&#34;</td>' \
  || fail "no description beyond the identifying attributes"
wait_for "the effective configuration" in_force 'sampler: parentbased_always_on'
grep -qF 'remote configuration: the OpAMP server at ws://localhost:4320/v1/opamp' \
  "$work/lines.txt" || fail "the startup line doesn't name the server"
before=$(spans); sleep 2
[ "$(spans)" -gt "$before" ] || fail "no spans exported"

echo "A configuration from the server is applied"
send $'sampler: always_off\nlogs_filter: warn\n'
wait_for "the new effective configuration" in_force 'sampler: always_off'
in_force 'logs_filter: &#34;warn&#34;' || fail "the logs filter isn't reported"
if on_page 'Failed:'; then fail "the configuration failed"; fi
sleep 1 # the batch already queued goes out
spans_before=$(spans); infos_before=$(infos); sleep 3
[ "$(spans)" -eq "$spans_before" ] || fail "spans still exported with sampler: always_off"
[ "$(infos)" -eq "$infos_before" ] || fail "info lines still written with logs_filter: warn"

echo "A bad configuration fails and changes nothing"
send $'sampler: sometimes\n'
wait_for "the failure" on_page 'Failed: '
in_force 'sampler: always_off' || fail "a failed configuration changed the settings"

echo "An empty configuration undoes every change"
send ''
wait_for "the program's own settings" in_force 'sampler: parentbased_always_on'
sleep 1
before=$(spans); sleep 2
[ "$(spans)" -gt "$before" ] || fail "spans didn't come back"

echo "Over plain HTTP, another instance reports itself"
# The server forgets an agent when its connection closes, which over plain
# HTTP is after every request, so its page never shows one: its log does.
OXTEL_OPAMP_ENDPOINT=http://localhost:4320/v1/opamp \
  OTEL_RESOURCE_ATTRIBUTES="service.instance.id=$OVER_HTTP" OXTEL_LOG_FORMAT=json \
  "$example" > /dev/null 2> "$work/http-lines.txt" &
pids+=($!)
uid="${OVER_HTTP//-/}"
logged() { grep -q "AgentToServer: InstanceUid=$uid, $1" "$work/server.log"; }
wait_for "the HTTP instance's description" \
  logged 'SequenceNum=0, AgentDescription=.*service.name.*orders.*Healthy=true'
wait_for "the HTTP instance's APPLIED status" logged '.*RemoteConfigStatus=APPLIED'
wait_for "the HTTP instance's effective configuration" logged '.*EffectiveConfigFiles=1'

echo "ok: the reference server sees the service, and reconfigures it"
