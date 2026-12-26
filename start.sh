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
    echo 'bash start.sh cache-client <Connect-Update.zip or folder with the three signed Windows update files>'
    echo 'bash start.sh policy [allow_join|relay|reports|rendezvous on|off]'
    echo 'bash start.sh version | update-check [Connect-Update.zip] | update [Connect-Update.zip] (YES to restart)'
    echo 'bash start.sh devices | diagnose <device1> <device2>  (enable diagnostics and restart first)'
}
cmd=${1:-start}
if (( $# )); then shift; fi
case "$cmd" in
    help|-h|--help) usage; exit 0 ;;
    start|run|init|restart) (( $# <= 1 )) || die 'expected at most one public IPv4' ;;
    cache-client) (( $# == 1 )) || die "expected update folder" ;;
    policy) (( $# == 0 || $# == 2 )) || die 'policy accepts 0 or 2 arguments' ;;
    devices|diagnose) ;; # The binary validates both argument count and device numbers.
    update-check|update) (( $# <= 1 )) || die 'optional local update ZIP expected' ;;
    stop|status|check|export|notify|reload|logs|build|test|version) (( $# == 0 )) || die 'unexpected argument' ;;
    __apply) (( $# == 2 )) || die 'invalid update approval' ;;
    *) usage >&2; exit 2 ;;
esac
[[ $(uname -s) == Linux ]] || die 'Linux is required'
# Read-only management does not build, initialize, lock, or start a node.
if [[ $cmd == devices || $cmd == diagnose || $cmd == version ]]; then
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
lock_node() { flock -w 15 9 || die 'another management command is running'; }
# A slow download or a pending interactive prompt must not block stop/status.
if [[ $cmd != update && $cmd != update-check ]]; then lock_node; fi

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
launch() {
    CONNECT_MANAGED=1 nohup "$bin" serve 9>&- </dev/null >>"$log" 2>&1 &
    local child=$! stamp until=$((SECONDS + 15))
    if ! stamp=$(awk '{print $22}' "/proc/$child/stat") ||
        ! printf '%s %s\n' "$child" "$stamp" >"$pidfile"; then
        if [[ $bin -ef /proc/$child/exe ]]; then kill -TERM "$child" 2>/dev/null || true; fi
        return 1
    fi
    while (( SECONDS < until )); do
        kill -0 "$child" 2>/dev/null || break
        if running && timeout 5 "$bin" health >/dev/null 2>&1 && running; then
            echo "ready PID $pid; config: $CONNECT_CONFIG/node.json; logs: $log"
            return 0
        fi
        sleep .2
    done
    if running; then stop; fi
    tail -n 20 -- "$log" >&2 || true
    return 1
}
start() {
    if running; then status; return; fi
    init "$@"
    launch || die 'startup failed: no verified TLS /ping response'
}

# One script controls both local and remote approvals under the same lock.
# Never rebuild, initialize, or modify stored identities during an update.
finish_switch() {
    local code=$?
    trap - EXIT INT HUP TERM
    if [[ $restore == yes ]]; then
        if running && [[ ! $bin -ef $switch/previous ]]; then stop; fi
        if [[ ! $bin -ef $switch/previous ]]; then
            mv -fT -- "$switch/previous" "$bin" || die "restore manually from $switch/previous"
        fi
        running || launch || die 'original binary restored; check node.log for startup failure'
        printf '%s\n' 'Connect: previous node version retained.' >&2
    fi
    rm -f -- "$switch/previous" "$switch/candidate"
    rmdir -- "$switch"
    exit "$code"
}
switch_node() {
    local build=$1 sha=$2 original info
    [[ $build =~ ^[1-9][0-9]{0,19}$ && $sha =~ ^[0-9a-f]{64}$ ]] || die 'invalid release'
    running && [[ $bin -ef /proc/$pid/exe ]] || die 'start this installation with bash start.sh start first'
    original=$pid
    if [[ $cmd == __apply ]]; then
        [[ $PPID == "$original" ]] || die 'approval must come from this running node'
        sleep 1  # Give the authenticated acknowledgement time to leave.
    fi
    switch=$(mktemp -d -- "$root/bin/.connect-switch.XXXXXXXX")
    restore=no
    trap finish_switch EXIT
    trap 'exit 1' INT HUP TERM
    timeout 10 "$bin" update-image "$build" "$sha" >"$switch/candidate"
    [[ $(sha256sum <"$switch/candidate" | cut -d' ' -f1) == "$sha" ]] || die 'invalid image'
    chmod 700 "$switch/candidate"
    info=$(timeout 5 "$switch/candidate" version)
    [[ $info == "$build "* ]] || die 'unexpected build'
    timeout 10 "$switch/candidate" check
    ln -- "$bin" "$switch/previous"
    running && [[ $pid == "$original" && $bin -ef /proc/$pid/exe ]] || die 'running node changed'
    if [[ $cmd == __apply ]]; then
        (( SECONDS < 45 )) || die 'approval expired'
    fi
    restore=yes
    stop
    mv -fT -- "$switch/candidate" "$bin"
    launch || die 'new node failed its health check; rolling back'
    restore=no
    rm -f -- "$root/bin/.connect-node.release"
    echo "Node updated: $info"
}
node_update() {
    local output build version sha answer expected
    [[ -x $bin ]] || die 'install bin/connect-node first'
    if [[ $cmd == update ]]; then
        [[ -t 0 ]] || die 'open a terminal to confirm the node restart, or use update-check'
    fi
    if (( $# )); then
        output=$("$bin" update-stage "$1")
    else
        output=$("$bin" update-stage)
    fi
    if [[ -z $output ]]; then echo 'No newer node release.'; return; fi
    read -r build version sha <<<"$output"
    echo "Verified node release $version (build $build)."
    if [[ $cmd == update-check ]]; then return; fi
    running || die 'start this installation before updating it'
    expected=$pid
    printf '更新并重启 Connect 节点会短暂中断连接。输入 YES 确认，直接回车取消：'
    if ! IFS= read -r -t 90 answer || [[ $answer != YES ]]; then
        echo 'Cancelled. No restart.'
        return
    fi
    lock_node
    running && [[ $pid == "$expected" ]] || die 'running node changed; confirm again'
    switch_node "$build" "$sha"
}
case "$cmd" in
    build) build ;;
    test) cargo test --locked -p connect-link -p connect-node ;;
    init) init "$@" ;;
    start) start "$@" ;;
    run) init "$@"; unset CONNECT_MANAGED; exec 9>&-; exec "$bin" serve ;;
    update-check|update) node_update "$@" ;;
    __apply) switch_node "$@" ;;
    cache-client) "$bin" cache-client "$1"; if running; then kill -HUP "$pid"; fi ;;
    check) ready; "$bin" check ;;
    export) ready; "$bin" export; echo "$CONNECT_CONFIG/client.json" ;;
    restart) init "$@"; stop; start "$@" ;;
    stop) stop ;;
    status) status ;;
    policy) ready; "$bin" policy "$@"; if (( $# )) && running; then kill -HUP "$pid"; fi ;;
    reload) running || die 'not running'; "$bin" check; kill -HUP "$pid" ;;
    notify) running || die 'not running'; kill -HUP "$pid" ;;
esac
