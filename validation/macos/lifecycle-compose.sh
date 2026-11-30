#!/bin/sh
set -eu

if [ "$#" -ne 2 ] || [ "$(uname -sm)" != 'Darwin arm64' ] || [ "$(id -u)" -eq 0 ]; then
    echo 'Usage on Apple Silicon macOS as a regular user: sh lifecycle-compose.sh SHERT SHERT_FRONTEND' >&2
    exit 2
fi

source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
work=$(mktemp -d /private/tmp/shert-m53.XXXXXXXX)
store=$work/long-private-store-path-for-macos-control-socket-verification
bin=$work/bin/shert
evidence=$work/evidence
data=$store/volumes/m53_state/data
export SHERT_EXPERIMENTAL_DARWIN=1
umask 077
job=
supervisor=
locker=
pending=
phase=setup

shert() {
    "$bin" --root "$store" "$@"
}

project() {
    shert compose -p m53 "$@"
}

cleanup() {
    result=$?
    trap - EXIT HUP INT TERM
    for pid in $job $supervisor $locker; do
        kill -TERM "$pid" 2>/dev/null || :
        retries=20
        while kill -0 "$pid" 2>/dev/null && [ "$retries" -gt 0 ]; do
            retries=$((retries - 1))
            sleep 0.1
        done
        if [ "$retries" -eq 0 ]; then
            kill -KILL "$pid" 2>/dev/null || :
        fi
        wait "$pid" 2>/dev/null || :
    done
    if [ -n "$pending" ]; then
        rm -f -- "$pending"
    fi
    if [ -x "$bin" ] && [ -d "$store" ]; then
        for name in m53-signal m53-attach m53-crash m53-peer; do
            shert stop "$name" >>"$evidence/cleanup.log" 2>&1 || :
            shert rm "$name" >>"$evidence/cleanup.log" 2>&1 || :
        done
        for name in m53 m53-fail m53-timeout m53-foreground-crash; do
            shert compose -p "$name" down -v >>"$evidence/cleanup.log" 2>&1 || :
        done
    fi
    printf 'At phase %s, M5.3 gate exited %s\n' "$phase" "$result" >"$evidence/result"
    if [ -n "${SHERT_M53_EVIDENCE:-}" ]; then
        mkdir -p -- "$SHERT_M53_EVIDENCE" &&
            cp -R -- "$evidence/." "$SHERT_M53_EVIDENCE/" || result=1
    fi
    if [ "$result" -eq 0 ]; then
        rm -rf -- "$work"
    else
        printf 'M5.3 gate stopped during %s. Evidence retained in %s\n' "$phase" "$work" >&2
    fi
    exit "$result"
}

fail() {
    printf 'M5.3 gate %s failed: %s\n' "$phase" "$*" >&2
    exit 1
}

poll_until() {
    attempts=$1
    shift
    while ! "$@"; do
        attempts=$((attempts - 1))
        [ "$attempts" -gt 0 ] || fail "timed out waiting for $*"
        sleep 0.1
    done
}

launch() {
    job_trace=$1
    shift
    "$bin" --root "$store" "$@" >"$evidence/$job_trace.stdout" 2>"$evidence/$job_trace.stderr" &
    job=$!
}

job_exited() {
    ! kill -0 "$job" 2>/dev/null
}

await() {
    wanted=$1
    poll_until 180 job_exited
    actual=0
    wait "$job" || actual=$?
    job=
    printf '%s exit=%d\n' "$job_trace" "$actual" >>"$evidence/exits"
    [ "$actual" -eq "$wanted" ] || fail "expected exit $wanted, got $actual"
}

await_aborted_exec() {
    poll_until 130 job_exited
    actual=0
    wait "$job" || actual=$?
    job=
    printf '%s exit=%d\n' "$job_trace" "$actual" >>"$evidence/exits"
    [ "$actual" -ne 0 ] || fail "$job_trace succeeded after the selected run ended"
}

assert_status() {
    wanted=$1
    trace=$2
    shift 2
    actual=0
    "$@" >"$evidence/$trace.stdout" 2>"$evidence/$trace.stderr" || actual=$?
    printf '%s exit=%d\n' "$trace" "$actual" >>"$evidence/exits"
    [ "$actual" -eq "$wanted" ] || fail "$trace expected exit $wanted, got $actual"
}

service_state() {
    trace=$1
    name=$2
    service=$3
    state=$4
    health=$5
    shert compose -p "$name" ps -a "$service" >"$evidence/$trace" 2>"$evidence/$trace.stderr" &&
        awk -v service="$service" -v state="$state" -v health="$health" \
            '$2 == service && $3 == state && $4 == health { found = 1 } END { exit !found }' \
            "$evidence/$trace"
}

inspect_state() {
    shert inspect "$1" >"$evidence/$1.inspect" 2>"$evidence/$1.inspect.stderr" &&
        grep -Fq "\"state\": \"$2\"" "$evidence/$1.inspect"
}

two_starts() {
    shert logs "$1" >"$evidence/restart-logs.stdout" 2>"$evidence/restart-logs.stderr" &&
        [ "$(grep -Fxc 'signal-ready' "$evidence/restart-logs.stdout")" -eq 2 ]
}

container_id() {
    shert inspect "$1" | awk -F '"' '/"id"/ { print $4 }'
}

relay() {
    curl --noproxy '*' -fsS --max-time 1 "http://127.0.0.1:$port/" >"$evidence/http" 2>"$evidence/http.stderr" &&
        grep -Fxq 'm53-ready!' "$evidence/http"
}

gone() {
    read -r parent child <"$1" || return 1
    case "$parent $child" in
        *[!0-9\ ]*|' '*|*' '|0\ *|1\ *|*\ 0|*\ 1) fail 'invalid fixture pid record' ;;
    esac
    ! kill -0 "$parent" 2>/dev/null && ! kill -0 "$child" 2>/dev/null
}

mkdir "$work/bin" "$work/context" "$evidence"
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
cp -- "$1" "$bin"
cp -- "$2" "$work/bin/shert-frontend"
shasum -a 256 "$bin" "$work/bin/shert-frontend"
sw_vers
uname -smr
clang -std=c11 -Wall -Wextra -Werror -arch arm64 \
    -o "$work/context/fixture" "$source_dir/lifecycle-compose.c"
fixture=$work/context/fixture
port=$("$fixture" port 0)
cat >"$work/context/Shertfile" <<'RECIPE'
FROM scratch
COPY fixture /bin/fixture
WORKDIR /
HEALTHCHECK --interval=100ms --timeout=1s --start-period=10s --start-interval=100ms --retries=1 CMD ["/bin/fixture", "ready"]
CMD ["/bin/fixture", "signal"]
RECIPE

phase=read-only-ps
assert_status 125 missing-store shert compose -p m53 ps
[ ! -e "$store" ] || fail 'compose ps initialized a store'

phase='image and healthy startup'
shert build --platform darwin/arm64 --network none -t m53-image "$work/context" >"$evidence/build.log" 2>&1
cat >"$work/context/Shertfile.no-health" <<'RECIPE'
FROM m53-image
HEALTHCHECK NONE
RECIPE
shert build --platform darwin/arm64 --network none -f "$work/context/Shertfile.no-health" \
    -t m53-runtime "$work/context" >"$evidence/build-no-health.log" 2>&1
cat >"$work/compose.yaml" <<YAML
services:
  dependency:
    image: m53-image
    command: ["/bin/fixture", "dependency"]
    network_mode: none
    volumes: ["state:/data"]
  web:
    image: m53-image
    command: ["/bin/fixture", "serve"]
    network_mode: none
    healthcheck: {disable: true}
    depends_on:
      dependency: {condition: service_healthy}
    ports: ["127.0.0.1:$port:8080"]
    volumes: ["state:/data"]
volumes:
  state:
YAML

launch foreground compose -p m53 -f "$work/compose.yaml" up
poll_until 50 service_state dependency-before m53 dependency running starting
service_state web-before m53 web created - || fail 'web started before dependency was healthy'
poll_until 20 grep -Fxq 'dependency-1 | dependency-started' "$evidence/foreground.stdout"
[ ! -e "$data/ready" ] || fail 'readiness marker exists before release'
touch "$data/ready"
poll_until 50 service_state dependency-ready m53 dependency running healthy
poll_until 50 service_state web-ready m53 web running -
poll_until 25 relay
dependency_id=$(container_id m53-dependency-1)
web_id=$(container_id m53-web-1)
[ -n "$dependency_id" ] && [ -n "$web_id" ] && [ "$dependency_id" != "$web_id" ] ||
    fail 'expected distinct saved containers'

phase='Compose exec and ownership'
assert_status 37 exec project exec -T web /bin/fixture exec --literal 'two words' <<'INPUT'
exec-pipe
INPUT
printf '%s\n' 'args=--literal|two words' 'input=exec-pipe' >"$evidence/exec.expected"
cmp "$evidence/exec.expected" "$evidence/exec.stdout"
grep -Fx 'input-eof' "$evidence/exec.stderr"
assert_status 37 exec-no-input project exec -T --interactive=false web /bin/fixture exec --literal 'two words' <<'INPUT'
must-not-be-forwarded
INPUT
grep -Fx 'args=--literal|two words' "$evidence/exec-no-input.stdout"
if grep -q '^input=' "$evidence/exec-no-input.stdout"; then
    fail 'exec forwarded stdin despite --interactive=false'
fi
assert_status 125 other-project shert compose -p outsider exec -T web /bin/fixture signal

phase='foreground interrupt and prepared restart'
kill -INT "$job"
await 0
grep -Fx 'web-1 | web-started' "$evidence/foreground.stdout"
grep -Fx 'web-1 | web-stopped' "$evidence/foreground.stdout"
grep -Fx 'dependency-1 | dependency-stopped' "$evidence/foreground.stdout"
grep -Fx 'web-1 | web-stderr' "$evidence/foreground.stderr"
printf '%s\n' dependency-started web-started web-stopped dependency-stopped >"$evidence/order.expected"
cmp "$evidence/order.expected" "$data/order"
service_state dependency-stopped m53 dependency exited -
service_state web-stopped m53 web exited -
"$fixture" port "$port"
mv "$work/compose.yaml" "$work/source-not-present.yaml"
rm "$data/ready"
launch prepared-start compose -p m53 start
poll_until 50 service_state prepared-starting m53 dependency running starting
service_state prepared-web-before m53 web exited -
touch "$data/ready"
await 0
poll_until 25 relay
[ "$(container_id m53-dependency-1)" = "$dependency_id" ]
[ "$(container_id m53-web-1)" = "$web_id" ]
launch logs-observer compose -p m53 logs -f web
poll_until 25 grep -Fxq 'web-1 | web-started' "$evidence/logs-observer.stdout"
kill -INT "$job"
await 0
service_state web-after-observer m53 web running -
project stop
cat "$evidence/order.expected" "$evidence/order.expected" >"$evidence/two-orders.expected"
cmp "$evidence/two-orders.expected" "$data/order"
cp "$data/order" "$evidence/order"
project down -v
[ ! -e "$data" ] || fail 'compose down -v retained the fixture volume'

phase='foreground interrupt while waiting for health'
launch starting-interrupt compose -p m53 -f "$work/source-not-present.yaml" up
poll_until 50 service_state interrupt-dependency-before m53 dependency running starting
service_state interrupt-web-before m53 web created -
kill -INT "$job"
await 0
service_state interrupt-dependency-after m53 dependency exited -
service_state interrupt-web-after m53 web created -
printf '%s\n' dependency-started dependency-stopped >"$evidence/interrupt-order.expected"
cmp "$evidence/interrupt-order.expected" "$data/order"
project down -v

phase='generation-scoped foreground stop'
launch replacing-dependency compose -p m53 -f "$work/source-not-present.yaml" up
poll_until 50 service_state replacement-dependency-before m53 dependency running starting
touch "$data/ready"
poll_until 50 service_state replacement-web-before m53 web running -
poll_until 20 grep -Fxq 'web-1 | web-started' "$evidence/replacing-dependency.stdout"
replacement_id=$(container_id m53-dependency-1)
shert restart "$replacement_id"
poll_until 50 service_state replacement-dependency-healthy m53 dependency running healthy
kill -INT "$job"
await 0
service_state replacement-web-stopped m53 web exited -
service_state replacement-dependency-still-running m53 dependency running healthy
project down -v

phase='health override, rollback, and validation'
sed '/^  web:/i\
    healthcheck:\
      test: ["CMD", "/bin/fixture", "unhealthy"]\
      interval: 100ms\
      start_period: 0s\
      retries: 1
' "$work/source-not-present.yaml" >"$work/fail.yaml"
assert_status 125 unhealthy-up shert compose -p m53-fail -f "$work/fail.yaml" up -d
grep -F 'unhealthy' "$evidence/unhealthy-up.stderr"
service_state unhealthy-dep-after-up m53-fail dependency exited -
service_state unhealthy-web-after-up m53-fail web created -
assert_status 125 unhealthy-start shert compose -p m53-fail start
grep -F 'unhealthy' "$evidence/unhealthy-start.stderr"
service_state unhealthy-dep-after-start m53-fail dependency exited -
shert start m53-fail-dependency-1
poll_until 45 service_state unhealthy-live m53-fail dependency running unhealthy
assert_status 125 unhealthy-reused shert compose -p m53-fail start
service_state unhealthy-reused-live m53-fail dependency running unhealthy
shert compose -p m53-fail down -v
sed 's/test: \["CMD", "\/bin\/fixture", "unhealthy"\]/test: ["CMD-SHELL", "exit 1"]/' \
    "$work/fail.yaml" >"$work/shell.yaml"
assert_status 125 shell-probe shert compose -p m53-fail -f "$work/shell.yaml" up -d
grep -F 'exec-form CMD' "$evidence/shell-probe.stderr"
assert_status 0 shell-ps shert compose -p m53-fail ps -a
if grep -Fq m53-fail-dependency-1 "$evidence/shell-ps.stdout"; then
    fail 'invalid shell health check prepared a container'
fi

phase='timed out health descendants'
cat >"$work/timeout.yaml" <<'YAML'
services:
  dependency:
    image: m53-image
    network_mode: none
    volumes: ["state:/data"]
    healthcheck:
      test: ["CMD", "/bin/fixture", "wait-group", "data/health.pids"]
      interval: 1s
      timeout: 200ms
      start_period: 0s
      retries: 1
volumes:
  state:
YAML
timeout_data=$store/volumes/m53-timeout_state/data
shert compose -p m53-timeout -f "$work/timeout.yaml" up -d
poll_until 65 service_state timeout-unhealthy m53-timeout dependency running unhealthy
[ -s "$timeout_data/health.pids" ] || fail 'timed-out probe did not reach its fork barrier'
cp "$timeout_data/health.pids" "$evidence/health.pids"
poll_until 30 gone "$evidence/health.pids"
shert compose -p m53-timeout down -v

phase='attach input, signal, and restart'
attach_id=$(shert run -di --name m53-attach m53-runtime /bin/fixture attach)
assert_status 37 attach-input shert attach "$attach_id" <<'INPUT'
attach-pipe
INPUT
grep -Fx 'input=attach-pipe' "$evidence/attach-input.stdout"
grep -Fx 'input-eof' "$evidence/attach-input.stderr"
shert rm "$attach_id"

peer_id=$(shert run -d --name m53-peer m53-runtime /bin/fixture signal)
shert volume create restart-state
signal_id=$(shert run -d --name m53-signal -v restart-state:/data m53-runtime /bin/fixture signal)
launch attach-interrupt attach "$signal_id"
poll_until 25 grep -Fxq 'signal-ready' "$evidence/attach-interrupt.stdout"
for signal in USR1 USR2 INT HUP; do
    shert kill --signal "$signal" "$signal_id"
    poll_until 25 grep -Fxq "received $signal" "$evidence/attach-interrupt.stdout"
done
assert_status 125 unsupported-signal shert kill --signal STOP "$signal_id"
kill -INT "$job"
await 130
inspect_state m53-signal running
launch attach-old attach "$signal_id"
poll_until 25 grep -Fxq 'signal-ready' "$evidence/attach-old.stdout"
shert restart "$signal_id"
await 37
[ "$(container_id m53-signal)" = "$signal_id" ]
inspect_state m53-signal running
poll_until 25 two_starts "$signal_id"
[ "$(grep -Fxc 'signal-ready' "$evidence/attach-old.stdout")" -eq 1 ]
launch retired-exec exec "$signal_id" /bin/fixture wait-group data/restart.pids
restart_pids=$store/volumes/restart-state/data/restart.pids
poll_until 40 test -s "$restart_pids"
cp "$restart_pids" "$evidence/restart.pids"
shert restart "$signal_id"
await_aborted_exec
poll_until 30 gone "$evidence/restart.pids"
inspect_state m53-signal running

phase='bounded stop with a held action lock'
"$fixture" hold-lock "$store/instances/$peer_id/action.lock" >"$evidence/held-lock.stdout" 2>"$evidence/held-lock.stderr" &
locker=$!
poll_until 25 grep -Fxq 'action lock held' "$evidence/held-lock.stdout"
started=$("$fixture" clock)
actual=0
shert stop "$peer_id" >"$evidence/held-stop.stdout" 2>"$evidence/held-stop.stderr" || actual=$?
elapsed=$(($("$fixture" clock) - started))
printf 'held-stop exit=%d\n' "$actual" >>"$evidence/exits"
printf 'stop under lock contention elapsed_ms=%d\n' "$elapsed" | tee "$evidence/held-lock-timing"
[ "$actual" -eq 125 ] || fail "stop under lock contention returned $actual instead of 125"
[ "$elapsed" -ge 14000 ] && [ "$elapsed" -le 18000 ] || fail 'stop exceeded its cleanup budget'
grep -F 'cleanup pending' "$evidence/held-stop.stderr"
kill -0 "$locker"
kill -TERM "$locker"
wait "$locker" 2>/dev/null || :
locker=
inspect_state m53-peer running
inspect_state m53-signal running
shert kill "$signal_id"
[ "$(shert wait "$signal_id")" = 137 ]
inspect_state m53-peer running

phase='cleanup-pending refusal'
mkdir -p "$store/instances/$signal_id/darwin-guardians"
pending=$store/instances/$signal_id/darwin-guardians/m53-fixture
printf '%s\n' 'synthetic cleanup-pending marker' >"$pending"
assert_status 125 pending-restart shert restart "$signal_id"
grep -F 'cleanup pending' "$evidence/pending-restart.stderr"
assert_status 125 pending-remove shert rm "$signal_id"
grep -F 'cleanup pending' "$evidence/pending-remove.stderr"
rm "$pending"
pending=
shert rm "$signal_id"
shert volume rm restart-state

phase='exec cleanup after its supervisor dies'
shert volume create crash-state
"$bin" --root "$store" run --name m53-crash -v crash-state:/data m53-runtime /bin/fixture signal \
    >"$evidence/crash.stdout" 2>"$evidence/crash.stderr" &
supervisor=$!
poll_until 45 grep -Fxq 'signal-ready' "$evidence/crash.stdout"
launch crash-exec exec m53-crash /bin/fixture wait-group data/exec.pids
exec_pids=$store/volumes/crash-state/data/exec.pids
poll_until 40 test -s "$exec_pids"
cp "$exec_pids" "$evidence/exec.pids"
kill -KILL "$supervisor"
wait "$supervisor" 2>/dev/null || :
supervisor=
await_aborted_exec
poll_until 30 gone "$evidence/exec.pids"
poll_until 90 inspect_state m53-crash interrupted
shert rm m53-crash
shert volume rm crash-state

phase='foreground output ends when its supervisor dies'
cat >"$work/crash-compose.yaml" <<'YAML'
services:
  app:
    image: m53-runtime
    command: ["/bin/fixture", "signal"]
    network_mode: none
YAML
launch foreground-crash compose -p m53-foreground-crash -f "$work/crash-compose.yaml" up
poll_until 50 grep -Fxq 'app-1 | signal-ready' "$evidence/foreground-crash.stdout"
crash_id=$(container_id m53-foreground-crash-app-1)
crash_supervisor=$(ps -axo pid=,args= | awk -v id="$crash_id" -v store="$store" \
    '$NF == id && $(NF-1) == "__supervise" && index($0, store) { print $1 }')
case "$crash_supervisor" in ''|*[!0-9]*|0|1) fail 'missing unique foreground supervisor' ;; esac
kill -KILL "$crash_supervisor"
await 0
poll_until 90 inspect_state m53-foreground-crash-app-1 interrupted
shert compose -p m53-foreground-crash down -v

phase='final cleanup'
inspect_state m53-peer running
shert kill --signal TERM "$peer_id"
[ "$(shert wait "$peer_id")" = 37 ]
shert rm "$peer_id"
[ "$(shert ps -a)" = '[]' ]
echo 'PASS M5.3 generation-bound lifecycle, saved Compose, health ordering, and cleanup'
