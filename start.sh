#!/usr/bin/env bash
set -Eeuo pipefail
umask 077
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
cd "$root"
home=${CONNECT_HOME:-"$root/var"}
export CONNECT_CONFIG=${CONNECT_CONFIG:-"$home/config"}
export CONNECT_DATA=${CONNECT_DATA:-"$home/data"}
export RUNTIME_DIRECTORY=${RUNTIME_DIRECTORY:-"$home/run"}
bin="$root/bin/connect-node"
pidfile="$RUNTIME_DIRECTORY/node.pid"
log="$home/node.log"
die() { printf 'Connect: %s\n' "$*" >&2; exit 1; }
usage() {
    echo 'bash start.sh [start|run|init|restart] [public IPv4]'
    echo 'bash start.sh stop|status|check|export|notify|reload|logs|build|test'
    echo 'bash start.sh policy [allow_join|relay|reports|rendezvous on|off]'
    echo 'bash start.sh devices | diagnose <device1> <device2>  (enable diagnostics and restart first)'
}
cmd=${1:-start}
if (( $# )); then shift; fi
case "$cmd" in
    help|-h|--help) usage; exit 0 ;;
    start|run|init|restart) (( $# <= 1 )) || die 'expected at most one public IPv4' ;;
    policy) (( $# == 0 || $# == 2 )) || die 'policy accepts 0 or 2 arguments' ;;
    devices|diagnose) ;; # The binary validates both argument count and device numbers.
    stop|status|check|export|notify|reload|logs|build|test) (( $# == 0 )) || die 'unexpected argument' ;;
    *) usage >&2; exit 2 ;;
esac
[[ $(uname -s) == Linux ]] || die 'Linux is required'
# Read-only management does not build, initialize, lock, or start a node.
if [[ $cmd == devices || $cmd == diagnose ]]; then
    if [[ ! -x $bin ]]; then
        printf '%s\n' '{"error":"missing_binary","hint":"Build the node with bash start.sh build first."}'
        exit 3
    fi
    exec "$bin" "$cmd" "$@"
fi
if [[ $cmd == logs ]]; then exec tail -n 100 -F -- "$log"; fi
mkdir -p -- "$home" "$RUNTIME_DIRECTORY"
[[ ! -L $RUNTIME_DIRECTORY && -O $RUNTIME_DIRECTORY && $(stat -c %a -- "$RUNTIME_DIRECTORY") == 700 ]] || die 'runtime directory must be owned by you and mode 700'
exec 9>"$RUNTIME_DIRECTORY/control.lock"
flock -w 15 9 || die 'another management command is running'

build() {
    command -v cargo >/dev/null || die 'install stable Rust with Cargo or supply bin/connect-node'
    export CARGO_TARGET_DIR="$root/target"
    local flags=()
    if [[ -f Cargo.lock ]]; then flags+=(--locked); fi
    cargo build --release -p connect-node "${flags[@]}"
    mkdir -p bin
    install -m 755 target/release/connect-node "$bin.new"
    mv -f -- "$bin.new" "$bin"
}
ready() { if [[ ! -x $bin ]]; then build; fi; }
init() { ready; "$bin" init "$@"; "$bin" check; }
running() {
    local exe stamp
    [[ -f $pidfile ]] && read -r pid stamp <"$pidfile" || return 1
    [[ $pid =~ ^[1-9][0-9]*$ && $stamp =~ ^[0-9]+$ && -e /proc/$pid/exe ]] || return 1
    exe=$(readlink -- "/proc/$pid/exe") || return 1
    [[ $exe == "$bin" || $exe == "$bin (deleted)" ]] || return 1
    [[ $(awk '{print $22}' "/proc/$pid/stat") == "$stamp" ]]
}
status() {
    running || { echo 'stopped'; return 3; }
    echo "running PID $pid"
    "$bin" health
}
stop() {
    if ! running; then echo 'stopped'; return 0; fi
    kill -TERM "$pid"
    for ((n=0; n<150; n++)); do
        if ! running; then rm -f -- "$pidfile"; echo 'stopped'; return 0; fi
        sleep .1
    done
    die 'shutdown timed out; inspect the process and logs'
}
start() {
    if running; then status; return; fi
    init "$@"
    nohup "$bin" serve 9>&- </dev/null >>"$log" 2>&1 &
    local child=$! stamp
    stamp=$(awk '{print $22}' "/proc/$child/stat") || die "could not start; see $log"
    printf '%s %s\n' "$child" "$stamp" >"$pidfile"
    for ((n=0; n<60; n++)); do
        kill -0 "$child" 2>/dev/null || break
        if running && "$bin" health >/dev/null 2>&1 && running; then
            echo "ready PID $pid; config: $CONNECT_CONFIG/node.json; logs: $log"
            return 0
        fi
        sleep .2
    done
    if running; then stop; fi
    tail -n 20 -- "$log" >&2 || true
    die 'startup failed: no verified TLS /ping response'
}
case "$cmd" in
    build) build ;;
    test) cargo test --locked -p connect-link -p connect-node ;;
    init) init "$@" ;;
    start) start "$@" ;;
    run) init "$@"; exec 9>&-; exec "$bin" serve ;;
    check) ready; "$bin" check ;;
    export) ready; "$bin" export; echo "$CONNECT_CONFIG/client.json" ;;
    restart) init "$@"; stop; start "$@" ;;
    stop) stop ;;
    status) status ;;
    policy) ready; "$bin" policy "$@"; if (( $# )) && running; then kill -HUP "$pid"; fi ;;
    reload) running || die 'not running'; "$bin" check; kill -HUP "$pid" ;;
    notify) running || die 'not running'; kill -HUP "$pid" ;;
esac
