#!/usr/bin/env bash
# End-to-end transport test with the real binaries: the host replays an
# encoded stream, a headless client pairs with it, receives and validates it.
#   scripts/e2e.sh [BIN_DIR]     (default: target/release)
set -euo pipefail
BIN=${1:-target/release}
HERE=$(cd "$(dirname "$0")/.." && pwd)
cd "$HERE"
LOGS=$(mktemp -d)
HOSTCFG="$LOGS/host-config"
CLIENTCFG="$LOGS/client-config"
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
HOST_PID=

start_host() { # name stream port: until it listens and has saved its pairing string, or fail
  # The pairing string goes: an earlier host's must not pass for this one's.
  rm -f "$HOSTCFG/pairing.txt"
  "$BIN/hyperspace-host" --file "$2" --once --port "$3" --no-upnp --no-dht --config-dir "$HOSTCFG" >"$LOGS/$1.host.log" 2>&1 &
  HOST_PID=$!
  for _ in $(seq 100); do
    [ -s "$HOSTCFG/pairing.txt" ] && grep -q "listening" "$LOGS/$1.host.log" && return 0
    kill -0 $HOST_PID 2>/dev/null || { echo "FAILED: host $1 exited before listening"; cat "$LOGS/$1.host.log"; exit 1; }
    sleep 0.1
  done
  echo "FAILED: host $1 not listening after 10 s"; cat "$LOGS/$1.host.log"; exit 1
}

start_forwarder() { # log listen_port host_port loss_percent: until it is bound (sets FWD_PID)
  python3 scripts/lossy_relay.py "$2" "$3" "$4" 2>"$1" &
  FWD_PID=$!
  for _ in $(seq 100); do
    grep -q "listening on 127.0.0.1:$2" "$1" && return 0
    kill -0 $FWD_PID 2>/dev/null || return 1
    sleep 0.1
  done
  return 1
}

run_case() { # name stream host_port client_port extra_client_args...
  local name=$1 stream=$2 hport=$3 cport=$4; shift 4
  echo "=== $name"
  start_host "$name" "$stream" "$hport"
  if [ ! -s "$CLIENTCFG/host.txt" ]; then
    "$BIN/hyperspace-client" pair "$(cat "$HOSTCFG/pairing.txt")" --config-dir "$CLIENTCFG"
  fi
  if ! "$BIN/hyperspace-client" "127.0.0.1:$cport" --headless --stats --config-dir "$CLIENTCFG" "$@" 2>&1 | tee "$LOGS/$name.client.log" | tail -4; then
    echo "--- host log"; cat "$LOGS/$name.host.log"; exit 1
  fi
  grep -q "CLIENT OK" "$LOGS/$name.client.log" || { echo "FAILED: $name"; cat "$LOGS/$name.host.log"; exit 1; }
  # Clean disconnect: the host must see the BYE and exit by itself (--once).
  for _ in $(seq 50); do kill -0 $HOST_PID 2>/dev/null || break; sleep 0.1; done
  if kill -0 $HOST_PID 2>/dev/null; then echo "FAILED: host did not end the session"; exit 1; fi
  grep -q "disconnected: peer quit" "$LOGS/$name.host.log" || { echo "FAILED: no clean disconnect"; cat "$LOGS/$name.host.log"; exit 1; }
  tail -1 "$LOGS/$name.host.log"
}

run_case h264 testdata/testsrc_720p.h264 45901 45901 --frames 180 --test-input
run_case hevc testdata/testsrc_720p.h265 45902 45902 --frames 180 --test-input
run_case small-packets testdata/testsrc_720p.h265 45903 45903 --frames 120 --packet-size 600
run_case forced-keyframes testdata/testsrc_720p.h264 45904 45904 --frames 120 --test-keyframes

echo "=== interrupted (Ctrl+C on the client: it says goodbye to the host before it exits)"
start_host interrupted testdata/testsrc_720p.h264 45907
"$BIN/hyperspace-client" pair "$(cat "$HOSTCFG/pairing.txt")" --config-dir "$LOGS/interrupted" >/dev/null
interrupted_failed() {
  echo "FAILED: interrupted: $1"
  echo "--- client log"; cat "$LOGS/interrupted.client.log"
  echo "--- host log"; cat "$LOGS/interrupted.host.log"
  exit 1
}
# A wrapper such as timeout passes a Ctrl+C on twice, to its child and then
# to its process group, so the client can get it twice, under a millisecond
# apart: it must take the second for the first, and still say goodbye.
# Here timeout only bounds the run. The client itself gets SIGINT and SIGTERM
# while it is stopped, so both arrive together when it goes on: two different
# signals never merge, and a stopped client cannot quit between the two.
# Neither goes to timeout: some builds of it then exit 128+signal, whatever
# the client's own exit status was.
timeout --version | sed -n 1p
timeout --preserve-status 60 "$BIN/hyperspace-client" 127.0.0.1:45907 --headless --config-dir "$LOGS/interrupted" \
  >"$LOGS/interrupted.client.log" 2>&1 &
CLIENT_PID=$!
for _ in $(seq 100); do
  grep -q "connected directly at 127.0.0.1:45907" "$LOGS/interrupted.client.log" && break
  kill -0 $CLIENT_PID 2>/dev/null || break
  sleep 0.1
done
grep -q "connected directly at 127.0.0.1:45907" "$LOGS/interrupted.client.log" || interrupted_failed "the client did not connect"
CHILD=$(pgrep -P $CLIENT_PID || true)
[ -n "$CHILD" ] || interrupted_failed "no client process under timeout"
kill -STOP "$CHILD" || interrupted_failed "the client was gone before Ctrl+C"
kill -INT "$CHILD" || interrupted_failed "could not send Ctrl+C"
kill -TERM "$CHILD" || interrupted_failed "could not send the repeat signal"
kill -CONT "$CHILD" || interrupted_failed "could not wake the client"
RC=0
wait $CLIENT_PID || RC=$?
# The host (--once) ends with the session: at once after a goodbye, after
# its 5 s timeout without one.
for _ in $(seq 100); do kill -0 $HOST_PID 2>/dev/null || break; sleep 0.1; done
kill $HOST_PID 2>/dev/null || true
wait $HOST_PID 2>/dev/null || true
[ $RC = 0 ] || interrupted_failed "the client exited with $RC"
grep -q "CLIENT OK" "$LOGS/interrupted.client.log" || interrupted_failed "no CLIENT OK"
grep -qE "client 127\.0\.0\.1:[0-9]+ disconnected: peer quit" "$LOGS/interrupted.host.log" || interrupted_failed "no goodbye at the host"
if grep -qE "client .* timed out" "$LOGS/interrupted.host.log"; then interrupted_failed "the host timed the client out"; fi
grep -h -E "connected directly|frames \(|CLIENT OK" "$LOGS/interrupted.client.log"
grep -h "disconnected: " "$LOGS/interrupted.host.log"

echo "=== hangup (the client's terminal goes away: it says goodbye to the host before it exits)"
start_host hangup testdata/testsrc_720p.h264 45908
"$BIN/hyperspace-client" pair "$(cat "$HOSTCFG/pairing.txt")" --config-dir "$LOGS/hangup" >/dev/null
hangup_failed() {
  echo "FAILED: hangup: $1"
  echo "--- client log"; cat "$LOGS/hangup.client.log"
  echo "--- host log"; cat "$LOGS/hangup.host.log"
  exit 1
}
# One SIGHUP, straight to the client: as above, timeout only bounds the run.
timeout --preserve-status 60 "$BIN/hyperspace-client" 127.0.0.1:45908 --headless --config-dir "$LOGS/hangup" \
  >"$LOGS/hangup.client.log" 2>&1 &
CLIENT_PID=$!
for _ in $(seq 100); do
  grep -q "connected directly at 127.0.0.1:45908" "$LOGS/hangup.client.log" && break
  kill -0 $CLIENT_PID 2>/dev/null || break
  sleep 0.1
done
grep -q "connected directly at 127.0.0.1:45908" "$LOGS/hangup.client.log" || hangup_failed "the client did not connect"
CHILD=$(pgrep -P $CLIENT_PID || true)
[ -n "$CHILD" ] || hangup_failed "no client process under timeout"
# A client started with hangups ignored keeps them ignored, as nohup asks:
# under a shell that ignores SIGHUP this case could not pass.
SIGIGN=$(sed -n 's/^SigIgn:[[:space:]]*//p' "/proc/$CHILD/status" 2>/dev/null || true)
[ -n "$SIGIGN" ] || hangup_failed "the client was gone before the hangup"
[ $(( 0x$SIGIGN & 1 )) = 0 ] || hangup_failed "the client was started with hangups ignored, as under nohup"
kill -HUP "$CHILD" || hangup_failed "could not send the hangup"
RC=0
wait $CLIENT_PID || RC=$?
for _ in $(seq 100); do kill -0 $HOST_PID 2>/dev/null || break; sleep 0.1; done
kill $HOST_PID 2>/dev/null || true
wait $HOST_PID 2>/dev/null || true
[ $RC = 0 ] || hangup_failed "the client exited with $RC"
grep -q "CLIENT OK" "$LOGS/hangup.client.log" || hangup_failed "no CLIENT OK"
grep -qE "client 127\.0\.0\.1:[0-9]+ disconnected: peer quit" "$LOGS/hangup.host.log" || hangup_failed "no goodbye at the host"
if grep -qE "client .* timed out" "$LOGS/hangup.host.log"; then hangup_failed "the host timed the client out"; fi
grep -h -E "connected directly|frames \(|CLIENT OK" "$LOGS/hangup.client.log"
grep -h "disconnected: " "$LOGS/hangup.host.log"

echo "=== closed output (the client's output goes nowhere any more: Ctrl+C still says goodbye, exit 0)"
start_host closed-output testdata/testsrc_720p.h264 45909
"$BIN/hyperspace-client" pair "$(cat "$HOSTCFG/pairing.txt")" --config-dir "$LOGS/closed-output" >/dev/null
closed_failed() {
  echo "FAILED: closed output: $1"
  echo "--- client output, until its reader went"; cat "$LOGS/closed-output.client.log"
  echo "--- timeout's output"; cat "$LOGS/closed-output.timeout.log"
  echo "--- host log"; cat "$LOGS/closed-output.host.log"
  exit 1
}
# A terminal that closed, or a pipe whose reader quit: every line the client
# writes after that fails. Here its stdout and stderr are a pipe, and the
# reader quits once the session is up. The client's own output is gone, so
# the host's log tells when it connected. timeout keeps a file of its own:
# a message of its on the dead pipe would end timeout itself.
FIFO="$LOGS/closed-output.fifo"
mkfifo "$FIFO"
cat "$FIFO" >"$LOGS/closed-output.client.log" &
READER_PID=$!
timeout --preserve-status 60 sh -c 'exec "$@" >"$0" 2>&1' "$FIFO" \
  "$BIN/hyperspace-client" 127.0.0.1:45909 --headless --config-dir "$LOGS/closed-output" \
  >"$LOGS/closed-output.timeout.log" 2>&1 &
CLIENT_PID=$!
for _ in $(seq 100); do
  grep -qE "client 127\.0\.0\.1:[0-9]+ connected" "$LOGS/closed-output.host.log" && break
  kill -0 $CLIENT_PID 2>/dev/null || break
  sleep 0.1
done
if ! grep -qE "client 127\.0\.0\.1:[0-9]+ connected" "$LOGS/closed-output.host.log"; then
  kill $CLIENT_PID 2>/dev/null || true
  RC=0
  wait $CLIENT_PID || RC=$?
  closed_failed "the client did not connect (exit $RC)"
fi
# The session starts a moment after the host's line; then the reader quits.
sleep 0.5
kill $READER_PID 2>/dev/null || true
wait $READER_PID 2>/dev/null || true
CHILD=$(pgrep -P $CLIENT_PID || true)
[ -n "$CHILD" ] || closed_failed "no client process under timeout"
kill -INT "$CHILD" || closed_failed "the client was gone before Ctrl+C"
RC=0
wait $CLIENT_PID || RC=$?
for _ in $(seq 100); do kill -0 $HOST_PID 2>/dev/null || break; sleep 0.1; done
kill $HOST_PID 2>/dev/null || true
wait $HOST_PID 2>/dev/null || true
[ $RC = 0 ] || closed_failed "the client exited with $RC"
grep -qE "client 127\.0\.0\.1:[0-9]+ disconnected: peer quit" "$LOGS/closed-output.host.log" || closed_failed "no goodbye at the host"
if grep -qE "client .* timed out" "$LOGS/closed-output.host.log"; then closed_failed "the host timed the client out"; fi
echo "client exit 0 with no reader for its output"
grep -h "disconnected: " "$LOGS/closed-output.host.log"

echo "=== wrong-key (a client without the pairing key must get no answer at all)"
start_host wrong-key testdata/testsrc_720p.h264 45905
mkdir -p "$LOGS/stranger"
# Same address, different key.
"$BIN/hyperspace-client" pair "hs1.$(head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=\n').127.0.0.1/45905" --config-dir "$LOGS/stranger" >/dev/null
if "$BIN/hyperspace-client" --headless --frames 1 --no-lookup --connect-timeout 2 --config-dir "$LOGS/stranger" >"$LOGS/wrong-key.client.log" 2>&1; then
  echo "FAILED: a client with the wrong key connected"; exit 1
fi
grep -q "no answer from the host" "$LOGS/wrong-key.client.log" || { echo "FAILED: unexpected error"; cat "$LOGS/wrong-key.client.log"; exit 1; }
sed -n '/Addresses tried/,$p' "$LOGS/wrong-key.client.log" | head -3
if grep -q "connected" "$LOGS/wrong-key.host.log"; then echo "FAILED: host accepted a stranger"; exit 1; fi
echo "ignored, as it should be"
# The rightful client still gets in afterwards.
"$BIN/hyperspace-client" 127.0.0.1:45905 --headless --frames 30 --config-dir "$CLIENTCFG" 2>&1 | tail -1
wait $HOST_PID 2>/dev/null || true

echo "=== saved-host (connect with no address, racing the addresses in the pairing string)"
# One host, started here: it serves the case when its pairing string has an
# address besides loopback, and is stopped (and waited for) when it has not.
start_host saved testdata/testsrc_720p.h264 45906
if grep -q '\.[0-9A-Za-z_-]*\..*[0-9]/45906' "$HOSTCFG/pairing.txt"; then
  "$BIN/hyperspace-client" pair "$(cat "$HOSTCFG/pairing.txt")" --config-dir "$LOGS/saved" >/dev/null
  if ! "$BIN/hyperspace-client" --headless --frames 60 --no-lookup --config-dir "$LOGS/saved" 2>&1 | tee "$LOGS/saved.client.log" | tail -2; then
    echo "--- host log"; cat "$LOGS/saved.host.log"; exit 1
  fi
  grep -q "CLIENT OK" "$LOGS/saved.client.log" || { echo "FAILED: saved-host"; cat "$LOGS/saved.host.log"; exit 1; }
  wait $HOST_PID 2>/dev/null || true
else
  kill $HOST_PID 2>/dev/null || true
  wait $HOST_PID 2>/dev/null || true
  echo "skipped: no address besides loopback in the pairing string"
fi

echo "=== damaged key (a host.key the host cannot use stops it and stays as it was; moving it away makes a new key)"
# What is left of a key, then bytes that are not UTF-8. The host must not
# take it for a missing key, write over it, or quote it.
KEYCFG="$LOGS/damaged-key"
mkdir -p "$KEYCFG"
printf 'hs1.left-of-a-key\377\376\n' >"$KEYCFG/host.key"
cp "$KEYCFG/host.key" "$LOGS/damaged-key.copy"
WAY_BACK="To make a new key, move or delete that file and start the host again; every paired client must then pair again."
MAY_BE_FINE="The key itself may be fine: try starting the host again first."
key_failed() {
  echo "FAILED: damaged key: $1"
  for f in "$LOGS"/damaged-key.*.log; do echo "--- $(basename "$f")"; cat "$f"; done
  exit 1
}
untouched() { # log what: rc 1, nothing written, and the file never quoted
  [ "$RC" = 1 ] || key_failed "$2 exited with $RC, expected 1"
  cmp -s "$KEYCFG/host.key" "$LOGS/damaged-key.copy" || key_failed "$2 changed host.key"
  [ "$(ls -A "$KEYCFG")" = host.key ] || key_failed "$2 left more than host.key in its folder: $(ls -A "$KEYCFG" | tr '\n' ' ')"
  if grep -qF "hs1." "$1"; then key_failed "$2 quoted the file"; fi
  if grep -qF "generated a new pairing key" "$1"; then key_failed "$2 made a new key"; fi
}
# A host that took it for a missing key would serve: timeout ends that.
RC=0
timeout 20 "$BIN/hyperspace-host" --file testdata/testsrc_720p.h264 --once --port 45910 --no-upnp --no-dht \
  --config-dir "$KEYCFG" >"$LOGS/damaged-key.serve.log" 2>&1 || RC=$?
untouched "$LOGS/damaged-key.serve.log" "the host"
grep -qxF "error: the pairing key in $KEYCFG/host.key is damaged. $WAY_BACK" "$LOGS/damaged-key.serve.log" \
  || key_failed "the host did not say the key is damaged"
RC=0
"$BIN/hyperspace-host" --relay-id --config-dir "$KEYCFG" >"$LOGS/damaged-key.relay-id.log" 2>&1 || RC=$?
untouched "$LOGS/damaged-key.relay-id.log" "--relay-id"
[ "$(cat "$LOGS/damaged-key.relay-id.log")" = "error: the pairing key in $KEYCFG/host.key is damaged. $WAY_BACK" ] \
  || key_failed "--relay-id printed more or other than its error line"
cat "$LOGS/damaged-key.relay-id.log"
# A folder where the file should be: any other read error, the same way.
mkdir -p "$LOGS/folder-key/host.key"
RC=0
"$BIN/hyperspace-host" --relay-id --config-dir "$LOGS/folder-key" >"$LOGS/damaged-key.folder.log" 2>&1 || RC=$?
[ "$RC" = 1 ] || key_failed "a folder named host.key: exit $RC, expected 1"
grep -qF "error: cannot read the pairing key in $LOGS/folder-key/host.key. $MAY_BE_FINE $WAY_BACK Reason: " "$LOGS/damaged-key.folder.log" \
  || key_failed "a folder named host.key: no read error line"
[ "$(ls -A "$LOGS/folder-key")" = host.key ] && [ -d "$LOGS/folder-key/host.key" ] && [ -z "$(ls -A "$LOGS/folder-key/host.key")" ] \
  || key_failed "a folder named host.key: something was written"
cat "$LOGS/damaged-key.folder.log"
# The way back the line gives: move the file away, start again.
mv "$KEYCFG/host.key" "$LOGS/damaged-key.moved"
RC=0
"$BIN/hyperspace-host" --relay-id --config-dir "$KEYCFG" >"$LOGS/damaged-key.id1.log" 2>"$LOGS/damaged-key.new.log" || RC=$?
[ "$RC" = 0 ] || key_failed "after the move: exit $RC"
grep -qF "generated a new pairing key ($KEYCFG/host.key)" "$LOGS/damaged-key.new.log" || key_failed "after the move: no new key"
grep -q '^hs1\.[A-Za-z0-9_-]\{43\}\.$' "$KEYCFG/host.key" || key_failed "after the move: host.key holds no key"
[ -s "$LOGS/damaged-key.id1.log" ] || key_failed "after the move: no relay id"
# The next start keeps that key.
RC=0
"$BIN/hyperspace-host" --relay-id --config-dir "$KEYCFG" >"$LOGS/damaged-key.id2.log" 2>"$LOGS/damaged-key.kept.log" || RC=$?
[ "$RC" = 0 ] || key_failed "the start after: exit $RC"
cmp -s "$LOGS/damaged-key.id1.log" "$LOGS/damaged-key.id2.log" || key_failed "the start after: another relay id"
if grep -qF "generated a new pairing key" "$LOGS/damaged-key.kept.log"; then key_failed "the start after: made a key again"; fi
# No log of this block may hold a pairing string, the new key's included.
# On a hit, only the counts are shown, never the logs. (A log count other than 7
# goes to key_failed, which prints every log: they hold only keys this run made.)
KEYLOGS=$(set -- "$LOGS"/damaged-key.*.log; echo $#)
[ "$KEYLOGS" = 7 ] || key_failed "expected 7 logs, found $KEYLOGS"
HS1=$(cat "$LOGS"/damaged-key.*.log | grep -c 'hs1\.' || true)
echo "lines with a pairing string in the $KEYLOGS damaged-key logs: $HS1"
if [ "$HS1" != 0 ]; then
  echo "FAILED: damaged key: a log holds a pairing string"
  grep -c 'hs1\.' "$LOGS"/damaged-key.*.log | sed "s|^$LOGS/||"
  exit 1
fi
echo "stopped with host.key untouched; a new key once it was moved away, kept on the next start"

echo "=== damaged saved host (the client: a host.txt it cannot use means no paired host, and pair writes over it)"
HTXT="$LOGS/damaged-host"
mkdir -p "$HTXT"
printf 'hs1.left-of-a-pairing\377\376\n' >"$HTXT/host.txt"
host_txt_failed() {
  echo "FAILED: damaged saved host: $1"
  for f in "$LOGS"/damaged-host.*.log; do echo "--- $(basename "$f")"; cat "$f"; done
  exit 1
}
RC=0
"$BIN/hyperspace-client" --headless --no-lookup --config-dir "$HTXT" >"$LOGS/damaged-host.none.log" 2>&1 || RC=$?
[ "$RC" = 2 ] || host_txt_failed "connecting: exit $RC, expected 2"
[ "$(head -1 "$LOGS/damaged-host.none.log")" = "error: no host is paired yet." ] || host_txt_failed "connecting: not the no-host line"
if grep -qF "hs1." "$LOGS/damaged-host.none.log"; then host_txt_failed "connecting: quoted the file"; fi
# A made-up key, generated here; the string is never printed.
FRESH="hs1.$(head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=\n').192.0.2.1/45910"
RC=0
"$BIN/hyperspace-client" pair "$FRESH" --config-dir "$HTXT" >"$LOGS/damaged-host.pair.log" 2>&1 || RC=$?
[ "$RC" = 0 ] || host_txt_failed "pair: exit $RC"
[ "$(cat "$HTXT/host.txt")" = "$FRESH" ] || host_txt_failed "pair: host.txt does not hold the new pairing"
[ ! -e "$HTXT/host.tmp" ] || host_txt_failed "pair: host.tmp left"
head -1 "$LOGS/damaged-host.none.log"
cat "$LOGS/damaged-host.pair.log"

if command -v python3 >/dev/null; then
  echo "=== port-forwarding (the host asks a stand-in UPnP router to forward its port)"
  python3 scripts/fake_router.py 45960 45961 203.0.113.7 "$LOGS/router.log" &
  ROUTER=$!
  sleep 0.5
  rm -f "$HOSTCFG/pairing.txt"
  HYPERSPACE_UPNP_SEARCH=127.0.0.1:45960 HYPERSPACE_PROBE_VIA=127.0.0.1 "$BIN/hyperspace-host" --file testdata/testsrc_720p.h264 --once --port 45962 \
    --no-dht --config-dir "$HOSTCFG" >"$LOGS/upnp.host.log" 2>&1 &
  HOST_PID=$!
  for _ in $(seq 100); do [ -s "$HOSTCFG/pairing.txt" ] && break; sleep 0.1; done
  grep -q "reachable from the internet at 203.0.113.7:45962.*came back in" "$LOGS/upnp.host.log" || { echo "FAILED: no verified mapping"; cat "$LOGS/upnp.host.log" "$LOGS/router.log"; exit 1; }
  grep -q "203.0.113.7/45962" "$HOSTCFG/pairing.txt" || { echo "FAILED: public address missing from the pairing string"; cat "$HOSTCFG/pairing.txt"; exit 1; }
  grep -q "AddPortMapping.*NewExternalPort=45962.*NewInternalPort=45962.*NewProtocol=UDP" "$LOGS/router.log" || { echo "FAILED: wrong mapping"; cat "$LOGS/router.log"; exit 1; }
  "$BIN/hyperspace-client" 127.0.0.1:45962 --headless --frames 30 --config-dir "$CLIENTCFG" 2>&1 | tail -1
  wait $HOST_PID 2>/dev/null || true
  grep -q "DeletePortMapping.*NewExternalPort=45962" "$LOGS/router.log" || { echo "FAILED: mapping not removed on exit"; cat "$LOGS/router.log"; exit 1; }
  echo "mapped, advertised, and removed on exit"
  kill $ROUTER 2>/dev/null || true

  echo "=== unverified forward (router maps the port but the self-test packet never returns: say so, give the firewall command)"
  python3 scripts/fake_router.py 45966 45967 203.0.113.9 "$LOGS/router3.log" &
  ROUTER=$!
  sleep 0.5
  rm -f "$HOSTCFG/pairing.txt"
  HYPERSPACE_UPNP_SEARCH=127.0.0.1:45966 "$BIN/hyperspace-host" --file testdata/testsrc_720p.h264 --port 45968 \
    --no-dht --config-dir "$HOSTCFG" >"$LOGS/unverified.host.log" 2>&1 &
  HOST_PID=$!
  for _ in $(seq 100); do [ -s "$HOSTCFG/pairing.txt" ] && break; sleep 0.1; done
  grep -q "did not come back in" "$LOGS/unverified.host.log" && grep -q "netsh advfirewall.*localport=45968" "$LOGS/unverified.host.log" \
    || { echo "FAILED: unverified forward not reported"; cat "$LOGS/unverified.host.log"; exit 1; }
  grep -q "203.0.113.9/45968" "$HOSTCFG/pairing.txt" || { echo "FAILED: mapped address missing"; exit 1; }
  echo "reported"
  kill $HOST_PID $ROUTER 2>/dev/null || true

  echo "=== carrier-grade NAT (router's WAN address is not public: must be reported, not advertised)"
  python3 scripts/fake_router.py 45963 45964 100.72.3.4 "$LOGS/router2.log" &
  ROUTER=$!
  sleep 0.5
  rm -f "$HOSTCFG/pairing.txt"
  HYPERSPACE_UPNP_SEARCH=127.0.0.1:45963 "$BIN/hyperspace-host" --file testdata/testsrc_720p.h264 --port 45965 \
    --no-dht --config-dir "$HOSTCFG" >"$LOGS/cgnat.host.log" 2>&1 &
  HOST_PID=$!
  for _ in $(seq 100); do [ -s "$HOSTCFG/pairing.txt" ] && break; sleep 0.1; done
  grep -q "carrier-grade NAT" "$LOGS/cgnat.host.log" || { echo "FAILED: CGNAT not detected"; cat "$LOGS/cgnat.host.log"; exit 1; }
  if grep -q "100.72.3.4" "$HOSTCFG/pairing.txt"; then echo "FAILED: unreachable address advertised"; exit 1; fi
  echo "detected"
  kill $HOST_PID $ROUTER 2>/dev/null || true
  rm -f "$HOSTCFG/pairing.txt"

  for loss in 2 10; do
    start_forwarder "$LOGS/relay$loss.log" $((45910 + loss)) $((45930 + loss)) $loss \
      || { echo "FAILED: the forwarder did not start"; cat "$LOGS/relay$loss.log"; exit 1; }
    run_case "loss-${loss}pct" testdata/testsrc_720p.h264 $((45930 + loss)) $((45910 + loss)) --frames 300 --test-input
    grep -E "nacks" "$LOGS/loss-${loss}pct.client.log" | tail -1 || true
  done
fi

# ---- Relay fallback: host and client each reach a relay on loopback (cases a-k).
# Port 47800 is left alone (the CI smoke test and a live relay use it).
# Failures are collected, each with both logs, so one run shows them all.
RELAY_PORT=47811
RELAY="ws://127.0.0.1:$RELAY_PORT"
DEAD=192.0.2.1/45800 # a documentation address: never answers
RHOST="$LOGS/relay-host"
"$BIN/hyperspace-host" --relay-id --config-dir "$RHOST" >"$LOGS/relay.allow" 2>/dev/null
: >"$LOGS/relay-empty.allow"
KEY=$(cut -d. -f2 "$RHOST/host.key")
RELAY_FAILED=
ERRS=
RELAY_PID=

expect() { # file ERE what
  grep -qE -- "$2" "$1" || ERRS+="  $(basename "$1"): missing $3"$'\n'
}
reject() { # file ERE what
  if grep -qE -- "$2" "$1"; then ERRS+="  $(basename "$1"): unexpected $3"$'\n'; fi
}
in_order() { # file what ERE...: each pattern on a line after the last one's
  local f=$1 what=$2 at=0 n pat
  shift 2
  for pat in "$@"; do
    n=$(tail -n +$((at + 1)) "$f" | grep -nE -m1 -- "$pat" | cut -d: -f1 || true)
    if [ -z "$n" ]; then
      ERRS+="  $(basename "$f"): $what: no \"$pat\" after line $at"$'\n'
      return 0
    fi
    at=$((at + n))
  done
}
end_case() { # name logs...
  local name=$1 f; shift
  for f in "$@"; do
    case $f in *client*) if grep -qF -- "$KEY" "$f"; then ERRS+="  $(basename "$f"): shows the pairing key"$'\n'; fi ;; esac
  done
  if [ -n "$ERRS" ]; then
    echo "FAILED: $name"; printf '%s' "$ERRS"
    for f in "$@"; do echo "--- $(basename "$f")"; cat "$f" 2>/dev/null || true; done
    RELAY_FAILED+=" $name"
  else
    echo "ok"
  fi
  ERRS=
}
stop_pid() { [ -n "${1:-}" ] || return 0; kill "$1" 2>/dev/null || true; wait "$1" 2>/dev/null || true; }
start_relay() { # log port allow-file [relay options]; retries the bind (after a kill -9, say)
  local log=$1 port=$2 allow=$3
  shift 3
  for _ in $(seq 20); do
    "$BIN/hyperspace-relay" --listen "127.0.0.1:$port" --allow "$allow" "$@" >"$log" 2>&1 &
    RELAY_PID=$!
    for _ in $(seq 20); do
      grep -q "listening on 127.0.0.1:$port" "$log" && return 0
      kill -0 $RELAY_PID 2>/dev/null || break
      sleep 0.1
    done
    stop_pid $RELAY_PID
    sleep 0.3
  done
  ERRS+="  $(basename "$log"): the relay did not start"$'\n'
  return 1
}
start_rhost() { # name port [relay]: a host with the relay set, until its link is up
  "$BIN/hyperspace-host" --file testdata/testsrc_720p.h264 --port "$2" --no-upnp --no-dht --relay "${3:-$RELAY}" \
    --config-dir "$RHOST" >"$LOGS/$1.host.log" 2>&1 &
  HOST_PID=$!
  for _ in $(seq 100); do grep -q "relay: connected to" "$LOGS/$1.host.log" && return 0; sleep 0.1; done
  ERRS+="  $1.host.log: the host's relay link did not come up"$'\n'
  return 1
}
rpair() { # dir pairing-string
  mkdir -p "$LOGS/$1"
  "$BIN/hyperspace-client" pair "$2" --config-dir "$LOGS/$1" >/dev/null
}
rclient() { # seconds log dir args...: the exit code lands in RC
  local secs=$1 log=$2 dir=$3; shift 3
  RC=0
  timeout "$secs" "$BIN/hyperspace-client" --headless --no-lookup --config-dir "$LOGS/$dir" "$@" >"$LOGS/$log" 2>&1 || RC=$?
}

start_relay "$LOGS/relay.log" $RELAY_PORT "$LOGS/relay.allow" || true
MAIN_RELAY=$RELAY_PID

echo "=== relay-a (the host's address does not answer: the session goes through the relay)"
start_rhost relay-a 45971 || true
rpair rc-a "hs1.$KEY.$DEAD,relay=$RELAY/v1"
RELAY_SEEN=$(wc -l <"$LOGS/relay.log")
rclient 40 relay-a.client.log rc-a --frames 120 --test-input --stats
[ $RC = 0 ] || ERRS+="  client exited with $RC"$'\n'
expect "$LOGS/relay-a.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/relay-a.client.log" "authenticated with the host through the relay" "the relay as the winner"
expect "$LOGS/relay-a.client.log" "connected through the relay: [0-9]+x[0-9]+" "the connected line"
expect "$LOGS/relay-a.client.log" "via relay" "the relay in the stats line"
expect "$LOGS/relay-a.client.log" "relay link: up [0-9]+ s, 0 reconnects, last close: none, in [0-9.]+ MB / out [0-9.]+ MB, dropped" "the relay link stats at exit"
for _ in $(seq 50); do grep -q "disconnected: peer quit" "$LOGS/relay-a.host.log" && break; sleep 0.1; done
expect "$LOGS/relay-a.host.log" "client .* connected through the relay" "the relayed client"
expect "$LOGS/relay-a.host.log" "disconnected: peer quit" "a clean goodbye through the relay"
grep -h -E "authenticated|connected through|relay link: " "$LOGS/relay-a.client.log" || true
# The client closed its relay link the clean way at exit: the relay saw a
# close, not a cut. Only the relay's lines from this client's run count.
relay_a_lines() { tail -n +$((RELAY_SEEN + 1)) "$LOGS/relay.log" >"$LOGS/relay-a.relay.log"; }
relay_a_lines
PEER=$(grep -oE -m1 "client [0-9]+ joined room" "$LOGS/relay-a.relay.log" | grep -oE "[0-9]+" || true)
if [ -n "$PEER" ]; then
  for _ in $(seq 50); do
    relay_a_lines
    grep -qE "client $PEER left room" "$LOGS/relay-a.relay.log" && break
    sleep 0.1
  done
  expect "$LOGS/relay-a.relay.log" "client $PEER left room [0-9a-f]{8}[^:]*: closed$" "the client's clean close"
  reject "$LOGS/relay-a.relay.log" "client $PEER left room [^:]*: connection lost" "a cut relay link"
  grep -h -E "client $PEER (joined|left) room" "$LOGS/relay-a.relay.log" || true
else
  ERRS+="  relay.log: no client joined a room during relay-a"$'\n'
fi
end_case relay-a "$LOGS/relay-a.client.log" "$LOGS/relay-a.host.log" "$LOGS/relay.log"

echo "=== relay-b (the host answers directly too: the direct path wins, the relay link closes)"
rpair rc-b "hs1.$KEY.127.0.0.1/45971,relay=$RELAY/v1"
rclient 40 relay-b.client.log rc-b --frames 60
[ $RC = 0 ] || ERRS+="  client exited with $RC"$'\n'
expect "$LOGS/relay-b.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/relay-b.client.log" "authenticated with 127.0.0.1:45971" "the direct winner"
expect "$LOGS/relay-b.client.log" "relay link closed: the host answered directly" "the relay link closing"
expect "$LOGS/relay-b.client.log" "connected directly at 127.0.0.1:45971" "the connected line"
reject "$LOGS/relay-b.client.log" "authenticated with the host through the relay" "a relayed session"
grep -h -E "authenticated|answered directly" "$LOGS/relay-b.client.log" || true
# A relay entry this client cannot use: one line, then the direct path as usual.
rpair rc-b2 "hs1.$KEY.127.0.0.1/45971,relay=ftp://relay.example"
rclient 40 relay-b2.client.log rc-b2 --frames 30
[ $RC = 0 ] || ERRS+="  client exited with $RC (bad relay entry)"$'\n'
expect "$LOGS/relay-b2.client.log" "CLIENT OK" "CLIENT OK despite a bad relay entry"
expect "$LOGS/relay-b2.client.log" "ignoring the relay in the pairing string: the relay address must start with wss://" "the bad relay entry's line"
grep -h "ignoring the relay" "$LOGS/relay-b2.client.log" || true
stop_pid $HOST_PID
end_case relay-b "$LOGS/relay-b.client.log" "$LOGS/relay-b2.client.log" "$LOGS/relay-a.host.log"

echo "=== relay-c (the relay does not allow this PC: say who can fix it)"
start_relay "$LOGS/relay-c.relay.log" 47812 "$LOGS/relay-empty.allow" || true
C_PID=$RELAY_PID RELAY_PID=$MAIN_RELAY
rpair rc-c "hs1.$KEY.$DEAD,relay=ws://127.0.0.1:47812/v1"
rclient 20 relay-c.client.log rc-c --frames 1 --connect-timeout 4
[ $RC = 1 ] || ERRS+="  client exited with $RC, expected 1"$'\n'
expect "$LOGS/relay-c.client.log" "this relay does not serve this PC yet: its operator must add the PC.s relay id .hyperspace-host --relay-id prints it.\." "the not-allowed line"
grep -h "relay ws" "$LOGS/relay-c.client.log" || true
stop_pid $C_PID
end_case relay-c "$LOGS/relay-c.client.log" "$LOGS/relay-c.relay.log"

echo "=== relay-d (the PC is not connected to the relay)"
rpair rc-d "hs1.$KEY.$DEAD,relay=$RELAY/v1"
rclient 20 relay-d.client.log rc-d --frames 1 --connect-timeout 4
[ $RC = 1 ] || ERRS+="  client exited with $RC, expected 1"$'\n'
expect "$LOGS/relay-d.client.log" "the PC is not connected to the relay .host not running, older than 0\.3\.0, or started without --relay.\." "the host-offline line"
grep -h "relay ws" "$LOGS/relay-d.client.log" || true
end_case relay-d "$LOGS/relay-d.client.log" "$LOGS/relay.log"

echo "=== relay-e (a client with the wrong key gets nowhere through the relay either)"
start_rhost relay-e 45972 || true
STRANGER=$(head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=\n')
rpair rc-e "hs1.$STRANGER.$DEAD,relay=$RELAY/v1"
rclient 20 relay-e.client.log rc-e --frames 1 --connect-timeout 4
[ $RC = 1 ] || ERRS+="  client exited with $RC, expected 1"$'\n'
expect "$LOGS/relay-e.client.log" "this relay does not serve this PC yet" "the not-allowed line"
expect "$LOGS/relay-e.client.log" "this is the pairing string it printed" "the pairing string hint"
reject "$LOGS/relay-e.host.log" "client .* connected" "an accepted stranger"
stop_pid $HOST_PID
end_case relay-e "$LOGS/relay-e.client.log" "$LOGS/relay-e.host.log"

echo "=== relay-f (the relay restarts mid-session: the links come back and the stream goes on)"
start_rhost relay-f 45973 || true
rpair rc-f "hs1.$KEY.$DEAD,relay=$RELAY/v1"
timeout 90 "$BIN/hyperspace-client" --headless --no-lookup --stats --frames 900 --config-dir "$LOGS/rc-f" >"$LOGS/relay-f.client.log" 2>&1 &
CLIENT_PID=$!
for _ in $(seq 150); do grep -q "via relay" "$LOGS/relay-f.client.log" && break; sleep 0.1; done
kill -9 $RELAY_PID 2>/dev/null || true
wait $RELAY_PID 2>/dev/null || true
sleep 0.5
start_relay "$LOGS/relay-f.relay.log" $RELAY_PORT "$LOGS/relay.allow" || true
RC=0
wait $CLIENT_PID || RC=$?
[ $RC = 0 ] || ERRS+="  client exited with $RC"$'\n'
expect "$LOGS/relay-f.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/relay-f.client.log" "relay link reconnected \([0-9]+ reconnects so far\); it had closed: " "the reconnect line"
expect "$LOGS/relay-f.client.log" "relay link: up [0-9]+ s, [1-9][0-9]* reconnects, last close: " "the reconnect count at exit"
[ "$(grep -c "relay: connected to" "$LOGS/relay-f.host.log")" -ge 2 ] || ERRS+="  relay-f.host.log: the host's relay link did not come back"$'\n'
# Whichever side gets back to the relay first: if the client's link sees the
# host come online, it makes a second session over the same link (and so the
# same local socket); if the host was back first, the session carries on and
# the host moves it to its new socket for this client. Video goes on either way.
if [ "$(grep -c "authenticated with the host through the relay" "$LOGS/relay-f.client.log")" -lt 2 ] \
  && ! grep -qE "client moved to .*through the relay" "$LOGS/relay-f.host.log"; then
  ERRS+="  relay-f: neither a second session nor the session moving to the new link"$'\n'
fi
in_order "$LOGS/relay-f.client.log" "video after the reconnect" \
  "relay link reconnected" "\] [1-9][0-9]* fps  [0-9.]+ Mbit/s.*via relay" "CLIENT OK"
reject "$LOGS/relay-f.client.log" "starting a new relay link" "a new relay link"
grep -h -E "relay link|connecting again|authenticated" "$LOGS/relay-f.client.log" || true
grep -h -E "client moved to|connected through" "$LOGS/relay-f.host.log" || true
end_case relay-f "$LOGS/relay-f.client.log" "$LOGS/relay-f.host.log" "$LOGS/relay-f.relay.log"

echo "=== relay-g (a pairing without a relay: --relay once, then plain runs use it; --relay off; --relay-check)"
rpair rc-g "hs1.$KEY.$DEAD"
rclient 40 relay-g1.client.log rc-g --frames 60 --relay "$RELAY"
[ $RC = 0 ] || ERRS+="  first client exited with $RC"$'\n'
expect "$LOGS/relay-g1.client.log" "relay setting saved to" "the saved setting"
expect "$LOGS/relay-g1.client.log" "CLIENT OK" "CLIENT OK"
grep -qx "ws://127.0.0.1:$RELAY_PORT/v1" "$LOGS/rc-g/relay.txt" || ERRS+="  relay.txt does not hold the relay"$'\n'
rclient 40 relay-g2.client.log rc-g --frames 60
[ $RC = 0 ] || ERRS+="  plain client exited with $RC"$'\n'
expect "$LOGS/relay-g2.client.log" "authenticated with the host through the relay" "the relay, remembered"
expect "$LOGS/relay-g2.client.log" "CLIENT OK" "CLIENT OK"
rclient 20 relay-g3.client.log rc-g --frames 1 --connect-timeout 2 --relay off
[ $RC = 1 ] || ERRS+="  --relay off client exited with $RC, expected 1"$'\n'
expect "$LOGS/relay-g3.client.log" "relay off .saved in .*--relay URL turns it back on" "the relay-off line"
reject "$LOGS/relay-g3.client.log" "through the relay" "the relay, though off"
rclient 20 relay-g4.client.log rc-g --frames 1 --connect-timeout 2
[ $RC = 1 ] || ERRS+="  client after --relay off exited with $RC, expected 1"$'\n'
expect "$LOGS/relay-g4.client.log" "relay off .set in " "the remembered relay-off line"
code=0; timeout 20 "$BIN/hyperspace-client" --relay-check "$RELAY" >"$LOGS/relay-g5.client.log" 2>&1 || code=$?
[ $code = 0 ] || ERRS+="  --relay-check on a live relay exited with $code"$'\n'
expect "$LOGS/relay-g5.client.log" "relay reachable" "the check line"
code=0; timeout 20 "$BIN/hyperspace-client" --relay-check ws://127.0.0.1:47819 >"$LOGS/relay-g6.client.log" 2>&1 || code=$?
[ $code = 1 ] || ERRS+="  --relay-check on no relay exited with $code, expected 1"$'\n'
reject "$LOGS/relay-g6.client.log" "os error" "an OS error number"
# A relay that is not there: the plain reason, with nothing repeated.
rpair rc-g7 "hs1.$KEY.$DEAD,relay=ws://127.0.0.1:47819/v1"
rclient 20 relay-g7.client.log rc-g7 --frames 1 --connect-timeout 2
[ $RC = 1 ] || ERRS+="  client with no relay there exited with $RC, expected 1"$'\n'
expect "$LOGS/relay-g7.client.log" "the relay is not reachable: cannot connect to 127\.0\.0\.1 port 47819: Connection refused\. On a company network, ask IT to allow 127\.0\.0\.1\.$" "the not-reachable line"
reject "$LOGS/relay-g7.client.log" "not reachable.*(os error|47819 \()" "an OS error number or a repeated address"
cat "$LOGS/relay-g5.client.log" "$LOGS/relay-g6.client.log"
grep -h "not reachable" "$LOGS/relay-g7.client.log" || true
stop_pid $HOST_PID
end_case relay-g "$LOGS"/relay-g[1-7].client.log "$LOGS/relay-f.host.log" "$LOGS/relay-f.relay.log"

echo "=== relay-h (the host restarts mid-session: the client connects again over the same relay link)"
start_rhost relay-h1 45974 || true
rpair rc-h "hs1.$KEY.$DEAD,relay=$RELAY/v1"
timeout 90 "$BIN/hyperspace-client" --headless --no-lookup --stats --frames 600 --config-dir "$LOGS/rc-h" >"$LOGS/relay-h.client.log" 2>&1 &
CLIENT_PID=$!
for _ in $(seq 150); do grep -q "via relay" "$LOGS/relay-h.client.log" && break; sleep 0.1; done
kill -9 $HOST_PID 2>/dev/null || true
wait $HOST_PID 2>/dev/null || true
sleep 0.5
start_rhost relay-h2 45974 || true
RC=0
wait $CLIENT_PID || RC=$?
[ $RC = 0 ] || ERRS+="  client exited with $RC"$'\n'
expect "$LOGS/relay-h.client.log" "CLIENT OK" "CLIENT OK"
[ "$(grep -c "authenticated with the host through the relay" "$LOGS/relay-h.client.log")" -ge 2 ] \
  || ERRS+="  relay-h.client.log: no second session through the relay"$'\n'
expect "$LOGS/relay-h.client.log" "relay link: up [0-9]+ s, 0 reconnects, " "the same link at exit"
reject "$LOGS/relay-h.client.log" "starting a new relay link" "a new relay link"
expect "$LOGS/relay-h2.host.log" "client .* connected through the relay" "the second session at the host"
grep -h -E "relay|connecting again|authenticated" "$LOGS/relay-h.client.log" | grep -v "fps " || true
stop_pid $HOST_PID
end_case relay-h "$LOGS/relay-h.client.log" "$LOGS/relay-h1.host.log" "$LOGS/relay-h2.host.log" "$LOGS/relay-f.relay.log"

echo "=== relay-i (the direct path is cut mid-session: the client connects again, through a new relay link)"
if command -v python3 >/dev/null; then
  # The direct path runs through a forwarder (no loss), so it can be cut
  # while the host, its relay link and its session stay up.
  start_rhost relay-i 45975 || true
  # Bound before the client starts: it tries the relay 600 ms in, so a slow
  # python start would let the relay win the first session.
  start_forwarder "$LOGS/relay-i.forward.log" 45977 45975 0 \
    || ERRS+="  relay-i.forward.log: the forwarder did not start"$'\n'
  rpair rc-i "hs1.$KEY.127.0.0.1/45977,relay=$RELAY/v1"
  timeout 90 "$BIN/hyperspace-client" --headless --no-lookup --stats --frames 600 --config-dir "$LOGS/rc-i" >"$LOGS/relay-i.client.log" 2>&1 &
  CLIENT_PID=$!
  for _ in $(seq 150); do grep -q "connected directly" "$LOGS/relay-i.client.log" && break; sleep 0.1; done
  grep -q "connected directly" "$LOGS/relay-i.client.log" \
    || ERRS+="  relay-i.client.log: no direct session within 15 s (through the forwarder on 45977)"$'\n'
  sleep 1
  stop_pid $FWD_PID
  RC=0
  wait $CLIENT_PID || RC=$?
  [ $RC = 0 ] || ERRS+="  client exited with $RC"$'\n'
  in_order "$LOGS/relay-i.client.log" "direct, then the relay" \
    "relay link closed: the host answered directly" "connected directly at 127\.0\.0\.1:45977" \
    "lost contact with the host; connecting again" "relay: connected to ws://127\.0\.0\.1:$RELAY_PORT" \
    "authenticated with the host through the relay" "connected through the relay: [0-9]+x[0-9]+" "CLIENT OK"
  reject "$LOGS/relay-i.client.log" "starting a new relay link" "a stopped relay link"
  in_order "$LOGS/relay-i.host.log" "direct, then the relay" \
    "client 127\.0\.0\.1:[0-9]+ connected \(fps" "client [^ ]+ connected through the relay"
  grep -h -E "relay|directly|connecting again|authenticated" "$LOGS/relay-i.client.log" | grep -v "fps " || true
  stop_pid $HOST_PID
  end_case relay-i "$LOGS/relay-i.client.log" "$LOGS/relay-i.host.log" "$LOGS/relay-i.forward.log" "$LOGS/relay-f.relay.log"
else
  echo "skipped (no python3 for the forwarder)"
fi

echo "=== relay-j (the client drops its session: the live host takes a second handshake over the same link)"
start_rhost relay-j 45978 || true
rpair rc-j "hs1.$KEY.$DEAD,relay=$RELAY/v1"
# 360 frames: the first session is cut after 2 s (about 120 at 60 fps), so
# CLIENT OK needs video on the second one too; the stats line after the
# second handshake shows it arriving.
rclient 60 relay-j.client.log rc-j --stats --frames 360 --test-reconnect
[ $RC = 0 ] || ERRS+="  client exited with $RC"$'\n'
in_order "$LOGS/relay-j.client.log" "two sessions over one link, video on both" \
  "authenticated with the host through the relay" "\] [1-9][0-9]* fps  [0-9.]+ Mbit/s" \
  "test: dropped the session without a goodbye \(--test-reconnect\); connecting again" \
  "authenticated with the host through the relay" "\] [1-9][0-9]* fps  [0-9.]+ Mbit/s" "CLIENT OK"
expect "$LOGS/relay-j.client.log" "relay link: up [0-9]+ s, 0 reconnects, " "the same link at exit"
reject "$LOGS/relay-j.client.log" "starting a new relay link|lost contact" "a new link or a lost session"
# The second handshake comes from the same relayed address while the first
# session is still live, and replaces it.
pair=$(sed -nE '/new client .* replaces /{s/.*new client ([^ ]+) replaces ([^ ]+)$/\1 \2/p;q}' "$LOGS/relay-j.host.log")
if [ -z "$pair" ]; then
  ERRS+="  relay-j.host.log: missing the new session replacing the live one"$'\n'
elif [ "${pair% *}" != "${pair#* }" ]; then
  ERRS+="  relay-j.host.log: the second session came from another address ($pair)"$'\n'
fi
[ "$(grep -c "client .* connected through the relay" "$LOGS/relay-j.host.log")" -ge 2 ] \
  || ERRS+="  relay-j.host.log: no second session at the host"$'\n'
[ "$(grep -c "joined through the relay" "$LOGS/relay-j.host.log")" = 1 ] \
  || ERRS+="  relay-j.host.log: the client did not stay on one relay link"$'\n'
grep -h -E "relay|connecting again|authenticated|frames \(" "$LOGS/relay-j.client.log" | grep -v "fps  " || true
grep -h -E "replaces|connected through|session [0-9]+ ended" "$LOGS/relay-j.host.log" || true
stop_pid $HOST_PID
stop_pid $RELAY_PID
end_case relay-j "$LOGS/relay-j.client.log" "$LOGS/relay-j.host.log" "$LOGS/relay-f.relay.log"

echo "=== relay-k (the relay's room for this PC is full: say so, and retry with a growing wait)"
start_relay "$LOGS/relay-k.relay.log" 47815 "$LOGS/relay.allow" --max-clients 1 || true
start_rhost relay-k 45979 ws://127.0.0.1:47815 || true
rpair rc-k1 "hs1.$KEY.$DEAD,relay=ws://127.0.0.1:47815/v1"
rpair rc-k2 "hs1.$KEY.$DEAD,relay=ws://127.0.0.1:47815/v1"
# The first client takes the room's one seat and keeps it past the second's run.
timeout 60 "$BIN/hyperspace-client" --headless --no-lookup --frames 720 --config-dir "$LOGS/rc-k1" >"$LOGS/relay-k1.client.log" 2>&1 &
CLIENT_PID=$!
for _ in $(seq 150); do grep -q "connected through the relay" "$LOGS/relay-k1.client.log" && break; sleep 0.1; done
rclient 30 relay-k2.client.log rc-k2 --frames 1 --connect-timeout 6
[ $RC = 1 ] || ERRS+="  second client exited with $RC, expected 1"$'\n'
expect "$LOGS/relay-k2.client.log" "relay ws://127\.0\.0\.1:47815/v1: the relay refused the connection: too many clients are already connected to this host through the relay\.$" "the room-full line"
# Quick retries at 0.25, 0.5, 1, 2 s (and 4 s, then a minute): a handful in
# 6 s, not one every few milliseconds.
n=$(grep -c "refused client for room" "$LOGS/relay-k.relay.log" || true)
[ "$n" -ge 3 ] && [ "$n" -le 8 ] || ERRS+="  relay-k.relay.log: $n refusals in 6 s, expected 3 to 8"$'\n'
RC=0
wait $CLIENT_PID || RC=$?
[ $RC = 0 ] || ERRS+="  first client exited with $RC"$'\n'
expect "$LOGS/relay-k1.client.log" "CLIENT OK" "CLIENT OK for the client in the seat"
grep -h "relay ws" "$LOGS/relay-k2.client.log" || true
echo "$n refusals"
stop_pid $HOST_PID
stop_pid $RELAY_PID
end_case relay-k "$LOGS/relay-k1.client.log" "$LOGS/relay-k2.client.log" "$LOGS/relay-k.host.log" "$LOGS/relay-k.relay.log"

# ---- Clipboard: copies generated here go through the test seam
# (HYPERSPACE_TEST_CLIPBOARD) on both sides, and are compared by size and
# sha256 only. Each text starts with a random marker that no log may show.
# Both sides pace their clipboard at a fixed 8 Mbit/s (the hosts keep
# --bitrate 32 from when it followed the video's pace). The hosts log each
# input event they take (HYPERSPACE_LOG_INPUT), and a client run with
# CLIP_PASTE=1 sends Ctrl+V after its copy's first chunk (HYPERSPACE_TEST_PASTE).
CLIP_T0=$SECONDS
CLIP_MARK=$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')
clip_decimal() { # [od-args] [file]: bytes (stdin without a file) as a derived Debug shows them: "1, 22, 255"
  od -An -v -tu1 "$@" | awk '{ for (i = 1; i <= NF; i++) printf "%s%s", (n++ ? ", " : ""), $i }'
}
# What no file but the copies may hold, searched for at the end: the marker
# as it is and as a decimal list, and from each image a 16-byte slice of its
# middle, as hex and as a decimal list. Kept in memory only, never printed.
CLIP_PATTERNS=("$CLIP_MARK" "$(printf '%s' "$CLIP_MARK" | clip_decimal)")
CLIP_IMAGES=0
CLIP_RELAY_PORT=47816
CLIP_PAIR="hs1.$KEY.$DEAD,relay=ws://127.0.0.1:$CLIP_RELAY_PORT/v1"

clip_until() { # secs file ERE [count]: until the file has count (default 1) matching lines, else 1
  local c
  for _ in $(seq $(($1 * 10))); do
    c=$(grep -cE -- "$3" "$2" 2>/dev/null || true)
    [ "${c:-0}" -ge "${4:-1}" ] && return 0
    sleep 0.1
  done
  return 1
}
# A session's clipboard totals end with each transfer sent in full, by
# numbers only: bytes, time, round trips, time at the smallest window.
CLIP_STAT='[0-9]+ bytes in [0-9]+ ms \((rtt min [0-9]+\.[0-9] median [0-9]+\.[0-9] ms|no rtt samples), [0-9]+% at window 2, [0-9]+ halvings\)'
CLIP_SENT="; sent $CLIP_STAT(, $CLIP_STAT)*(, [0-9]+ earlier not listed)?"
clip_count() { # file ERE: how many lines match
  grep -cE -- "$2" "$1" 2>/dev/null || true
}
clip_make() { # dir text-bytes image-bytes: a copy's files (0 bytes: no such item); seq is left alone
  local d=$1
  mkdir -p "$d"
  rm -f "$d/text" "$d/image.png"
  if [ "$2" -gt 0 ]; then
    # Built in two steps, so no pipe is cut short under pipefail.
    head -c "$2" /dev/urandom | base64 | tr -d '\n' >"$d/text.b64"
    printf '%s ' "$CLIP_MARK" >"$d/text"
    head -c $(($2 - ${#CLIP_MARK} - 1)) "$d/text.b64" >>"$d/text"
    rm -f "$d/text.b64"
  fi
  if [ "$3" -gt 0 ]; then
    { printf '\211PNG\r\n\032\n'; head -c $(($3 - 8)) /dev/urandom; } >"$d/image.png"
    CLIP_PATTERNS+=("$(od -An -v -tx1 -j $(($3 / 2)) -N 16 "$d/image.png" | tr -d ' \n')")
    CLIP_PATTERNS+=("$(clip_decimal -j $(($3 / 2)) -N 16 "$d/image.png")")
    CLIP_IMAGES=$((CLIP_IMAGES + 1))
  fi
}
clip_seq() { # dir n: the files in dir are now copy n (written whole, then renamed)
  echo "$2" >"$1/seq.tmp"
  mv "$1/seq.tmp" "$1/seq"
}
clip_want() { # dir n: the lines the other side records for the copy in dir, as its transfer n
  local f kind
  for f in text image.png; do
    if [ -e "$1/$f" ]; then
      kind=png
      if [ "$f" = text ]; then kind=text; fi
      echo "$2 $kind $(wc -c <"$1/$f" | tr -d ' ') $(sha256sum "$1/$f" | cut -d' ' -f1)"
    fi
  done
}
clip_wait() { # secs want-file received-file who: until the received file holds every wanted line
  local line ok
  for _ in $(seq $(($1 * 10))); do
    ok=1
    while IFS= read -r line; do
      grep -qxF -- "$line" "$3" 2>/dev/null || ok=
    done <"$2"
    [ -n "$ok" ] && return 0
    sleep 0.1
  done
  ERRS+="  $4 did not record the copy within $1 s"$'\n'
}
clip_says() { # text-bytes image-bytes: how a log line names that copy (an ERE)
  local t="text \\($1 bytes\\)" i="image \\(PNG, $2 bytes\\)"
  if [ "$1" -gt 0 ] && [ "$2" -gt 0 ]; then
    echo "$t and $i"
  elif [ "$1" -gt 0 ]; then
    echo "$t"
  else
    echo "$i"
  fi
}
clip_host() { # name port ready-ERE host-args...: a host sharing the seam in $LOGS/<name>-host, until its log shows ready-ERE
  # With MIC_SEAM set, it takes the microphone into the test sink too.
  local name=$1 port=$2 ready=$3
  shift 3
  mkdir -p "$LOGS/$name-host"
  HYPERSPACE_TEST_CLIPBOARD="$LOGS/$name-host" HYPERSPACE_LOG_INPUT=1 HYPERSPACE_TEST_MIC="${MIC_SEAM:-}" \
    "$BIN/hyperspace-host" --file testdata/testsrc_720p.h264 --port "$port" \
    --no-upnp --no-dht --bitrate 32 "$@" >"$LOGS/$name.host.log" 2>&1 &
  HOST_PID=$!
  clip_until 10 "$LOGS/$name.host.log" "$ready" || ERRS+="  $name.host.log: no \"$ready\" within 10 s"$'\n'
}
clip_direct_host() { # name port [host-args...]: a direct host (--once), and a client config paired with it in $LOGS/cc-<name>
  local name=$1 port=$2
  shift 2
  rm -f "$HOSTCFG/pairing.txt"
  clip_host "$name" "$port" "listening" --once --config-dir "$HOSTCFG" "$@"
  for _ in $(seq 50); do [ -s "$HOSTCFG/pairing.txt" ] && break; sleep 0.1; done
  if [ -s "$HOSTCFG/pairing.txt" ]; then
    "$BIN/hyperspace-client" pair "$(cat "$HOSTCFG/pairing.txt")" --config-dir "$LOGS/cc-$name" >/dev/null \
      || ERRS+="  $name: the client could not pair"$'\n'
  else
    ERRS+="  $name: the host saved no pairing string"$'\n'
  fi
}
clip_client() { # name client-args...: a headless client sharing the seam in $LOGS/<name>-client, in the background
  local name=$1
  shift
  mkdir -p "$LOGS/$name-client"
  HYPERSPACE_TEST_CLIPBOARD="$LOGS/$name-client" HYPERSPACE_TEST_PASTE="${CLIP_PASTE:-}" \
    "$BIN/hyperspace-client" --headless "$@" >"$LOGS/$name.client.log" 2>&1 &
  CLIENT_PID=$!
}
clip_stop() { # Ctrl+C to the client itself (nothing in between passes it on twice); its exit code lands in RC
  kill -INT "$CLIENT_PID" 2>/dev/null || true
  for _ in $(seq 100); do kill -0 "$CLIENT_PID" 2>/dev/null || break; sleep 0.1; done
  if kill -0 "$CLIENT_PID" 2>/dev/null; then
    kill -9 "$CLIENT_PID" 2>/dev/null || true
    ERRS+="  the client was still running 10 s after Ctrl+C"$'\n'
  fi
  RC=0
  wait "$CLIENT_PID" || RC=$?
}
clip_session() { # name host-text host-image client-text client-image secs client-args...
  # Both copies are made before the client starts. The client's is copy 1
  # at once (it waits for the session); the host's becomes copy 1 once the
  # host's session has its clipboard on. Each side must record the other's
  # copy, by size and sha256, and nothing else; then Ctrl+C on the client.
  local name=$1 ht=$2 hi=$3 ct=$4 ci=$5 secs=$6 hs cs
  shift 6
  clip_make "$LOGS/$name-host" "$ht" "$hi"
  clip_make "$LOGS/$name-client" "$ct" "$ci"
  clip_want "$LOGS/$name-host" 1 >"$LOGS/$name.client.want"
  clip_want "$LOGS/$name-client" 1 >"$LOGS/$name.host.want"
  clip_seq "$LOGS/$name-client" 1
  clip_client "$name" "$@"
  if clip_until 20 "$LOGS/$name.host.log" "clipboard: on$"; then
    clip_seq "$LOGS/$name-host" 1
    clip_wait "$secs" "$LOGS/$name.host.want" "$LOGS/$name-host/received" "the host"
    clip_wait "$secs" "$LOGS/$name.client.want" "$LOGS/$name-client/received" "the client"
    # Each sender says "sent" once its last chunk is acknowledged.
    clip_until 5 "$LOGS/$name.host.log" "clipboard: sent " || ERRS+="  $name.host.log: no \"clipboard: sent\" line"$'\n'
    clip_until 5 "$LOGS/$name.client.log" "clipboard: sent " || ERRS+="  $name.client.log: no \"clipboard: sent\" line"$'\n'
  else
    ERRS+="  $name.host.log: no \"clipboard: on\" within 20 s"$'\n'
  fi
  clip_stop
  [ "$RC" = 0 ] || ERRS+="  client exited with $RC"$'\n'
  clip_until 10 "$LOGS/$name.host.log" "session [0-9]+ ended" || ERRS+="  $name.host.log: the session did not end"$'\n'
  hs=$(clip_says "$ht" "$hi")
  cs=$(clip_says "$ct" "$ci")
  expect "$LOGS/$name.client.log" "CLIENT OK" "CLIENT OK"
  expect "$LOGS/$name.host.log" "disconnected: peer quit" "a clean goodbye"
  expect "$LOGS/$name.client.log" "clipboard: on$" "the clipboard on"
  expect "$LOGS/$name.host.log" "clipboard: sent $hs$" "the sent line (type and size)"
  expect "$LOGS/$name.client.log" "clipboard: received $hs$" "the received line (type and size)"
  expect "$LOGS/$name.client.log" "clipboard: sent $cs$" "the sent line (type and size)"
  expect "$LOGS/$name.host.log" "clipboard: received $cs$" "the received line (type and size)"
  expect "$LOGS/$name.host.log" "; clipboard: 1 sent \([0-9]+ bytes\), 1 received \([0-9]+ bytes\), [0-9]+ chunks resent; sent $CLIP_STAT$" \
    "the clipboard totals on the end line"
  expect "$LOGS/$name.client.log" "clipboard: 1 sent \([0-9]+ bytes\), 1 received \([0-9]+ bytes\), [0-9]+ chunks resent; sent $CLIP_STAT$" \
    "the session's clipboard totals"
  # Each copy recorded once, and nothing else.
  cmp -s "$LOGS/$name.host.want" "$LOGS/$name-host/received" 2>/dev/null \
    || ERRS+="  $name-host/received: not exactly the client's copy, once"$'\n'
  cmp -s "$LOGS/$name.client.want" "$LOGS/$name-client/received" 2>/dev/null \
    || ERRS+="  $name-client/received: not exactly the host's copy, once"$'\n'
  grep -h "clipboard: " "$LOGS/$name.client.log" "$LOGS/$name.host.log" | grep -v "fps " || true
}

echo "=== clip-direct (a text and a 3 MiB image each way at once, on the direct path)"
T=$SECONDS
clip_direct_host clip-direct 45981
clip_session clip-direct 65536 3145728 65536 3145728 40 127.0.0.1:45981 --config-dir "$LOGS/cc-clip-direct"
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case clip-direct "$LOGS/clip-direct.client.log" "$LOGS/clip-direct.host.log"

echo "=== clip-small (576-byte packets: about a thousand chunks each way)"
T=$SECONDS
clip_direct_host clip-small 45982
clip_session clip-small 16384 524288 16384 524288 30 127.0.0.1:45982 --config-dir "$LOGS/cc-clip-small" --packet-size 576
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case clip-small "$LOGS/clip-small.client.log" "$LOGS/clip-small.host.log"

echo "=== clip-loss (10 % of the packets lost each way: chunks are resent until both copies arrive whole)"
if command -v python3 >/dev/null; then
  T=$SECONDS
  start_forwarder "$LOGS/clip-loss.forward.log" 45983 45984 10 || ERRS+="  clip-loss.forward.log: the forwarder did not start"$'\n'
  clip_direct_host clip-loss 45984
  clip_session clip-loss 16384 1048576 16384 1048576 40 127.0.0.1:45983 --config-dir "$LOGS/cc-clip-loss"
  expect "$LOGS/clip-loss.host.log" "; clipboard: 1 sent .*, [1-9][0-9]* chunks resent$CLIP_SENT$" "chunks resent by the host"
  expect "$LOGS/clip-loss.client.log" "clipboard: 1 sent .*, [1-9][0-9]* chunks resent$CLIP_SENT$" "chunks resent by the client"
  stop_pid $HOST_PID
  stop_pid $FWD_PID
  echo "$((SECONDS - T)) s"
  end_case clip-loss "$LOGS/clip-loss.client.log" "$LOGS/clip-loss.host.log" "$LOGS/clip-loss.forward.log"
else
  echo "skipped (no python3 for the forwarder)"
fi

echo "=== clip-off (--no-clipboard on the client: both sides say it is off, and nothing is sent)"
T=$SECONDS
clip_direct_host clip-off 45985
clip_make "$LOGS/clip-off-host" 4096 0
clip_seq "$LOGS/clip-off-host" 1
clip_make "$LOGS/clip-off-client" 4096 0
clip_seq "$LOGS/clip-off-client" 1
clip_client clip-off 127.0.0.1:45985 --config-dir "$LOGS/cc-clip-off" --frames 60 --no-clipboard
for _ in $(seq 300); do kill -0 "$CLIENT_PID" 2>/dev/null || break; sleep 0.1; done
clip_stop
[ "$RC" = 0 ] || ERRS+="  client exited with $RC"$'\n'
clip_until 10 "$LOGS/clip-off.host.log" "session [0-9]+ ended" || ERRS+="  clip-off.host.log: the session did not end"$'\n'
expect "$LOGS/clip-off.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/clip-off.client.log" "clipboard: off \(--no-clipboard\)$" "the client's off line"
expect "$LOGS/clip-off.host.log" "clipboard: off \(not shared by the client\)$" "the host's off line"
reject "$LOGS/clip-off.client.log" "clipboard: on$" "the clipboard on"
reject "$LOGS/clip-off.host.log" "clipboard: on$" "the clipboard on"
reject "$LOGS/clip-off.host.log" "; clipboard: " "clipboard totals on the end line"
[ ! -e "$LOGS/clip-off-host/received" ] || ERRS+="  clip-off-host: the host recorded a copy"$'\n'
[ ! -e "$LOGS/clip-off-client/received" ] || ERRS+="  clip-off-client: the client recorded a copy"$'\n'
grep -h "clipboard: " "$LOGS/clip-off.client.log" "$LOGS/clip-off.host.log" || true
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case clip-off "$LOGS/clip-off.client.log" "$LOGS/clip-off.host.log"

echo "=== clip-host-off (--no-clipboard on the host: both sides say it is off, and nothing is sent)"
T=$SECONDS
N=clip-host-off
clip_direct_host $N 45988 --no-clipboard
clip_make "$LOGS/$N-host" 4096 0
clip_seq "$LOGS/$N-host" 1
clip_make "$LOGS/$N-client" 4096 0
clip_seq "$LOGS/$N-client" 1
clip_client $N 127.0.0.1:45988 --config-dir "$LOGS/cc-$N" --frames 60
for _ in $(seq 300); do kill -0 "$CLIENT_PID" 2>/dev/null || break; sleep 0.1; done
clip_stop
[ "$RC" = 0 ] || ERRS+="  client exited with $RC"$'\n'
clip_until 10 "$LOGS/$N.host.log" "session [0-9]+ ended" || ERRS+="  $N.host.log: the session did not end"$'\n'
expect "$LOGS/$N.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/$N.host.log" "clipboard: off \(--no-clipboard\)$" "the host's off line"
expect "$LOGS/$N.client.log" "clipboard: off \(not shared by the host\)$" "the client's off line"
reject "$LOGS/$N.client.log" "clipboard: on$" "the clipboard on"
reject "$LOGS/$N.host.log" "clipboard: on$" "the clipboard on"
reject "$LOGS/$N.host.log" "; clipboard: " "clipboard totals on the end line"
reject "$LOGS/$N.client.log" "clipboard: [0-9]+ sent" "the session's clipboard totals"
[ ! -e "$LOGS/$N-host/received" ] || ERRS+="  $N-host: the host recorded a copy"$'\n'
[ ! -e "$LOGS/$N-client/received" ] || ERRS+="  $N-client: the client recorded a copy"$'\n'
grep -h "clipboard: " "$LOGS/$N.client.log" "$LOGS/$N.host.log" || true
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case $N "$LOGS/$N.client.log" "$LOGS/$N.host.log"

# A paste on the PC while a copy from the client comes in: the client
# presses Ctrl+V right after its copy's first chunk, then taps Shift.
CLIP_KEY='input: Key \{ scancode: '
echo "=== clip-paste-held (Ctrl+V during a 128 KiB copy: held until the copy is in, then every key lands, in order)"
T=$SECONDS
N=clip-paste-held
clip_direct_host $N 45991
CLIP_PASTE=1
clip_session $N 1024 0 0 131072 30 127.0.0.1:45991 --config-dir "$LOGS/cc-$N"
CLIP_PASTE=
cs=$(clip_says 0 131072)
expect "$LOGS/$N.client.log" "test: Ctrl\+V sent after the first chunk of a copy$" "the test paste"
# Ctrl lands at once; V and every key after it wait for the copy.
in_order "$LOGS/$N.host.log" "the paste held until the copy was in" \
  "${CLIP_KEY}29, down: true \}$" \
  "clipboard: received $cs$" \
  "${CLIP_KEY}47, down: true \}$" \
  "${CLIP_KEY}47, down: false \}$" \
  "${CLIP_KEY}29, down: false \}$" \
  "${CLIP_KEY}42, down: true \}$" \
  "${CLIP_KEY}42, down: false \}$" \
  "clipboard: paste \(ctrl-v\) during a copy: held [0-9]+ ms \(the copy arrived, 5 input events\), [0-9]+ bytes left, estimated [0-9]+ ms$"
[ "$(clip_count "$LOGS/$N.host.log" "$CLIP_KEY")" = 6 ] || ERRS+="  $N.host.log: not six keys, each landed once"$'\n'
expect "$LOGS/$N.host.log" "session [0-9]+ ended .*, 6 input events, " "six input events on the end line"
grep -h -F "test: Ctrl" "$LOGS/$N.client.log" || true
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case $N "$LOGS/$N.client.log" "$LOGS/$N.host.log"

echo "=== clip-paste-not-held (Ctrl+V during a 2 MiB copy: it cannot be in within a second, so no key waits)"
T=$SECONDS
N=clip-paste-not-held
clip_direct_host $N 45992
CLIP_PASTE=1
clip_session $N 1024 0 0 2097152 30 127.0.0.1:45992 --config-dir "$LOGS/cc-$N"
CLIP_PASTE=
cs=$(clip_says 0 2097152)
expect "$LOGS/$N.client.log" "test: Ctrl\+V sent after the first chunk of a copy$" "the test paste"
in_order "$LOGS/$N.host.log" "every key landed before the copy was in" \
  "${CLIP_KEY}29, down: true \}$" \
  "${CLIP_KEY}47, down: true \}$" \
  "clipboard: paste \(ctrl-v\) during a copy: not held, [0-9]+ bytes left, estimated [0-9]{4,} ms$" \
  "${CLIP_KEY}42, down: false \}$" \
  "clipboard: received $cs$"
[ "$(clip_count "$LOGS/$N.host.log" "$CLIP_KEY")" = 6 ] || ERRS+="  $N.host.log: not six keys, each landed once"$'\n'
expect "$LOGS/$N.host.log" "session [0-9]+ ended .*, 6 input events, " "six input events on the end line"
reject "$LOGS/$N.host.log" "clipboard: paste .*: held " "a held paste"
grep -h -F "test: Ctrl" "$LOGS/$N.client.log" || true
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case $N "$LOGS/$N.client.log" "$LOGS/$N.host.log"

echo "=== clip-relay (about 4 MiB from the host and 1 MiB back, through the relay, which drops none of it)"
T=$SECONDS
start_relay "$LOGS/clip.relay.log" $CLIP_RELAY_PORT "$LOGS/relay.allow" || true
CLIP_RELAY_PID=$RELAY_PID
clip_host clip-relay 45986 "relay: connected to" --config-dir "$RHOST" --relay "ws://127.0.0.1:$CLIP_RELAY_PORT"
rpair cc-clip-relay "$CLIP_PAIR"
clip_session clip-relay 65536 4128768 16384 1048576 40 --no-lookup --config-dir "$LOGS/cc-clip-relay"
expect "$LOGS/clip-relay.client.log" "authenticated with the host through the relay" "the relayed session"
expect "$LOGS/clip-relay.client.log" "relay link: up [0-9]+ s, 0 reconnects, .*, dropped 0( \(and [0-9]+ while the link was down\))?$" \
  "a client relay link that dropped nothing once up"
PEER=$(grep -oE -m1 "client [0-9]+ joined room" "$LOGS/clip.relay.log" | grep -oE "[0-9]+" || true)
if [ -n "$PEER" ]; then
  clip_until 5 "$LOGS/clip.relay.log" "client $PEER left room" || true
  expect "$LOGS/clip.relay.log" "client $PEER left room [^(]*\(dropped 0 queued, 0 over rate\)" "the client's leave line, nothing dropped"
else
  ERRS+="  clip.relay.log: no client joined a room"$'\n'
fi
stop_pid $HOST_PID
clip_until 5 "$LOGS/clip.relay.log" "host left room" || true
expect "$LOGS/clip.relay.log" "host left room [^(]*\(dropped 0 queued, 0 over rate\)" "the host's leave line, nothing dropped"
reject "$LOGS/clip-relay.host.log" "relay link: dropped [1-9]" "datagrams dropped on the host's relay link"
grep -h -E "(joined|left) room" "$LOGS/clip.relay.log" || true
echo "$((SECONDS - T)) s"
end_case clip-relay "$LOGS/clip-relay.client.log" "$LOGS/clip-relay.host.log" "$LOGS/clip.relay.log"

echo "=== clip-reconnect (the client drops its session and connects again: each session's clipboard starts afresh)"
T=$SECONDS
N=clip-reconnect
clip_host $N 45987 "relay: connected to" --config-dir "$RHOST" --relay "ws://127.0.0.1:$CLIP_RELAY_PORT"
rpair cc-$N "$CLIP_PAIR"
# The first session is cut 2 s in: its copies are small, made beforehand,
# and the host's becomes copy 1 the moment its clipboard is on.
clip_make "$LOGS/$N-host" 8192 0
clip_make "$LOGS/$N-client" 8192 0
clip_want "$LOGS/$N-host" 1 >"$LOGS/$N.client.want"
clip_want "$LOGS/$N-client" 1 >"$LOGS/$N.host.want"
clip_seq "$LOGS/$N-client" 1
clip_client $N --no-lookup --config-dir "$LOGS/cc-$N" --test-reconnect
if clip_until 20 "$LOGS/$N.host.log" "clipboard: on$"; then
  clip_seq "$LOGS/$N-host" 1
  clip_wait 10 "$LOGS/$N.host.want" "$LOGS/$N-host/received" "the host (first session)"
  clip_wait 10 "$LOGS/$N.client.want" "$LOGS/$N-client/received" "the client (first session)"
  if clip_until 20 "$LOGS/$N.host.log" "clipboard: on$" 2; then
    # Transfer 1 again on each side, in a new session: a sender or receiver
    # that kept the first session's state would skip or refuse it.
    clip_make "$LOGS/$N-host" 8192 65536
    clip_make "$LOGS/$N-client" 8192 65536
    clip_want "$LOGS/$N-host" 2 >>"$LOGS/$N.client.want"
    clip_want "$LOGS/$N-client" 2 >>"$LOGS/$N.host.want"
    clip_seq "$LOGS/$N-host" 2
    clip_seq "$LOGS/$N-client" 2
    clip_wait 20 "$LOGS/$N.host.want" "$LOGS/$N-host/received" "the host (second session)"
    clip_wait 20 "$LOGS/$N.client.want" "$LOGS/$N-client/received" "the client (second session)"
    clip_until 5 "$LOGS/$N.host.log" "clipboard: sent " 2 || ERRS+="  $N.host.log: no second \"clipboard: sent\" line"$'\n'
    clip_until 5 "$LOGS/$N.client.log" "clipboard: sent " 2 || ERRS+="  $N.client.log: no second \"clipboard: sent\" line"$'\n'
  else
    ERRS+="  $N.host.log: no second session with the clipboard on within 20 s"$'\n'
  fi
else
  ERRS+="  $N.host.log: no \"clipboard: on\" within 20 s"$'\n'
fi
clip_stop
[ "$RC" = 0 ] || ERRS+="  client exited with $RC"$'\n'
clip_until 10 "$LOGS/$N.host.log" "session [0-9]+ ended" 2 || ERRS+="  $N.host.log: the two sessions did not end"$'\n'
expect "$LOGS/$N.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/$N.client.log" "test: dropped the session without a goodbye" "the dropped first session"
expect "$LOGS/$N.host.log" "new client .* replaces " "the second session replacing the first"
[ "$(clip_count "$LOGS/$N.client.log" "clipboard: on$")" = 2 ] || ERRS+="  $N.client.log: not two sessions with the clipboard on"$'\n'
# Each session counts its own transfers: one sent and one received in each.
[ "$(clip_count "$LOGS/$N.client.log" "clipboard: 1 sent \([0-9]+ bytes\), 1 received \([0-9]+ bytes\), [0-9]+ chunks resent; sent $CLIP_STAT$")" = 2 ] \
  || ERRS+="  $N.client.log: not one sent and one received in each session"$'\n'
[ "$(clip_count "$LOGS/$N.host.log" "; clipboard: 1 sent \([0-9]+ bytes\), 1 received \([0-9]+ bytes\), [0-9]+ chunks resent; sent $CLIP_STAT$")" = 2 ] \
  || ERRS+="  $N.host.log: not one sent and one received in each session"$'\n'
cmp -s "$LOGS/$N.host.want" "$LOGS/$N-host/received" 2>/dev/null \
  || ERRS+="  $N-host/received: not exactly the client's two copies, once each"$'\n'
cmp -s "$LOGS/$N.client.want" "$LOGS/$N-client/received" 2>/dev/null \
  || ERRS+="  $N-client/received: not exactly the host's two copies, once each"$'\n'
grep -h -E "clipboard: |test: dropped|replaces" "$LOGS/$N.client.log" "$LOGS/$N.host.log" | grep -v "fps " || true
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case $N "$LOGS/$N.client.log" "$LOGS/$N.host.log" "$LOGS/clip.relay.log"

echo "=== clip-cut (a client copy cut off by the session's end goes again in the next session, once)"
T=$SECONDS
N=clip-cut
clip_host $N 45989 "relay: connected to" --config-dir "$RHOST" --relay "ws://127.0.0.1:$CLIP_RELAY_PORT"
rpair cc-$N "$CLIP_PAIR"
# About 6 MiB at the client's pace of 8 Mbit/s takes over 6 s, and
# --test-reconnect cuts the first session 2 s in: mid-transfer. The host
# makes no copy.
clip_make "$LOGS/$N-client" 8192 6291456
clip_want "$LOGS/$N-client" 1 >"$LOGS/$N.host.want"
clip_seq "$LOGS/$N-client" 1
clip_client $N --no-lookup --config-dir "$LOGS/cc-$N" --test-reconnect
if clip_until 20 "$LOGS/$N.host.log" "clipboard: on$" 2; then
  clip_wait 30 "$LOGS/$N.host.want" "$LOGS/$N-host/received" "the host (second session)"
  clip_until 5 "$LOGS/$N.client.log" "clipboard: sent " || ERRS+="  $N.client.log: no \"clipboard: sent\" line"$'\n'
else
  ERRS+="  $N.host.log: no second session with the clipboard on within 20 s"$'\n'
fi
clip_stop
[ "$RC" = 0 ] || ERRS+="  client exited with $RC"$'\n'
clip_until 10 "$LOGS/$N.host.log" "session [0-9]+ ended" 2 || ERRS+="  $N.host.log: the two sessions did not end"$'\n'
cs=$(clip_says 8192 6291456)
expect "$LOGS/$N.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/$N.client.log" "test: dropped the session without a goodbye" "the dropped first session"
expect "$LOGS/$N.host.log" "new client .* replaces " "the second session replacing the first"
# Nothing got across in the first session; the copy went whole in the
# second, once, and the host sent nothing.
[ "$(clip_count "$LOGS/$N.client.log" "[]] clipboard: 0 sent \(0 bytes\), 0 received \(0 bytes\), [0-9]+ chunks resent$")" = 1 ] \
  || ERRS+="  $N.client.log: not one session that sent nothing"$'\n'
[ "$(clip_count "$LOGS/$N.client.log" "[]] clipboard: 1 sent \([0-9]+ bytes\), 0 received \(0 bytes\), [0-9]+ chunks resent; sent $CLIP_STAT$")" = 1 ] \
  || ERRS+="  $N.client.log: not one session that sent the copy"$'\n'
[ "$(clip_count "$LOGS/$N.host.log" "; clipboard: 0 sent \(0 bytes\), 0 received \(0 bytes\), [0-9]+ chunks resent$")" = 1 ] \
  || ERRS+="  $N.host.log: not one session that received nothing"$'\n'
[ "$(clip_count "$LOGS/$N.host.log" "; clipboard: 0 sent \(0 bytes\), 1 received \([0-9]+ bytes\), [0-9]+ chunks resent$")" = 1 ] \
  || ERRS+="  $N.host.log: not one session that received the copy"$'\n'
# In that order: the session that sent nothing came first. Timing alone
# would let the copy finish in the first session and pass the counts above.
[ "$(clip_count "$LOGS/$N.client.log" "clipboard: on$")" = 2 ] || ERRS+="  $N.client.log: not two sessions with the clipboard on"$'\n'
[ "$(grep -m1 -oE -- "clipboard: [0-9]+ sent" "$LOGS/$N.client.log" || true)" = "clipboard: 0 sent" ] \
  || ERRS+="  $N.client.log: the first session did not end with the copy still unsent"$'\n'
[ "$(grep -m1 -oE -- "; clipboard: [0-9]+ sent \([0-9]+ bytes\), [0-9]+ received" "$LOGS/$N.host.log" || true)" \
  = "; clipboard: 0 sent (0 bytes), 0 received" ] || ERRS+="  $N.host.log: the first session received something"$'\n'
[ "$(clip_count "$LOGS/$N.client.log" "clipboard: sent $cs$")" = 1 ] || ERRS+="  $N.client.log: not one \"sent\" line for the copy"$'\n'
[ "$(clip_count "$LOGS/$N.host.log" "clipboard: received $cs$")" = 1 ] || ERRS+="  $N.host.log: not one \"received\" line for the copy"$'\n'
cmp -s "$LOGS/$N.host.want" "$LOGS/$N-host/received" 2>/dev/null \
  || ERRS+="  $N-host/received: not exactly the client's copy, once"$'\n'
[ ! -e "$LOGS/$N-client/received" ] || ERRS+="  $N-client: the client recorded a copy"$'\n'
grep -h -E "clipboard: |test: dropped|replaces" "$LOGS/$N.client.log" "$LOGS/$N.host.log" | grep -v "fps " || true
stop_pid $HOST_PID
stop_pid $CLIP_RELAY_PID
echo "$((SECONDS - T)) s"
end_case $N "$LOGS/$N.client.log" "$LOGS/$N.host.log" "$LOGS/clip.relay.log"
echo "clipboard cases: $((SECONDS - CLIP_T0)) s"

# The microphone, client to host: a headless client sends a test tone in
# bursts of 0.6 s once a second. Only counts and levels are logged, so a
# tone at half scale proves each burst arrived whole and in order.
MIC_T0=$SECONDS
echo "=== mic-on (--mic-tone into the host's test sink: each burst arrives whole, at the tone's level)"
T=$SECONDS
MIC_SEAM=1
clip_direct_host mic-on 45993
MIC_SEAM=
clip_client mic-on 127.0.0.1:45993 --config-dir "$LOGS/cc-mic-on" --mic-tone 1000
clip_until 15 "$LOGS/mic-on.host.log" "mic: burst [0-9]+ ended after" 3 || ERRS+="  mic-on.host.log: 3 bursts did not end within 15 s"$'\n'
clip_stop
[ "$RC" = 0 ] || ERRS+="  client exited with $RC"$'\n'
clip_until 10 "$LOGS/mic-on.host.log" "session [0-9]+ ended" || ERRS+="  mic-on.host.log: the session did not end"$'\n'
expect "$LOGS/mic-on.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/mic-on.host.log" "disconnected: peer quit" "a clean goodbye"
expect "$LOGS/mic-on.client.log" "mic: on, sending a 1000 Hz test tone in bursts$" "the client's mic line"
expect "$LOGS/mic-on.client.log" "mic: sent [0-9]+ bursts of the test tone, [0-9]+ packets$" "the client's tone totals"
expect "$LOGS/mic-on.host.log" "mic: on, into a test sink that plays nothing \(HYPERSPACE_TEST_MIC\)$" "the host's mic line"
expect "$LOGS/mic-on.host.log" "mic: burst 1 started$" "the first burst's start"
# Nothing lost or out of order on loopback; the sink's pace is not the
# client's, so underruns and drops are not counted on.
whole=$(clip_count "$LOGS/mic-on.host.log" "mic: burst [0-9]+ ended after [0-9.]+s: [0-9]+ packets, 0 late, 0 gaps \(0 ms of silence\), [0-9]+ underruns, [0-9]+ ms dropped; level -9\.0 dBFS, peak -6\.0 dBFS$")
[ "${whole:-0}" -ge 3 ] || ERRS+="  mic-on.host.log: ${whole:-0} bursts ended whole at the tone's level, not 3 or more"$'\n'
reject "$LOGS/mic-on.host.log" "mic: burst [0-9]+ (cut short|unplayed)" "a burst cut short or unplayed"
expect "$LOGS/mic-on.host.log" "session [0-9]+ ended .*; mic: [0-9]+ bursts, [0-9]+ packets, 0 late, 0 gaps$" "the mic totals on the end line"
grep -h "mic: " "$LOGS/mic-on.client.log" "$LOGS/mic-on.host.log" || true
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case mic-on "$LOGS/mic-on.client.log" "$LOGS/mic-on.host.log"

echo "=== mic-none (--mic-tone to a host with no virtual microphone: both sides say so, the session goes on)"
T=$SECONDS
clip_direct_host mic-none 45994
clip_client mic-none 127.0.0.1:45994 --config-dir "$LOGS/cc-mic-none" --frames 60 --mic-tone 1000
for _ in $(seq 300); do kill -0 "$CLIENT_PID" 2>/dev/null || break; sleep 0.1; done
clip_stop
[ "$RC" = 0 ] || ERRS+="  client exited with $RC"$'\n'
clip_until 10 "$LOGS/mic-none.host.log" "session [0-9]+ ended" || ERRS+="  mic-none.host.log: the session did not end"$'\n'
expect "$LOGS/mic-none.client.log" "CLIENT OK" "CLIENT OK"
expect "$LOGS/mic-none.client.log" "mic: not taken by the host$" "the client's not-taken line"
expect "$LOGS/mic-none.host.log" "mic: not available: this host has no virtual microphone to play it into$" "the host's not-available line"
reject "$LOGS/mic-none.client.log" "mic: on" "the tone on"
reject "$LOGS/mic-none.host.log" "mic: burst" "a burst"
reject "$LOGS/mic-none.host.log" "; mic: " "mic totals on the end line"
grep -h "mic: " "$LOGS/mic-none.client.log" "$LOGS/mic-none.host.log" || true
stop_pid $HOST_PID
echo "$((SECONDS - T)) s"
end_case mic-none "$LOGS/mic-none.client.log" "$LOGS/mic-none.host.log"
echo "mic cases: $((SECONDS - MIC_T0)) s"

# These hosts never watch for refused input (only a Windows host does), so
# no client may say the PC refuses the remote mouse and keyboard. A failure
# here is recorded, not fatal at once, so the summary below still lists the
# relay cases that failed too.
CHECKS_FAILED=
refused=$(grep -l "refusing the remote mouse" "$LOGS"/*client.log || true)
if [ -n "$refused" ]; then
  echo "FAILED: a client says the PC refuses the remote mouse and keyboard:"
  for f in $refused; do echo "  $(basename "$f")"; done
  CHECKS_FAILED+=" refused-input"
else
  echo "no client said the PC refuses the remote mouse and keyboard ($(ls "$LOGS"/*client.log | wc -l) client logs)"
fi

# Only the mic cases' clients offer the microphone: no other host has
# anything to say about it.
mic_said=$(grep -lE "(^|[^a-z])mic: " "$LOGS"/*.host.log | grep -v "/mic-[a-z]*\.host\.log$" || true)
if [ -n "$mic_said" ]; then
  echo "FAILED: a host with no microphone offered says something about it:"
  for f in $mic_said; do echo "  $(basename "$f")"; done
  CHECKS_FAILED+=" mic-unoffered"
else
  echo "no host spoke of a microphone no client offered ($(ls "$LOGS"/*.host.log | wc -l) host logs)"
fi

# No copied content in any file but the copies themselves: the marker that
# starts each text, and a slice of each image, as text, hex or a decimal
# list, is in no log, no record of what was received, nothing. Hex is
# matched in either case. Only file names are ever printed, never a pattern.
# The cases make at least 9 images (11 with the loss case's forwarder).
clip_args=()
clip_empty=0
for p in "${CLIP_PATTERNS[@]}"; do
  [ -n "$p" ] || clip_empty=$((clip_empty + 1))
  clip_args+=(-e "$p")
done
leaked=$(grep -rliF --exclude=text --exclude=image.png "${clip_args[@]}" -- "$LOGS" || true)
scanned=$(find "$LOGS" -type f ! -name text ! -name image.png | wc -l)
if [ -n "$leaked" ]; then
  echo "FAILED: copied content found outside the copies:"
  for f in $leaked; do echo "  ${f#"$LOGS"/}"; done
  CHECKS_FAILED+=" clipboard-content"
elif [ "$clip_empty" != 0 ] || [ "${#CLIP_PATTERNS[@]}" != $((2 + 2 * CLIP_IMAGES)) ] || [ "$CLIP_IMAGES" -lt 9 ] \
  || ! grep -qF -- "$CLIP_MARK" "$LOGS/clip-direct-client/text"; then
  echo "FAILED: the search patterns are missing or empty, or the copies do not carry the marker, so the search proves nothing"
  CHECKS_FAILED+=" clipboard-content"
else
  echo "no copied content outside the copies: $scanned files scanned ($(ls "$LOGS"/*.log | wc -l) logs), $((2 + 2 * CLIP_IMAGES)) patterns ($CLIP_IMAGES images)"
fi

FAILED=
if [ -n "$RELAY_FAILED" ]; then echo "FAILED relay, clipboard or mic cases:$RELAY_FAILED"; FAILED=1; fi
if [ -n "$CHECKS_FAILED" ]; then echo "FAILED checks:$CHECKS_FAILED"; FAILED=1; fi
[ -z "$FAILED" ] || exit 1
echo "ALL E2E TESTS PASSED"
