#!/bin/bash
# hyprnux-droplet-firstboot: applies, once, the droplets that match this
# machine's hardware, on the first boots after the first-boot assistant is
# done. Run as root by hyprnux-droplet-firstboot.service; installed as
# /usr/lib/hyprnux-droplet/firstboot. `firstboot --retry` clears what it
# counted and its marker, then starts the unit again (the one command to
# try again after it gave up or paused).
#
# 0. The signed catalogue of droplets is asked for first, and again after the
#    update below (see fetch_catalog): the fetch unit, then the admission
#    unit, each under a time limit. Droplets that only the catalogue offers
#    reach a machine that way at its very first boot. Nothing here counts: no
#    network is normal, and a unit that fails or runs out of time is one
#    warning line and the script goes on with what it has.
# 1. It only reads first: `hyprnux-droplet install --dry-run --json`, the
#    plan the real install applies, without the droplets already applied:
#    its key "apply" lists them in order (required ones first), each with
#    its "requires" and its "action" (install, upgrade, downgrade or
#    repair: the journal names it, the command run is the same;
#    a plan without the field reads as install). Nothing to apply (no
#    droplet matches this machine, or every one left was abandoned): the
#    marker is written and neither
#    pacman nor the inhibitor is ever started, so a machine with no covered
#    hardware never runs a system update here. One exception, at this first
#    read only: when the plan's key "updates_pending" is true (the engine
#    sets aside the droplets that add packages while system updates are
#    pending, so an empty "apply" proves nothing), the script goes on to
#    the update below and the second read decides.
# 2. Otherwise: `pacman -Sy` (the databases of a new installation are
#    empty, and the engine never refreshes them), then the keyrings
#    (`pacman -S --needed archlinux-keyring hyprnux-keyring`, as the build
#    image does: a stale keyring makes the update refuse the new packages),
#    then `pacman -Su` once (the kernel is current before DKMS builds, and
#    the droplets that ship with this package are the new ones), then the
#    plan is read AGAIN: the update can bring a droplet or a kernel that
#    makes one eligible. When that second plan still says "updates_pending"
#    (the update left updates pending, whatever the cause), the droplets set
#    aside are not in it: the script never writes the marker at that boot.
#    The droplets the plan does list are tried as below; with none to try,
#    the run fails (exit 1, the unit shows failed) and says so. Each such
#    boot is counted on its own (.pending), and the count is removed as soon
#    as the plan no longer says it. At the fifth boot in a row the script
#    gives up on the droplets set aside: it writes the marker, with a
#    warning and the way to try again, and ends as the run would.
# 3. Then one `hyprnux-droplet install --only <name>` per droplet, in the
#    plan's order. A droplet that fails blocks only the droplets that
#    require it: they are skipped, the others still go.
#
# pacman and every install run under a blocking shutdown inhibitor
# (systemd-inhibit --what=shutdown --mode=block): a shutdown or restart
# asked from the session is REFUSED while it holds, it does not wait for
# the transaction. Sleep is not blocked: a closed lid suspends pacman, it
# does not cut it. Without logind, the run goes on without the inhibitor,
# with a warning.
#
# Stop. The unit stops the script with SIGINT sent to the script alone
# (KillMode=mixed; the unit gives it TimeoutStopSec to finish). The script
# traps INT and TERM: it only notes the request, lets the pacman or the
# install in progress end (tee -i keeps its pipe open, so a stray signal
# never cuts pacman mid-transaction), and starts nothing more: no attempt
# counted, no marker, one journal line, exit 0, and the next boot goes on.
# A step that fails after the request is not counted either.
#
# The pacman lock, checked before EVERY pacman step and every install.
# db.lck present: if a pacman runs, or any process keeps the file open
# (libalpm holds the descriptor for the whole transaction: /proc/*/fd is
# scanned), wait for it, at most 10 minutes, counting nothing. No pacman
# and no process holds it: the lock is an orphan (a cut pacman left it, at
# any time, whatever the clock says), it is removed with a journal line,
# here and in `--retry`.
#
# Attempts. Per droplet: at its third failure a droplet is abandoned, with
# the droplets that require it; the droplets applied stay applied. A
# failure before any droplet was tried (the plan, `-Sy`, the keyrings or
# `-Su` that are not "offline") is none of the droplets' business: it
# consumes no droplet attempt and never writes the marker. It is counted
# on its own, and at the fifth boot in a row the script PAUSES (a warning
# line at each boot, nothing run) until `firstboot --retry`. Offline (no
# repository reachable), at any pacman step or in a droplet's install,
# counts no attempt and tries again at the next boot, as does a stop
# request or a pacman lock that stays held. "Offline" is strict (see
# offline()): every "error:" line of pacman is a network one. The boots
# in a row that ended offline are counted on their own (no pause, being
# offline can be legitimate): from the fifth, each boot logs a warning
# with the `--retry` command. A pacman step that succeeds resets it.
# The done marker is written once nothing is left to try. The journal names
# each failed droplet with its exit code and the last line it printed, and
# each skipped droplet with the prerequisite it waits for.
#
# A kernel or DKMS package changed by the update or by a droplet: the
# computer must be restarted for the modules to load. The script writes
# /run/reboot-required (the Debian convention, on tmpfs: a restart clears
# it) and /run/reboot-required.pkgs, and says so in the journal.
#
# A droplet the engine refuses with EXIT_KERNEL_SERIES_NOT_COVERED (no
# driver for the installed kernel series) is "not applicable": no attempt
# counted, no retry loop, and the droplets that require it are skipped the
# same way.
#
# It exits 1 when something failed in this run, which leaves the unit
# failed for that boot (`systemctl --failed`); the unit is not restarted.
# Lines start with a journal priority (<3> error, <4> warning, <6> info).
#
# The engine's own state stays /etc/hyprnux/droplets/state.yaml
# (core/src/engine/state.rs); this script keeps its marker, its attempt
# counts and the output of the last command in the package's state folder,
# /var/lib/hyprnux/droplets.
#
# FIRSTBOOT_ROOT prefixes every path it reads or writes (tests only; empty
# on a real system). pacman, pgrep, hyprnux-droplet, jq, systemctl, timeout
# and systemd-inhibit come from PATH, which the unit sets to /usr/bin.
# FIRSTBOOT_LOCK_WAIT and FIRSTBOOT_LOCK_STEP (seconds) and FIRSTBOOT_PROC (the
# /proc to scan) replace the lock wait and the process table, and
# FIRSTBOOT_CATALOG_WAIT (seconds) the time limit of each catalogue unit, in
# tests only.
set -euo pipefail
# No glob: droplet names are split on spaces, never expanded.
set -f

ROOT=${FIRSTBOOT_ROOT:-}
STATE_DIR="$ROOT/var/lib/hyprnux/droplets"
DONE="$STATE_DIR/firstboot-done"
ATTEMPTS="$STATE_DIR/firstboot-attempts"
# The script's own counters in it are .run, .offline and .pending: a droplet
# name starts with a letter or a digit, so none can take their place.
OUTPUT="$STATE_DIR/firstboot-output"
PACMAN_LOCK="$ROOT/var/lib/pacman/db.lck"
LIVE="$ROOT/run/archiso"
REBOOT_FLAG="$ROOT/run/reboot-required"
UNIT=hyprnux-droplet-firstboot.service
# Failed attempts of one droplet before it is abandoned.
MAX_ATTEMPTS=3
# Boots in a row that failed before any droplet was tried (the pacman lock,
# an update that fails, a repository that answers wrong) before the script
# pauses. Five: such failures are mostly transient (a lid closed during the
# download, a mirror that lacks a file for a day, a lock left by a cut
# pacman) and clear within a boot or two, while a boot costs one cheap
# pacman call, so five boots, about a week of use, tolerate a bad patch
# without a tester seeing the camera given up for good, and still stop
# before a fault that never clears runs at every boot for ever.
MAX_RUN_ATTEMPTS=5
# The exit code `hyprnux-droplet install --only` gives for "no driver for
# the installed kernel series" (added to the engine for the
# kernel series check). 20 clashes with no code the CLI uses (0 success, 1 any failure,
# 2 clap usage).
EXIT_KERNEL_SERIES_NOT_COVERED=20
# Longest wait for a running pacman to release its lock, and the pause
# between two looks at it (seconds). Never a tight loop.
LOCK_WAIT=${FIRSTBOOT_LOCK_WAIT:-600}
LOCK_STEP=${FIRSTBOOT_LOCK_STEP:-10}
PROC=${FIRSTBOOT_PROC:-/proc}
# The units of the catalogue (the fetch, then the admission) and the longest
# each is waited for (seconds). The units have limits of their own; this one
# only keeps a slow server from holding the first boot for longer than a
# warning is worth. A unit that is cut off here goes on in the background.
CATALOG_UNITS=(hyprnux-droplet-catalog-fetch.service hyprnux-droplet-catalog-admit.service)
CATALOG_WAIT=${FIRSTBOOT_CATALOG_WAIT:-300}
# Boots in a row that ended offline before a warning is logged at each.
MAX_OFFLINE_WARN=5
[[ $LOCK_WAIT =~ ^[0-9]+$ ]] || LOCK_WAIT=600
[[ $LOCK_STEP =~ ^[1-9][0-9]*$ ]] || LOCK_STEP=10
[[ $CATALOG_WAIT =~ ^[1-9][0-9]*$ ]] || CATALOG_WAIT=300
# The engine's lines, without colours, for the journal.
export NO_COLOR=1
export LC_ALL=C

info() { echo "<6>$*"; }
warn() { echo "<4>$*"; }
error() { echo "<3>$*"; }

# How to try again, in one line.
RETRY="sudo /usr/lib/hyprnux-droplet/firstboot --retry (or sudo hyprnux-droplet install --only <name>)"

# lock_is_held: a process keeps db.lck open (libalpm does, from the lock
# to the end of the transaction). Unreadable process folders are skipped;
# the service runs as root and sees them all.
lock_is_held() {
    [[ -n $(find "$PROC" -mindepth 3 -maxdepth 3 -path "$PROC/[0-9]*/fd/*" -lname "$PACMAN_LOCK" -print -quit 2> /dev/null) ]]
}

# lock_is_orphan: no pacman runs and no process holds db.lck open, so
# whoever made it is gone. Nothing is read from the clock.
lock_is_orphan() {
    ! pgrep -x pacman > /dev/null 2>&1 && ! lock_is_held
}

# drop_orphan_lock: removes db.lck when it is an orphan, with a journal line.
drop_orphan_lock() {
    if [[ -e $PACMAN_LOCK ]] && lock_is_orphan; then
        rm -f "$PACMAN_LOCK"
        warn "removed the pacman lock $PACMAN_LOCK: no pacman runs and no process holds it open (a pacman was cut)"
    fi
}

if [[ ${1:-} == --retry ]]; then
    rm -rf "$ATTEMPTS" "$DONE"
    drop_orphan_lock
    info "counts and marker cleared: starting $UNIT (journalctl -u ${UNIT%.service})"
    exec systemctl start "$UNIT"
fi

# count <file>: the failed attempts it holds, 0 when none or unreadable.
count() {
    local n=0
    if [[ -f $1 ]]; then
        read -r n < "$1" || n=0
    fi
    [[ $n =~ ^[0-9]+$ ]] || n=0
    echo "$n"
}

# bump <file>: one more failed attempt; prints the new count.
bump() {
    local n
    n=$(( $(count "$1") + 1 ))
    mkdir -p "$ATTEMPTS"
    printf '%s\n' "$n" > "$1.tmp"
    mv -f "$1.tmp" "$1"
    echo "$n"
}

done_marker() {
    mkdir -p "$STATE_DIR"
    : > "$DONE"
}

# run_failed <why>: a step before the droplets failed. Counted on its own,
# never against a droplet, never the marker; at the fifth boot the script
# pauses (see the header).
run_failed() {
    local n
    n=$(bump "$ATTEMPTS/.run")
    if (( n >= MAX_RUN_ATTEMPTS )); then
        error "$1 (boot $n of $MAX_RUN_ATTEMPTS without a droplet tried): paused, nothing runs at the next boots and no droplet is given up. To try again: $RETRY"
    else
        error "$1 (boot $n of $MAX_RUN_ATTEMPTS without a droplet tried): trying again at the next boot"
    fi
    exit 1
}

# pending_count: this boot ended with updates still pending after the update:
# counted in .pending, apart from .run (which the update's success resets).
pending_count() {
    bump "$ATTEMPTS/.pending" > /dev/null
}

# pending_give_up: the warning of the fifth boot in a row, before the marker.
pending_give_up() {
    warn "system updates are still pending after the update at $pending_n boots in a row: the droplets set aside for pending system updates are no longer tried at boot. To try again: $RETRY"
}

# --- the computer must restart: a kernel or a DKMS package changed ---
declare -A reboot_pkgs=()
snapshot=""
# kernels_and_dkms: "name version" of the kernel and DKMS packages, sorted.
kernels_and_dkms() {
    pacman -Q 2> /dev/null | grep -E '^(linux|linux-lts|linux-zen|linux-hardened|linux-rt|[^ ]+-dkms) ' | sort || true
}
# note_changes: remembers the kernel and DKMS packages that changed since
# the last call, and writes the flag.
note_changes() {
    local after name
    after=$(kernels_and_dkms)
    if [[ $after != "$snapshot" ]]; then
        while read -r name _; do
            [[ -z $name ]] || reboot_pkgs[$name]=1
        done < <(comm -13 <(printf '%s\n' "$snapshot") <(printf '%s\n' "$after"))
        if (( ${#reboot_pkgs[@]} > 0 )); then
            mkdir -p "$ROOT/run"
            echo "*** System restart required ***" > "$REBOOT_FLAG"
            printf '%s\n' "${!reboot_pkgs[@]}" | sort > "$REBOOT_FLAG.pkgs"
        fi
    fi
    snapshot=$after
}
report_restart() {
    if (( ${#reboot_pkgs[@]} > 0 )); then
        warn "restart the computer to load the new kernel and the camera drivers (changed: $(printf '%s\n' "${!reboot_pkgs[@]}" | sort | paste -sd' ')); flag: /run/reboot-required"
    fi
}
trap report_restart EXIT

# A stop request (the unit's SIGINT, or a SIGTERM): noted here, acted on
# between the steps, since bash runs this only once the foreground command
# (pacman, an install, sleep) has returned.
stop_requested=0
trap 'stop_requested=1' INT TERM
# stop_if_asked: leaves at a step boundary when a stop was requested;
# nothing is counted and no marker is written.
stop_if_asked() {
    if (( stop_requested )); then
        warn "arrêt demandé, reprise au prochain démarrage"
        exit 0
    fi
}

# last_line <file>: the last non-empty line, without colours.
last_line() {
    sed 's/\x1b\[[0-9;]*m//g' "$1" | grep -v '^[[:space:]]*$' | tail -n 1 || true
}
# last_error <file>: the last line that says error, else the last line.
last_error() {
    local line
    line=$(sed 's/\x1b\[[0-9;]*m//g' "$1" | grep -i 'error' | tail -n 1 || true)
    echo "${line:-$(last_line "$1")}"
}

# Network patterns, in the "error:" lines of pacman. Its stderr reaches
# the output as it is (the engine lets pacman inherit it); the engine's
# own summary starts with a capital "Error:" and is never read here.
#  - a download that did not reach a server: name, route, connection,
#    time out, TLS connect;
#  - the summary lines pacman writes after such a failure: "failed to
#    retrieve some files", "failed to synchronize all databases",
#    "failed to update <db>" or "failed to commit transaction", with
#    nothing or only "(download library error)", "(failed to retrieve some
#    files)", "(invalid url for server)" (pacman 7 writes it after a name
#    that does not resolve) or "(unexpected error)" after.
NET_ERROR='could not resolve|could not connect|couldn.t connect|failed to connect|connection (timed out|refused|reset)|resolving timed out|operation timed out|operation too slow|timeout was reached|network is unreachable|no route to host|ssl connect error|recv failure|send failure'
NET_SUMMARY='^error: failed to (retrieve some files|synchronize all databases|update [^ ]+|commit transaction)( \((download library error|failed to retrieve some files|invalid url for server|unexpected error)\))?$'

# offline <file>: OFFLINE only when pacman wrote "error:" lines and every
# one is a network line (above), at least one being a download that did
# not reach a server. One other error line (a dead mirror and then a file
# conflict, a missing dependency, a full disk, a target not found, a bad
# database, a signature) and it is an ordinary failure, counted. No
# "error:" line at all is not offline either.
offline() {
    local line net=0
    while IFS= read -r line; do
        [[ $line == error:* ]] || continue
        if grep -qiE -- "$NET_ERROR" <<< "$line"; then
            net=1
        elif ! grep -qE -- "$NET_SUMMARY" <<< "$line"; then
            return 1
        fi
    done < <(sed 's/\x1b\[[0-9;]*m//g' "$1")
    (( net == 1 ))
}

# offline_exit <what>: the run ends here, nothing counted against the run
# or a droplet; the boots in a row that ended offline are counted, with a
# warning from the fifth.
offline_exit() {
    local n
    n=$(bump "$ATTEMPTS/.offline")
    warn "the package repositories cannot be reached (offline?): $1 nothing counted, trying again at the next boot"
    if (( n >= MAX_OFFLINE_WARN )); then
        warn "offline for $n boots in a row: still nothing installed. Check the network; to try again at once: $RETRY"
    fi
    exit 0
}

if [[ -e $LIVE ]]; then
    info "live system: nothing is applied"
    exit 0
fi
if [[ -e $DONE ]]; then
    info "already done ($DONE)"
    exit 0
fi
if (( $(count "$ATTEMPTS/.run") >= MAX_RUN_ATTEMPTS )); then
    warn "paused: $MAX_RUN_ATTEMPTS boots in a row failed before any droplet was tried (see this unit's earlier journal lines), nothing is run. To try again: $RETRY"
    exit 0
fi

order=() # every droplet to apply, in the plan's order
declare -A needs=() # droplet -> the droplets it requires
declare -A action=() # droplet -> install, upgrade, downgrade or repair
# dead: abandoned droplets and those that require one; never tried again.
declare -A dead=()
# held: droplets that failed in this run, and those that require one.
declare -A held=()
# na: droplets the engine says do not apply to this kernel series, and
# those that require one.
declare -A na=()
declare -A told=()
todo=()
# 1 when the last plan read says droplets wait for pending system updates.
updates_pending=0
# After the update, with updates still pending: pending_n is this boot's count
# (written once the boot ends, see pending_count); pending_hold is 1 below the
# limit (no marker at this boot), pending_max is 1 at the limit (the marker is
# written, with a warning).
pending_n=0
pending_hold=0
pending_max=0

# read_plan: what install would apply, in order, with what each needs, and
# whether droplets were set aside for pending system updates.
read_plan() {
    local plan rows name act requires word
    order=()
    needs=()
    action=()
    updates_pending=0
    if ! plan=$(hyprnux-droplet install --dry-run --json); then
        run_failed "hyprnux-droplet could not read the plan"
    fi
    if ! jq -e '.apply | type == "array" and all(.[]; (.name | type) == "string" and ((.action // "install") | type) == "string")' <<< "$plan" > /dev/null 2>&1 \
        || ! rows=$(jq -r '.apply[] | [.name, (.action // "install"), ((.requires // []) | join(" "))] | @tsv' <<< "$plan"); then
        run_failed "the plan of hyprnux-droplet is not readable"
    fi
    # Absent unless a droplet is set aside for pending updates.
    if jq -e '(.updates_pending // false) == true' <<< "$plan" > /dev/null 2>&1; then
        updates_pending=1
    fi
    while IFS=$'\t' read -r name act requires; do
        [[ -n $name ]] || continue
        for word in "$name" $requires; do
            if [[ ! $word =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
                run_failed "the plan names an unexpected droplet: '$word'"
            fi
        done
        case $act in
            install | upgrade | downgrade | repair) ;;
            *) run_failed "the plan names an unexpected action for droplet $name: '$act'" ;;
        esac
        order+=("$name")
        needs[$name]=$requires
        action[$name]=$act
    done <<< "${rows:-}"
}

# blocker <name> <set>: the first prerequisite of <name> in <set>, if any.
blocker() {
    local -n ref=$2
    local req
    for req in ${needs[$1]}; do
        if [[ -n ${ref[$req]:-} ]]; then
            echo "$req"
            return
        fi
    done
}

# classify: from the counts on disk (they outlive the plan), the abandoned
# droplets and what is left to try. Each is told once.
classify() {
    local name n req
    dead=()
    todo=()
    for name in "${order[@]}"; do
        n=$(count "$ATTEMPTS/$name")
        if (( n >= MAX_ATTEMPTS )); then
            dead[$name]=1
            [[ -n ${told[$name]:-} ]] || error "droplet $name: abandoned after $MAX_ATTEMPTS failed attempts. To try again: $RETRY"
        elif req=$(blocker "$name" dead) && [[ -n $req ]]; then
            dead[$name]=1
            [[ -n ${told[$name]:-} ]] || warn "droplet $name: skipped, its prerequisite $req was abandoned"
        else
            todo+=("$name")
        fi
        told[$name]=1
    done
}

# fetch_catalog: asks for the signed catalogue of droplets: the fetch unit,
# then the admission unit, each waited for at most CATALOG_WAIT seconds. The
# plan below reads what the admission put in the store. A unit that fails or
# runs out of time is one warning line and nothing more: it changes no
# counter, writes no marker and never stops the script, because a machine
# with no network is a normal one (the fetch itself ends with success, and
# says `unreachable`, when the server cannot be reached, so a failure here is
# rarer than that). The admission is started even when the fetch failed: it
# records what the fetch left, or its absence.
fetch_catalog() {
    local unit code
    for unit in "${CATALOG_UNITS[@]}"; do
        code=0
        timeout --kill-after=5 "$CATALOG_WAIT" systemctl start "$unit" > /dev/null 2>&1 || code=$?
        if (( code == 124 )); then
            warn "the catalogue of droplets: $unit is still running after $CATALOG_WAIT s, not waited for any longer"
        elif (( code != 0 )); then
            warn "the catalogue of droplets: $unit did not finish (exit $code), going on with the droplets that are already here"
        fi
        # A stop asked while a unit was waited for ends the script here, before
        # the next unit is started.
        stop_if_asked
    done
}

# 0. and 1. The catalogue, then read only.
fetch_catalog
read_plan
classify
if (( ${#todo[@]} == 0 )) && (( updates_pending )); then
    # The engine set droplets aside until the system is current, which the
    # update below does: the plan after it says what is left to apply.
    info "system updates are pending, so nothing can be planned yet: the plan is read again after the update"
elif (( ${#order[@]} == 0 )); then
    done_marker
    info "no droplet to apply on this machine: marker written, nothing changed, pacman not started"
    exit 0
elif (( ${#todo[@]} == 0 )); then
    done_marker
    info "nothing left to try: every droplet to apply was abandoned, nothing changed, pacman not started"
    exit 0
else
    info "${#todo[@]} droplet(s) to try, in order: ${todo[*]}"
fi

# inhibit <command...>: the command under a blocking shutdown lock.
INHIBIT=()
if command -v systemd-inhibit > /dev/null 2>&1 \
    && systemd-inhibit --what=shutdown --mode=block --who=hyprnux-droplet --why="Hyprnux installe les pilotes de votre matériel" true > /dev/null 2>&1; then
    INHIBIT=(systemd-inhibit --what=shutdown --mode=block --who=hyprnux-droplet --why="Hyprnux installe les pilotes de votre matériel")
else
    warn "no shutdown inhibitor (logind): a restart asked during the update is not held back"
fi
inhibit() { "${INHIBIT[@]}" "$@"; }

# wait_for_pacman_lock: db.lck held by a running pacman, or kept open by
# any process, is waited for, at most LOCK_WAIT seconds in LOCK_STEP
# pauses (never a tight loop), counting nothing; an orphan lock is
# removed. Before every pacman step and every install.
wait_for_pacman_lock() {
    local waited=0
    while [[ -e $PACMAN_LOCK ]]; do
        stop_if_asked
        if lock_is_orphan; then
            drop_orphan_lock
            return
        fi
        if (( waited >= LOCK_WAIT )); then
            warn "the pacman database is still locked after $LOCK_WAIT s ($PACMAN_LOCK, a pacman runs or a process holds it): nothing counted, trying again at the next boot"
            exit 0
        fi
        (( waited > 0 )) || info "pacman runs or a process holds $PACMAN_LOCK: waiting for it (at most $LOCK_WAIT s)"
        sleep "$LOCK_STEP"
        waited=$(( waited + LOCK_STEP ))
    done
}

# pacman_step <command...>: one pacman call under the inhibitor, its
# output in $OUTPUT and the journal; returns its exit code. Nothing starts
# once a stop was requested. tee -i: a stray SIGINT never breaks the pipe
# and so never cuts pacman with a SIGPIPE.
pacman_step() {
    local code=0
    stop_if_asked
    wait_for_pacman_lock
    # A stop that came during the wait, when the lock went at the same time.
    stop_if_asked
    inhibit "$@" 2>&1 | tee -i "$OUTPUT" || code=${PIPESTATUS[0]}
    return "$code"
}

# 2. The repositories' databases, the keyrings, then the system up to date,
# once.
stop_if_asked
mkdir -p "$STATE_DIR"
code=0
pacman_step pacman -Sy --noconfirm || code=$?
if (( code != 0 )); then
    stop_if_asked
    if offline "$OUTPUT"; then
        offline_exit "nothing changed,"
    fi
    run_failed "the package databases could not be updated (pacman -Sy, exit $code: $(last_error "$OUTPUT"))"
fi
# A network step succeeded: the boots in a row that ended offline restart.
rm -f "$ATTEMPTS/.offline"

# The keyrings first, as the build image does: a stale keyring refuses the
# packages the update brings. hyprnux-keyring is the package of the
# Hyprnux repositories' keys (hyprnux-edition depends on it).
code=0
pacman_step pacman -S --needed --noconfirm archlinux-keyring hyprnux-keyring || code=$?
if (( code != 0 )); then
    stop_if_asked
    if offline "$OUTPUT"; then
        offline_exit "the keyrings were not updated, nothing changed,"
    fi
    run_failed "the keyring update (pacman -S archlinux-keyring hyprnux-keyring) failed, no droplet applied (exit $code: $(last_error "$OUTPUT"))"
fi

snapshot=$(kernels_and_dkms)
code=0
pacman_step pacman -Su --noconfirm || code=$?
note_changes
if (( code != 0 )); then
    stop_if_asked
    if offline "$OUTPUT"; then
        offline_exit "the system update stopped, no droplet applied,"
    fi
    run_failed "the system update (pacman -Su) failed, no droplet applied (exit $code: $(last_error "$OUTPUT"))"
fi
rm -f "$ATTEMPTS/.run"
stop_if_asked

# The update can bring a droplet (they ship in this package), a newer
# catalogue (the fetch is asked again) or a kernel that makes one eligible:
# the plan is read again, the counts kept.
fetch_catalog
read_plan
classify
# Updates still pending after the update: the droplets set aside are not in
# this plan, so it never proves that nothing is left (see the header).
if (( updates_pending )); then
    pending_n=$(( $(count "$ATTEMPTS/.pending") + 1 ))
    if (( pending_n >= MAX_RUN_ATTEMPTS )); then
        pending_max=1
    else
        pending_hold=1
    fi
else
    rm -f "$ATTEMPTS/.pending"
fi
if (( ${#order[@]} == 0 || ${#todo[@]} == 0 )) && (( pending_hold )); then
    pending_count
    error "system updates are still pending after the update, so the droplets set aside for them cannot be planned: they are tried again at the next boot (boot $pending_n of $MAX_RUN_ATTEMPTS)"
    exit 1
fi
if (( ${#order[@]} == 0 )); then
    if (( pending_max )); then
        pending_count
        pending_give_up
    fi
    done_marker
    info "no droplet to apply on this machine, after the update either: nothing more to do"
    exit 0
fi
if (( ${#todo[@]} == 0 )); then
    if (( pending_max )); then
        pending_count
        pending_give_up
    fi
    done_marker
    info "nothing left to try: every droplet to apply was abandoned"
    exit 0
fi
info "after the update, ${#todo[@]} droplet(s) to try, in order: ${todo[*]}"

# 3. Each droplet on its own.
applied=()
failures=0
for name in "${todo[@]}"; do
    if req=$(blocker "$name" dead) && [[ -n $req ]]; then
        dead[$name]=1
        warn "droplet $name: skipped, its prerequisite $req was abandoned"
        continue
    fi
    if req=$(blocker "$name" na) && [[ -n $req ]]; then
        na[$name]=1
        warn "droplet $name: not applicable, its prerequisite $req has no driver for this kernel series"
        continue
    fi
    if req=$(blocker "$name" held) && [[ -n $req ]]; then
        held[$name]=1
        warn "droplet $name: skipped, its prerequisite $req failed; tried again at the next boot"
        continue
    fi
    stop_if_asked
    wait_for_pacman_lock
    stop_if_asked
    case ${action[$name]:-install} in
        upgrade) verb=upgrading ;;
        downgrade) verb=downgrading ;;
        repair) verb=repairing ;;
        *) verb=applying ;;
    esac
    info "droplet $name: $verb"
    code=0
    inhibit hyprnux-droplet install --only "$name" 2>&1 | tee -i "$OUTPUT" || code=${PIPESTATUS[0]}
    note_changes
    if (( code == 0 )); then
        rm -f "$ATTEMPTS/$name"
        applied+=("$name")
        info "droplet $name: applied (sudo hyprnux-droplet disable $name reverts it)"
        continue
    fi
    if (( code == EXIT_KERNEL_SERIES_NOT_COVERED )); then
        na[$name]=1
        warn "droplet $name: not applicable, no driver for the installed kernel series: $(last_line "$OUTPUT") (nothing counted, not tried again)"
        continue
    fi
    # Stopped, or offline: no attempt is counted, the droplet is tried
    # again at the next boot.
    stop_if_asked
    if offline "$OUTPUT"; then
        offline_exit "droplet $name was not installed,"
    fi
    failures=$(( failures + 1 ))
    why=$(last_line "$OUTPUT")
    n=$(bump "$ATTEMPTS/$name")
    if (( n >= MAX_ATTEMPTS )); then
        dead[$name]=1
        error "droplet $name failed (exit $code): ${why:-no output} (attempt $n of $MAX_ATTEMPTS): abandoned, no more attempts at boot. To try again: $RETRY"
    else
        held[$name]=1
        error "droplet $name failed (exit $code): ${why:-no output} (attempt $n of $MAX_ATTEMPTS): trying again at the next boot"
    fi
done

stop_if_asked
if (( updates_pending )); then
    pending_count
fi
if (( pending_hold )); then
    # The droplets set aside are not in this plan: no marker, whatever else.
    info "the droplets set aside for pending system updates are tried again at the next boot (boot $pending_n of $MAX_RUN_ATTEMPTS with updates pending after the update): no marker written, applied in this run ${applied[*]:-none}"
elif (( ${#held[@]} == 0 )); then
    if (( pending_max )); then
        pending_give_up
    fi
    done_marker
    gone=()
    for name in "${order[@]}"; do
        [[ -z ${dead[$name]:-} ]] || gone+=("$name")
    done
    skipped=()
    for name in "${order[@]}"; do
        [[ -z ${na[$name]:-} ]] || skipped+=("$name")
    done
    if (( ${#gone[@]} == 0 && ${#skipped[@]} == 0 )); then
        info "droplets applied in this run: ${applied[*]}"
    else
        info "nothing left to try: applied in this run ${applied[*]:-none}; abandoned ${gone[*]:-none}; not applicable ${skipped[*]:-none}"
    fi
fi
(( failures == 0 )) || exit 1
