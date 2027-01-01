#!/usr/bin/env bash
# sync_gates.sh - runs benilla-upstream-sync's cargo gates in one checkout, one cargo at a time,
# into the sync target dir (never the default target/), with CARGO_INCREMENTAL=0 and a free-disk
# guard: the free space is sampled while a gate builds, and a gate is stopped (and reported owed)
# when it falls under the floor. Prints per gate ok / FAILED / owed, the test result lines, and the
# lowest free space seen.
#
# Usage examples:
#   tools/sync_gates.sh ~/dev/wow/benilla-gfx                    # the default gates of that checkout
#   tools/sync_gates.sh --dir ../benilla-trimmed --gates check,app-lib
#   tools/sync_gates.sh . --gates APP-LIB --test-threads 4 --floor-gb 10
#   tools/sync_gates.sh . --gates check,check-gfx,app-lib,formats --log-dir /tmp/gates-gfx
#   tools/sync_gates.sh . --gates formats,m2 --with-wow-data      # the M2 crates, their data-gated tests too
#   tools/sync_gates.sh . --gates formats,assets                  # the parsers and the asset builders
#   tools/sync_gates.sh ../benilla-gfx --gates world-gfx --clean   # benilla-world's lib on the gfx side
#   tools/sync_gates.sh . --clean                               # delete the sync target dir afterwards
#   tools/sync_gates.sh . --gates app-lib --filter 'game_plugins net::motion'   # only the tests those filters match
#   tools/sync_gates.sh . --gates app-lib --features benilla-app/q3_movement --filter player::mover   # a feature's own tests
#   tools/sync_gates.sh . --gates check,check-gfx --packages benilla-app,benilla-protocol   # only the touched crates checked
#   tools/sync_gates.sh . --gates protocol --filter world::session   # benilla-protocol's tests
#   tools/sync_gates.sh . --debug                               # print the equivalent bash, run nothing
#
# Gates (names case insensitive, comma separated):
#   check      cargo check --locked --workspace --all-targets
#   check-gfx  the same with --features benilla/gfx (only where crates/benilla has a gfx feature)
#   app-lib    cargo test --locked --profile dev-fast -p benilla-app --lib -- --test-threads=N
#   formats    cargo test --locked --profile dev-fast -p benilla-formats
#   m2         cargo test --locked --profile dev-fast -p benilla-m2
#   assets     cargo test --locked --profile dev-fast -p benilla-assets
#   protocol   cargo test --locked --profile dev-fast -p benilla-protocol
#   world      cargo test --locked --profile dev-fast -p benilla-world --lib
#   world-gfx  the same with --features benilla-world/gfx (only where benilla-world has a gfx feature)
# The default set is check, check-gfx where the gfx feature exists, and app-lib.
#
# --filter takes libtest name filters (space separated, a test runs when any one matches) and
# passes them to every test gate; the build is the same, only fewer tests run.
#
# --packages takes crates (comma separated) and narrows check / check-gfx to them (`-p` each in
# place of --workspace), for a disk that does not fit the whole workspace; check-gfx then needs
# benilla-app among them and turns on benilla-app/gfx, the feature benilla/gfx forwards to.
#
# --features takes cargo features (comma separated, `crate/feature` form) and adds them to every
# gate's cargo command, e.g. the fork's q3_movement, whose tests only build with it on.
#
# WOW_DATA is unset for the gates (the data-gated tests skip) unless --with-wow-data is given.
# A test gate runs with its temp dir in its log dir, so trimmed-bevy's frame test leaves its built
# frame there as frame.actual.txt (for frame_sections.py).

set -u

RED=$'\033[31m'; GREEN=$'\033[32m'; YELLOW=$'\033[33m'; CYAN=$'\033[36m'; DIM=$'\033[2m'; RESET=$'\033[0m'
info() { printf '%s%s%s\n' "$CYAN" "$*" "$RESET"; }
ok() { printf '%s%s%s\n' "$GREEN" "$*" "$RESET"; }
warn() { printf '%s%s%s\n' "$YELLOW" "$*" "$RESET"; }
err() { printf '%s%s%s\n' "$RED" "$*" "$RESET" >&2; }
dim() { printf '%s%s%s\n' "$DIM" "$*" "$RESET"; }

SYNC_TARGET_DIR="target/upstream-sync"
FRAME_ACTUAL="frame.actual.txt"
DEFAULT_FLOOR_GB=8
DEFAULT_SAMPLE_SECS=20
DEFAULT_TEST_THREADS=4
GFX_FEATURE_MANIFEST="crates/benilla/Cargo.toml"
GFX_FEATURE="benilla/gfx"
APP_CRATE="benilla-app"
APP_GFX_FEATURE="$APP_CRATE/gfx"
WORLD_FEATURE_MANIFEST="crates/benilla-world/Cargo.toml"

EXIT_OK=0
EXIT_FAILED=1
EXIT_OWED=2
EXIT_USAGE=3

usage() { sed -n '2,/^$/p' "$0" | sed 's/^# \{0,1\}//'; }

dir=""
gates=""
floor_gb=$DEFAULT_FLOOR_GB
sample_secs=$DEFAULT_SAMPLE_SECS
test_threads=$DEFAULT_TEST_THREADS
log_dir=""
clean=0
debug=0
with_wow_data=0
filters=""
features=""
packages=""

while [ $# -gt 0 ]; do
    case "$1" in
        -d|--dir) dir="$2"; shift 2 ;;
        -g|--gates) gates="$2"; shift 2 ;;
        --floor-gb) floor_gb="$2"; shift 2 ;;
        --sample-secs) sample_secs="$2"; shift 2 ;;
        -j|--test-threads) test_threads="$2"; shift 2 ;;
        -l|--log-dir) log_dir="$2"; shift 2 ;;
        --clean) clean=1; shift ;;
        --with-wow-data) with_wow_data=1; shift ;;
        -f|--filter) filters="$2"; shift 2 ;;
        -F|--features) features="$2"; shift 2 ;;
        -p|--packages) packages="$2"; shift 2 ;;
        --debug) debug=1; shift ;;
        -h|--help) usage; exit $EXIT_OK ;;
        -*) err "unknown option: $1"; usage; exit $EXIT_USAGE ;;
        *) if [ -z "$dir" ]; then dir="$1"; shift; else err "one checkout only: $1"; exit $EXIT_USAGE; fi ;;
    esac
done

dir="${dir:-.}"
if [ ! -f "$dir/Cargo.toml" ] || [ ! -d "$dir/crates/benilla-app" ]; then
    err "not a benilla checkout: $dir"; exit $EXIT_USAGE
fi
dir="$(cd "$dir" && pwd)"
name="$(basename "$dir")"
log_dir="${log_dir:-${TMPDIR:-/tmp}/sync_gates.$name}"

has_gfx=0
grep -qE '^gfx[[:space:]]*=' "$dir/$GFX_FEATURE_MANIFEST" && has_gfx=1
has_world_gfx=0
grep -qE '^gfx[[:space:]]*=' "$dir/$WORLD_FEATURE_MANIFEST" && has_world_gfx=1
if [ -z "$gates" ]; then
    gates="check"
    [ $has_gfx -eq 1 ] && gates="$gates,check-gfx"
    gates="$gates,app-lib"
fi
gates="$(printf '%s' "$gates" | tr '[:upper:]' '[:lower:]')"

# The command of a gate, one line, for running and for --debug.
gate_cmd() {
    local feat="${features:+ --features $features}"
    local scope="--workspace" gfx_feat="$GFX_FEATURE"
    if [ -n "$packages" ]; then
        scope="-p ${packages//,/ -p }"
        gfx_feat="$APP_GFX_FEATURE"
    fi
    case "$1" in
        check) echo "cargo check --locked $scope --all-targets$feat" ;;
        check-gfx) echo "cargo check --locked $scope --all-targets --features $gfx_feat$feat" ;;
        app-lib) echo "cargo test --locked --profile dev-fast -p benilla-app$feat --lib -- --test-threads=$test_threads${filters:+ $filters}" ;;
        formats) echo "cargo test --locked --profile dev-fast -p benilla-formats$feat${filters:+ -- $filters}" ;;
        m2) echo "cargo test --locked --profile dev-fast -p benilla-m2$feat${filters:+ -- $filters}" ;;
        assets) echo "cargo test --locked --profile dev-fast -p benilla-assets$feat${filters:+ -- $filters}" ;;
        protocol) echo "cargo test --locked --profile dev-fast -p benilla-protocol$feat${filters:+ -- $filters}" ;;
        world) echo "cargo test --locked --profile dev-fast -p benilla-world$feat --lib -- --test-threads=$test_threads${filters:+ $filters}" ;;
        world-gfx) echo "cargo test --locked --profile dev-fast -p benilla-world --features benilla-world/gfx$feat --lib -- --test-threads=$test_threads${filters:+ $filters}" ;;
        *) return 1 ;;
    esac
}
is_test_gate() { case "$1" in app-lib|formats|m2|assets|protocol|world|world-gfx) return 0 ;; esac; return 1; }

IFS=',' read -r -a gate_list <<<"$gates"
for g in "${gate_list[@]}"; do
    gate_cmd "$g" >/dev/null || { err "unknown gate: $g"; exit $EXIT_USAGE; }
    if [ "$g" = check-gfx ] && [ $has_gfx -eq 0 ]; then
        err "check-gfx: $GFX_FEATURE_MANIFEST has no gfx feature in $name"; exit $EXIT_USAGE
    fi
    if [ "$g" = check-gfx ] && [ -n "$packages" ] && [[ ",$packages," != *",$APP_CRATE,"* ]]; then
        err "check-gfx with --packages needs $APP_CRATE among them"; exit $EXIT_USAGE
    fi
    if [ "$g" = world-gfx ] && [ $has_world_gfx -eq 0 ]; then
        err "world-gfx: $WORLD_FEATURE_MANIFEST has no gfx feature in $name"; exit $EXIT_USAGE
    fi
done

wow_env="env -u WOW_DATA"
[ $with_wow_data -eq 1 ] && wow_env="env"

if [ $debug -eq 1 ]; then
    echo "cd '$dir'"
    echo "export CARGO_TARGET_DIR=$SYNC_TARGET_DIR CARGO_INCREMENTAL=0"
    for g in "${gate_list[@]}"; do
        if is_test_gate "$g"; then
            echo "mkdir -p '$log_dir/$g.tmp' && TMP='$log_dir/$g.tmp' TEMP='$log_dir/$g.tmp' TMPDIR='$log_dir/$g.tmp' $wow_env $(gate_cmd "$g") > '$log_dir/$g.log' 2>&1"
        else
            echo "$wow_env $(gate_cmd "$g") > '$log_dir/$g.log' 2>&1"
        fi
    done
    [ $clean -eq 1 ] && echo "rm -rf '$dir/$SYNC_TARGET_DIR'"
    exit $EXIT_OK
fi

mkdir -p "$log_dir"
disk_log="$log_dir/disk.log"
: >"$disk_log"
free_kb() { df -Pk "$dir" | awk 'NR == 2 { print $4 }'; }
floor_kb=$((floor_gb * 1024 * 1024))
gb() { awk -v k="$1" 'BEGIN { printf "%.1f", k / 1048576 }'; }

# Stops a gate's whole process tree: cargo, rustc and the test binary.
stop_tree() {
    local pid="$1" winpid
    if [ -r "/proc/$pid/winpid" ] && command -v taskkill >/dev/null 2>&1; then
        winpid="$(cat "/proc/$pid/winpid")"
        taskkill //PID "$winpid" //T //F >/dev/null 2>&1
    else
        pkill -TERM -P "$pid" 2>/dev/null
        kill -TERM "$pid" 2>/dev/null
    fi
}

cd "$dir" || exit $EXIT_USAGE
export CARGO_TARGET_DIR="$SYNC_TARGET_DIR" CARGO_INCREMENTAL=0
info "sync gates in $name ($(git rev-parse --abbrev-ref HEAD) $(git rev-parse --short HEAD)): $gates"
dim "  target $SYNC_TARGET_DIR, logs $log_dir, floor ${floor_gb} GB, free now $(gb "$(free_kb)") GB"

min_kb="$(free_kb)"
status=$EXIT_OK
declare -a summary
for g in "${gate_list[@]}"; do
    log="$log_dir/$g.log"
    cmd="$(gate_cmd "$g")"
    info "== $g: $cmd"
    start=$(date +%s)
    if is_test_gate "$g"; then
        tmp="$log_dir/$g.tmp"; mkdir -p "$tmp"
        TMP="$(cygpath -w "$tmp" 2>/dev/null || echo "$tmp")" TEMP="$(cygpath -w "$tmp" 2>/dev/null || echo "$tmp")" \
            TMPDIR="$tmp" $wow_env $cmd >"$log" 2>&1 &
    else
        $wow_env $cmd >"$log" 2>&1 &
    fi
    pid=$!
    owed=0
    while kill -0 "$pid" 2>/dev/null; do
        f="$(free_kb)"
        echo "$(date '+%H:%M:%S') $g $(gb "$f")" >>"$disk_log"
        [ "$f" -lt "$min_kb" ] && min_kb="$f"
        if [ "$f" -lt "$floor_kb" ]; then
            warn "  free space $(gb "$f") GB under the floor: stopping $g"
            stop_tree "$pid"
            owed=1
            break
        fi
        sleep "$sample_secs"
    done
    wait "$pid"; rc=$?
    secs=$(( $(date +%s) - start ))
    if [ $owed -eq 1 ]; then
        summary+=("$g: owed (disk under ${floor_gb} GB after ${secs}s)")
        [ $status -eq $EXIT_OK ] && status=$EXIT_OWED
        continue
    fi
    results="$(grep -E '^test result:' "$log" | sed 's/; finished in.*//' | paste -sd'|' -)"
    if [ $rc -eq 0 ]; then
        ok "  $g ok (${secs}s)"
        summary+=("$g: ok${results:+ - $results}")
    else
        err "  $g FAILED (exit $rc, ${secs}s)"
        grep -E '^---- .* ----$|^test .* FAILED$|^error(\[E[0-9]+\])?:' "$log" | head -20
        summary+=("$g: FAILED${results:+ - $results}")
        status=$EXIT_FAILED
    fi
    if is_test_gate "$g" && [ -f "$log_dir/$g.tmp/$FRAME_ACTUAL" ]; then
        dim "  built frame kept: $log_dir/$g.tmp/$FRAME_ACTUAL"
    fi
done

if [ $clean -eq 1 ]; then
    info "deleting $dir/$SYNC_TARGET_DIR"
    rm -rf "$SYNC_TARGET_DIR"
fi

info "summary ($name):"
for s in "${summary[@]}"; do
    case "$s" in
        *": ok"*) ok "  $s" ;;
        *": owed"*) warn "  $s" ;;
        *) err "  $s" ;;
    esac
done
info "lowest free space seen: $(gb "$min_kb") GB (samples in $disk_log), free now $(gb "$(free_kb)") GB"
exit $status
