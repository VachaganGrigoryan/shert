#!/bin/sh
set -eu

if [ "$#" -ne 2 ]; then
    echo "usage: sh $0 SHERT SHERT_FRONTEND" >&2
    exit 2
fi
if [ "$(uname -sm)" != "Darwin arm64" ] || [ "$(id -u)" -eq 0 ]; then
    echo "M5 Compose smoke requires native Apple Silicon macOS as a regular user" >&2
    exit 1
fi

port=${SHERT_M5_COMPOSE_PORT:-41463}
case "$port" in
    ''|*[!0-9]*) echo "SHERT_M5_COMPOSE_PORT must be a port number" >&2; exit 2 ;;
esac
if ! [ "$port" -ge 1 ] || ! [ "$port" -le 65535 ]; then
    echo "SHERT_M5_COMPOSE_PORT must be between 1 and 65535" >&2
    exit 2
fi
source_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
work=$(mktemp -d /private/tmp/shert-m5-compose.XXXXXXXX)
export SHERT_EXPERIMENTAL_DARWIN=1
umask 077

shert() {
    "$work/bin/shert" --root "$work/store" "$@"
}

compose() {
    shert compose -f "$work/compose.yaml" "$@"
}

cleanup() {
    status=$?
    trap - EXIT
    if [ -x "$work/bin/shert" ] && [ -d "$work/store" ]; then
        compose down -v >/dev/null 2>&1 || status=1
    fi
    if [ "$status" -eq 0 ]; then
        rm -rf -- "$work"
    else
        echo "M5 Compose smoke failed, evidence retained in $work" >&2
    fi
    exit "$status"
}

relay_response() {
    attempt=0
    while :; do
        if curl --noproxy '*' -fsS --max-time 1 "http://127.0.0.1:$port/" \
            >"$work/http" 2>"$work/curl.stderr"; then
            grep -Fx 'hello from Shert' "$work/http"
            return
        fi
        attempt=$((attempt + 1))
        [ "$attempt" -lt 25 ]
        sleep 0.1
    done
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

cat >"$work/volume.c" <<'FIXTURE'
#include <stdio.h>

int hello_main(int argc, char **argv);

int main(int argc, char **argv)
{
    FILE *marker = fopen("data/starts", "a");
    if (marker == NULL || fputs("start\n", marker) == EOF || fclose(marker) == EOF) {
        perror("append volume marker");
        return 125;
    }
    return hello_main(argc, argv);
}
FIXTURE
clang -std=c11 -Wall -Wextra -Werror -arch arm64 -Dmain=hello_main -c \
    -o "$work/hello.o" "$source_dir/hello.c"
clang -std=c11 -Wall -Wextra -Werror -arch arm64 -o "$work/context/service" \
    "$work/volume.c" "$work/hello.o"
cat >"$work/context/Shertfile" <<'RECIPE'
FROM scratch
COPY service /bin/service
WORKDIR /
CMD ["/bin/service", "serve"]
RECIPE
cat >"$work/compose.yaml" <<YAML
name: m5compose
services:
  web:
    build: ./context
    network_mode: none
    ports: ["127.0.0.1:$port:8080"]
    volumes: ["state:/data"]
volumes:
  state:
YAML

data="$work/store/volumes/m5compose_state/data"
compose up --build -d
relay_response
compose logs web >"$work/logs.stdout" 2>"$work/logs.stderr"
grep -Fx 'web-1 | hello from Darwin arm64' "$work/logs.stdout"
grep -Fx 'web-1 | hello stderr' "$work/logs.stderr"
compose down
[ "$(cat "$data/starts")" = start ]
if nc -z 127.0.0.1 "$port"; then
    echo "loopback listener remained open after compose down" >&2
    exit 1
fi

compose up -d
relay_response
[ "$(grep -Fxc start "$data/starts")" -eq 2 ]
compose down -v
[ ! -e "$data" ]
[ "$(shert ps -a)" = '[]' ]
echo "PASS Darwin Compose build, loopback relay, logs, retained volume, and cleanup"
