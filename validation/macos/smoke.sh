#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
    echo "usage: sh $0 SHERT SHERT_FRONTEND" >&2
    exit 2
fi
if [ "$(uname -sm)" != "Darwin arm64" ] || [ "$(id -u)" -eq 0 ]; then
    echo "M5 smoke requires native Apple Silicon macOS as a regular user" >&2
    exit 1
fi

source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
work=$(mktemp -d /private/tmp/shert-m5.XXXXXXXX)
export SHERT_EXPERIMENTAL_DARWIN=1
umask 077
store=$work/build-store
tcp_control=
crash_supervisor=
control_waiter=

shert() {
    "$work/bin/shert" --root "$store" "$@"
}

cleanup() {
    status=$?
    trap - EXIT
    if [ -n "$tcp_control" ]; then
        exec 9>&-
        wait "$tcp_control" || :
    fi
    if [ -n "$crash_supervisor" ]; then
        wait "$crash_supervisor" || :
    fi
    if [ -n "$control_waiter" ]; then
        kill "$control_waiter" 2>/dev/null || :
        wait "$control_waiter" || :
    fi
    if [ -x "$work/bin/shert" ] && [ -d "$store" ]; then
        for name in m5-live-a m5-live-b m5-crash; do
            shert stop "$name" >/dev/null 2>&1 || :
            shert rm "$name" >/dev/null 2>&1 || :
        done
    fi
    if [ "$status" -eq 0 ]; then
        rm -rf -- "$work"
    else
        echo "M5 smoke failed, evidence retained in $work" >&2
    fi
    exit "$status"
}

trap cleanup EXIT
trap 'exit 1' HUP INT TERM
mkdir "$work/bin" "$work/context"
cp "$1" "$work/bin/shert"
cp "$2" "$work/bin/shert-frontend"
shasum -a 256 "$work/bin/shert" "$work/bin/shert-frontend"
sw_vers
uname -smr
shert doctor
clang -std=c11 -Wall -Wextra -Werror -arch arm64 \
    -o "$work/context/hello" "$source_dir/hello.c"
cat > "$work/context/Shertfile" <<'RECIPE'
FROM scratch
COPY hello /bin/hello
WORKDIR /
RUN ["/bin/hello", "say"]
RUN ["/bin/hello", "say"]
CMD ["/bin/hello", "say"]
RECIPE

shert build --platform darwin/arm64 --network none --no-cache \
    -t hello-darwin "$work/context"
shert save -o "$work/hello-darwin.tar" hello-darwin
# Make the container control pathname exceed Darwin's sockaddr_un limit.
store=$work/long-store-path-for-the-macos-container-control-socket-check
shert load -i "$work/hello-darwin.tar"
echo "PASS native build, save, and load into a separate store"

shert run --rm hello-darwin >"$work/stdout" 2>"$work/stderr"
grep -Fx 'hello from Darwin arm64' "$work/stdout"
grep -Fx 'hello stderr' "$work/stderr"
status=0
shert run --rm hello-darwin /bin/hello say 29 \
    >"$work/status.stdout" 2>"$work/status.stderr" || status=$?
[ "$status" -eq 29 ]
[ "$(shert ps -a)" = '[]' ]
echo "PASS attached stdout, stderr, exit 29, and automatic removal"

printf '%s\n' 'host-only sentinel' >"$work/sentinel"
shert run --rm hello-darwin /bin/hello deny-file "$work/sentinel"
shert run --rm hello-darwin /bin/hello deny-fd 8 8<"$work/sentinel"
"$work/context/hello" launch-high-fd "$work/sentinel" \
    "$work/bin/shert" --root "$store" run --rm hello-darwin /bin/hello deny-fd 256
status=0
/usr/bin/sandbox-exec -p '(version 1) (allow default) (deny process-exec (literal "/usr/bin/sandbox-exec"))' \
    "$work/bin/shert" --root "$store" run --rm hello-darwin \
    >"$work/refused.stdout" 2>"$work/refused.stderr" || status=$?
[ "$status" -eq 125 ]
grep -F 'start sandbox launcher' "$work/refused.stderr" >/dev/null
[ ! -s "$work/refused.stdout" ]
[ "$(shert ps -a)" = '[]' ]
echo "PASS host file and inherited descriptor denial (also above soft limit), failed launcher ran no payload"

mkfifo "$work/close-listener"
"$work/context/hello" listen-control <"$work/close-listener" >"$work/port" &
tcp_control=$!
exec 9>"$work/close-listener"
attempt=0
while [ ! -s "$work/port" ]; do
    attempt=$((attempt + 1))
    [ "$attempt" -lt 40 ]
    sleep 0.1
done
port=$(cat "$work/port")
"$work/context/hello" connect-control "$port"
shert run --rm hello-darwin /bin/hello deny-tcp "$port"
exec 9>&-
wait "$tcp_control"
tcp_control=
echo "PASS native workload direct TCP denied to a positively tested listener"

first=$(shert run -d --name m5-live-a hello-darwin /bin/hello wait)
second=$(shert run -d --name m5-live-b hello-darwin /bin/hello wait)
[ -n "$first" ] && [ -n "$second" ] && [ "$first" != "$second" ]
shert ps -a >"$work/running.json"
grep -F "$first" "$work/running.json" >/dev/null
grep -F "$second" "$work/running.json" >/dev/null
shert inspect m5-live-a >"$work/first.json"
grep -F '"state": "running"' "$work/first.json" >/dev/null
state=$(shert exec m5-live-a /bin/hello state)
[ "$(cat "$state")" = 'owned state' ]
shert exec m5-live-b /bin/hello deny-file "$state"
echo "PASS first container can write its own state and the second cannot read it"

attempt=0
while :; do
    shert logs m5-live-a >"$work/logs" 2>&1
    if grep -Fx 'hello from Darwin arm64' "$work/logs" >/dev/null &&
        grep -Fx 'hello stderr' "$work/logs" >/dev/null; then
        break
    fi
    attempt=$((attempt + 1))
    [ "$attempt" -lt 40 ]
    sleep 0.1
done

status=0
shert exec m5-live-a /bin/hello fork \
    >"$work/exec.stdout" 2>"$work/exec.stderr" || status=$?
[ "$status" -eq 37 ]
grep -Fx 'hello from Darwin arm64' "$work/exec.stdout"
grep -Fx 'hello stderr' "$work/exec.stderr"
"$work/bin/shert" --root "$store" wait m5-live-a >"$work/live.exit" &
control_waiter=$!
sleep 0.2
kill -0 "$control_waiter"
shert stop m5-live-a
wait "$control_waiter"
control_waiter=
[ "$(cat "$work/live.exit")" -eq 143 ]
[ "$(shert wait m5-live-a)" -eq 143 ]
shert rm m5-live-a
shert inspect m5-live-b >"$work/second.json"
grep -F '"state": "running"' "$work/second.json" >/dev/null
shert stop m5-live-b
[ "$(shert wait m5-live-b)" -eq 143 ]
shert rm m5-live-b
[ "$(shert ps -a)" = '[]' ]
echo "PASS detached inspect, logs, fork/exec exit 37, live wait on a long store path, stop/wait 143, and group isolation"

status=0
(
    trap '' CHLD
    exec "$work/bin/shert" --root "$store" run --rm hello-darwin /bin/hello say 29
) >"$work/ignore-chld.stdout" 2>"$work/ignore-chld.stderr" || status=$?
[ "$status" -eq 29 ]
echo "PASS ignored SIGCHLD does not compromise guardian ownership or exit status"

"$work/bin/shert" --root "$store" run --name m5-crash hello-darwin /bin/hello wait \
    >"$work/crash.stdout" 2>"$work/crash.stderr" &
crash_supervisor=$!
attempt=0
until shert inspect m5-crash 2>/dev/null | grep -F '"state": "running"' >/dev/null; do
    attempt=$((attempt + 1))
    [ "$attempt" -lt 50 ]
    sleep 0.1
done
kill -KILL "$crash_supervisor"
wait "$crash_supervisor" 2>/dev/null || :
crash_supervisor=
attempt=0
until shert inspect m5-crash 2>/dev/null | grep -F '"state": "interrupted"' >/dev/null; do
    attempt=$((attempt + 1))
    [ "$attempt" -lt 65 ]
    sleep 0.1
done
shert rm m5-crash
[ "$(shert ps -a)" = '[]' ]
echo "PASS real guardian recovered after supervisor SIGKILL"
