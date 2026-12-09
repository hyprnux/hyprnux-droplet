#!/usr/bin/env bash
# The first-boot script (firstboot/firstboot.sh) against doubles of
# pacman and hyprnux-droplet put first in PATH, under a throwaway root
# (FIRSTBOOT_ROOT). No network, no root, no pacman, no build: bash, jq and
# coreutils. One ok or FAIL line per check, a non-zero exit when anything
# failed. The throwaway folder is made by mktemp (TMPDIR moves it).
#
#   tests/firstboot/test-firstboot.sh
set -uo pipefail

PKG=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
SCRIPT=$PKG/firstboot/firstboot.sh
WORK=$(mktemp -d)
trap 'rm -rf "${WORK:?}"' EXIT

passed=0 failed=0
ok() { passed=$((passed + 1)); echo "ok   - $1"; }
bad() { failed=$((failed + 1)); echo "FAIL - $1"; }
check() { # name, then a command that must succeed
    local name=$1
    shift
    if "$@"; then ok "$name"; else bad "$name"; fi
}

# The doubles: each call is one line of $WORK/calls; what they answer comes
# from FAKE_* variables. The engine double keeps the droplets it applied in
# $WORK/applied, leaves them out of its plan, refuses a droplet whose
# requirement is not applied, fails the droplets named in FAKE_FAIL the way
# pacman does when a package is missing, answers with the exit code of the
# provisional "kernel series not covered" to those in FAKE_NA, and "installs"
# a DKMS package for those in FAKE_DKMS. The plan is FAKE_PLAN, or
# FAKE_PLAN_AFTER once pacman -Su ran. FAKE_SIGNAL=su or a droplet name
# sends SIGINT to the script in the middle of that pacman -Su or install,
# which then ends the way it was told to (FAKE_SU_RC, FAKE_FAIL). The pacman double answers -Q from
# $WORK/pq, which -Su changes the kernel line of when FAKE_SU_KERNEL=1.
# systemd-inhibit logs what it holds in $WORK/inhibit and runs the command;
# FAKE_NO_INHIBIT=1 makes it fail. systemctl logs its calls, except the start
# of a unit of the catalogue: those go to $WORK/catalog, where every plan read
# of the engine double also leaves a line, so that the order of the starts
# and the reads is checked apart and the sequences of calls compared by the
# other checks stay what they were. FAKE_CATALOG_RC is the exit code of that
# start and FAKE_CATALOG_HANG=1 makes it hang past the script's time limit.
BIN=$WORK/bin
mkdir -p "$BIN"
cat > "$BIN/pacman" << 'EOF'
#!/bin/bash
case "$1" in
    -Q) cat "$FAKE_PQ"; exit 0 ;;
esac
echo "pacman $*" >> "$FAKE_CALLS"
# FAKE_LOCK_AFTER=<step>: db.lck appears once that step ends.
lockit() { if [[ ${FAKE_LOCK_AFTER:-} == "$1" ]]; then : > "$FAKE_LOCK"; fi; }
case "$1" in
    -Sy)
        if [[ ${FAKE_SIGNAL:-} == sy ]]; then kill -INT "$FAKE_SIGNAL_PID"; /usr/bin/sleep 0.2; fi
        if (( ${FAKE_SY_RC:-0} != 0 )); then
            [[ -z ${FAKE_SY_OUT:-} ]] || echo "$FAKE_SY_OUT" >&2
            exit "$FAKE_SY_RC"
        fi
        lockit sy
        exit 0 ;;
    -S)
        if [[ ${FAKE_SIGNAL:-} == key ]]; then kill -INT "$FAKE_SIGNAL_PID"; /usr/bin/sleep 0.2; fi
        if (( ${FAKE_KEY_RC:-0} != 0 )); then
            [[ -z ${FAKE_KEY_OUT:-} ]] || echo "$FAKE_KEY_OUT" >&2
            exit "$FAKE_KEY_RC"
        fi
        lockit key
        exit 0 ;;
    -Su)
        # A stop request (SIGINT to the script) in the middle of the call.
        if [[ ${FAKE_SIGNAL:-} == su ]]; then kill -INT "$FAKE_SIGNAL_PID"; /usr/bin/sleep 0.2; fi
        if (( ${FAKE_SU_RC:-0} != 0 )); then
            echo "${FAKE_SU_OUT:-error: failed to commit transaction (conflicting files)}" >&2
            exit "$FAKE_SU_RC"
        fi
        touch "$FAKE_SU_DONE"
        lockit su
        if [[ ${FAKE_SU_KERNEL:-} == 1 ]]; then sed -i 's/^linux .*/linux 7.3.5-1/' "$FAKE_PQ"; fi
        exit 0 ;;
esac
exit 99
EOF
cat > "$BIN/hyprnux-droplet" << 'EOF'
#!/bin/bash
echo "hyprnux-droplet $*" >> "$FAKE_CALLS"
touch "$FAKE_APPLIED"
plan() {
    if [[ -e $FAKE_SU_DONE && -n ${FAKE_PLAN_AFTER:-} ]]; then printf '%s\n' "$FAKE_PLAN_AFTER"; else printf '%s\n' "$FAKE_PLAN"; fi
}
if [[ "$*" == "install --dry-run --json" ]]; then
    echo plan >> "${FAKE_CATALOG:-/dev/null}"
    (( ${FAKE_PLAN_RC:-0} == 0 )) || exit "$FAKE_PLAN_RC"
    if [[ -s $FAKE_APPLIED ]]; then
        jq --rawfile done "$FAKE_APPLIED" \
            '.apply |= map(select(.name as $n | ($done | split("\n") | index($n)) | not))' \
            <<< "$(plan)"
    else
        plan
    fi
    exit 0
fi
if [[ $1 == install && $2 == --only && $# -eq 3 ]]; then
    name=$3
    for req in $(jq -r --arg n "$name" '.apply[] | select(.name == $n) | .requires[]' <<< "$(plan)"); do
        if ! grep -qx "$req" "$FAKE_APPLIED"; then
            echo "Error: droplet '$name' requires $req, not applied yet: nothing is installed" >&2
            exit 1
        fi
    done
    if [[ ${FAKE_SIGNAL:-} == "$name" ]]; then kill -INT "$FAKE_SIGNAL_PID"; /usr/bin/sleep 0.2; fi
    if [[ ${FAKE_OFFLINE_ON:-} == "$name" ]]; then
        echo "error: failed retrieving file 'x.pkg.tar.zst' from m.example : Could not resolve host: m.example" >&2
        # The engine's own summary, capital E, after pacman's lines.
        echo "Error: droplet '$name' failed and was rolled back: pacman -S failed (exit 1): added packages are removed" >&2
        exit 1
    fi
    if [[ " ${FAKE_NA:-} " == *" $name "* ]]; then
        echo "Error: droplet '$name' has no driver for the installed kernel series: nothing is installed" >&2
        exit "$FAKE_NA_CODE"
    fi
    if [[ " ${FAKE_FAIL:-} " == *" $name "* ]]; then
        echo "Installing 1 droplet(s)..."
        echo "error: target not found: $name-firmware"
        msg="Error: droplet '$name' failed and was rolled back: pacman -S failed (0 applied before it)"
        # Like the engine: colours unless NO_COLOR is set (FAKE_COLOUR_ALWAYS
        # makes it ignore NO_COLOR, to test the script's own filtering).
        if [[ -z ${NO_COLOR:-} || ${FAKE_COLOUR_ALWAYS:-} == 1 ]]; then
            printf '\033[31m%s\033[0m\n' "$msg" >&2
        else
            printf '%s\n' "$msg" >&2
        fi
        exit 1
    fi
    echo "$name" >> "$FAKE_APPLIED"
    if [[ " ${FAKE_DKMS:-} " == *" $name "* ]]; then echo "hyprnux-camera-dkms 1.0-1" >> "$FAKE_PQ"; fi
    echo "  ✓ $name"
    exit 0
fi
exit 99
EOF
cat > "$BIN/systemd-inhibit" << 'EOF'
#!/bin/bash
[[ ${FAKE_NO_INHIBIT:-} != 1 ]] || exit 1
echo "$*" >> "$FAKE_INHIBIT"
while [[ ${1:-} == --* ]]; do shift; done
exec "$@"
EOF
cat > "$BIN/systemctl" << 'EOF'
#!/bin/bash
if [[ $1 == start && $2 == hyprnux-droplet-catalog-* ]]; then
    echo "$2" >> "$FAKE_CATALOG"
    if [[ -n ${FAKE_CATALOG_HANG:-} ]]; then exec /usr/bin/sleep 30; fi
    exit "${FAKE_CATALOG_RC:-0}"
fi
echo "systemctl $*" >> "$FAKE_CALLS"
EOF
# pgrep: a pacman runs while FAKE_PACMAN_RUNNING=1 and the lock is there.
# The process table is a folder of the tests (FIRSTBOOT_PROC): a process
# holds the lock when its fd folder has a link to it (hold_lock).
# sleep: never sleeps, logs its argument; FAKE_LOCK_FREE_AFTER=n frees the
# lock at the n-th call (the running pacman ended).
cat > "$BIN/pgrep" << 'EOF'
#!/bin/bash
[[ ${FAKE_PACMAN_RUNNING:-} == 1 && -e $FAKE_LOCK ]]
EOF
cat > "$BIN/sleep" << 'EOF'
#!/bin/bash
echo "$*" >> "$FAKE_SLEEPS"
if [[ ${FAKE_SIGNAL:-} == lock ]]; then kill -INT "$FAKE_SIGNAL_PID"; /usr/bin/sleep 0.2; fi
if [[ -n ${FAKE_LOCK_FREE_AFTER:-} ]] && (( $(wc -l < "$FAKE_SLEEPS") >= FAKE_LOCK_FREE_AFTER )); then rm -f "$FAKE_LOCK"; fi
EOF
chmod 755 "$BIN/pgrep" "$BIN/sleep" "$BIN/pacman" "$BIN/hyprnux-droplet" "$BIN/systemd-inhibit" "$BIN/systemctl"

# The code the script treats as "kernel series not covered", whatever its
# provisional value.
NA_CODE=$(sed -n 's/^EXIT_KERNEL_SERIES_NOT_COVERED=\([0-9][0-9]*\)$/\1/p' "$SCRIPT")
WHY='--why=Hyprnux installe les pilotes de votre matériel'
OFFLINE_OUT="error: failed retrieving file 'core.db' from repo.hyprnux.org : Could not resolve host: repo.hyprnux.org"

PLAN_NONE='{"selected": [], "apply": [], "already_applied": []}'
PLAN_TWO='{"apply": [{"name": "camera-ipu6", "requires": []}, {"name": "camera-ov08x40-cvs", "requires": []}]}'
PLAN_THREE='{"apply": [{"name": "camera-ipu6", "requires": []}, {"name": "camera-ov08x40-cvs", "requires": []}, {"name": "camera-hm1092-ir", "requires": ["camera-ipu6"]}]}'
# The face/colour case, in the engine's order (required first): the face
# droplet, the one that requires it, then the colour camera, independent.
PLAN_CAM='{"apply": [{"name": "camera-face", "requires": []}, {"name": "camera-face-gaze", "requires": ["camera-face"]}, {"name": "camera-colour", "requires": []}]}'
STATE=var/lib/hyprnux/droplets
PLAN_READ="hyprnux-droplet install --dry-run --json"
SY="pacman -Sy --noconfirm"
SU="pacman -Su --noconfirm"
LOCK=var/lib/pacman/db.lck
KEY="pacman -S --needed --noconfirm archlinux-keyring hyprnux-keyring"
# The units of the catalogue, as the script starts them, and a plan read as
# the engine double logs it in $WORK/catalog.
CAT_FETCH=hyprnux-droplet-catalog-fetch.service
CAT_ADMIT=hyprnux-droplet-catalog-admit.service

# fresh: a new root, no call yet, every FAKE_* answer back to success.
fresh() {
    ROOT=$WORK/root
    rm -rf "$ROOT"
    mkdir -p "$ROOT/var/lib/pacman"
    : > "$WORK/calls"
    : > "$WORK/applied"
    : > "$WORK/inhibit"
    : > "$WORK/catalog"
    chmod -R u+rwx "$WORK/proc" 2> /dev/null
    rm -rf "$WORK/proc"
    mkdir -p "$WORK/proc/1/fd" "$WORK/proc/self-like/fd"
    ln -s /dev/null "$WORK/proc/1/fd/0"
    printf 'bash 5.2-1\nlinux 7.3.4-1\n' > "$WORK/pq"
    rm -f "$WORK/su-done"
    rm -f "$WORK/sleeps"
    : > "$WORK/sleeps"
    unset FAKE_KEY_RC FAKE_KEY_OUT FAKE_SU_OUT FAKE_SIGNAL FAKE_OFFLINE_ON FAKE_PACMAN_RUNNING FAKE_LOCK_FREE_AFTER FAKE_LOCK_AFTER \
        FIRSTBOOT_LOCK_WAIT FIRSTBOOT_LOCK_STEP FIRSTBOOT_CATALOG_WAIT FAKE_CATALOG_RC FAKE_CATALOG_HANG
    unset FAKE_SY_RC FAKE_SY_OUT FAKE_SU_RC FAKE_SU_KERNEL FAKE_PLAN_RC FAKE_PLAN_AFTER FAKE_FAIL FAKE_NA FAKE_DKMS \
        FAKE_NO_INHIBIT FAKE_COLOUR_ALWAYS
    FAKE_PLAN=$PLAN_TWO
}
# run: the script once; its output in $WORK/out, its status in $rc; the
# calls of this run only. NO_COLOR is unset on purpose: the script sets it.
# Only the doubles are in PATH ahead of /usr/bin: no real pacman is started.
run() {
    : > "$WORK/calls"
    : > "$WORK/catalog"
    (
        unset NO_COLOR
        export FIRSTBOOT_ROOT=$ROOT FAKE_CALLS=$WORK/calls FAKE_PLAN
        export FAKE_PLAN_AFTER=${FAKE_PLAN_AFTER:-} FAKE_APPLIED=$WORK/applied FAKE_FAIL=${FAKE_FAIL:-}
        export FAKE_NA=${FAKE_NA:-} FAKE_NA_CODE=$NA_CODE FAKE_DKMS=${FAKE_DKMS:-}
        export FAKE_PQ=$WORK/pq FAKE_SU_DONE=$WORK/su-done FAKE_SU_KERNEL=${FAKE_SU_KERNEL:-}
        export FAKE_INHIBIT=$WORK/inhibit FAKE_NO_INHIBIT=${FAKE_NO_INHIBIT:-}
        export FAKE_COLOUR_ALWAYS=${FAKE_COLOUR_ALWAYS:-}
        export FAKE_SY_RC=${FAKE_SY_RC:-0} FAKE_SY_OUT=${FAKE_SY_OUT:-} FAKE_SU_RC=${FAKE_SU_RC:-0}
        export FAKE_PLAN_RC=${FAKE_PLAN_RC:-0}
        export FAKE_KEY_RC=${FAKE_KEY_RC:-0} FAKE_KEY_OUT=${FAKE_KEY_OUT:-} FAKE_SU_OUT=${FAKE_SU_OUT:-}
        export FAKE_SIGNAL=${FAKE_SIGNAL:-} FAKE_SIGNAL_PID=$BASHPID FAKE_OFFLINE_ON=${FAKE_OFFLINE_ON:-}
        export FAKE_PACMAN_RUNNING=${FAKE_PACMAN_RUNNING:-} FAKE_LOCK=$ROOT/$LOCK FAKE_SLEEPS=$WORK/sleeps
        export FAKE_LOCK_FREE_AFTER=${FAKE_LOCK_FREE_AFTER:-} FAKE_LOCK_AFTER=${FAKE_LOCK_AFTER:-}
        export FIRSTBOOT_PROC=$WORK/proc FIRSTBOOT_LOCK_WAIT=${FIRSTBOOT_LOCK_WAIT:-}
        export FIRSTBOOT_LOCK_STEP=${FIRSTBOOT_LOCK_STEP:-}
        export FAKE_CATALOG=$WORK/catalog FAKE_CATALOG_RC=${FAKE_CATALOG_RC:-0}
        export FAKE_CATALOG_HANG=${FAKE_CATALOG_HANG:-} FIRSTBOOT_CATALOG_WAIT=${FIRSTBOOT_CATALOG_WAIT:-}
        PATH="$BIN:/usr/bin"
        exec bash "$SCRIPT" "$@"
    ) > "$WORK/out" 2>&1
    rc=$?
}
# hold_lock: a process (not pacman) keeps db.lck open.
hold_lock() {
    mkdir -p "$WORK/proc/4242/fd"
    ln -sf "$ROOT/$LOCK" "$WORK/proc/4242/fd/3"
}
calls() { paste -sd'|' "$WORK/calls"; }
catalog() { paste -sd'|' "$WORK/catalog"; }
applied() { paste -sd' ' "$WORK/applied"; }
done_written() { [[ -e $ROOT/$STATE/firstboot-done ]]; }
no_done() { ! done_written; }
called() { grep -qxF -- "$1" "$WORK/calls"; }
not_called() { ! called "$1"; }
no_pacman_call() { ! grep -q '^pacman' "$WORK/calls"; }
once() { [[ $(grep -cxF -- "$1" "$WORK/calls") == 1 ]]; }
attempts_are() { [[ "$(cat "$ROOT/$STATE/firstboot-attempts/$1" 2>/dev/null)" == "$2" ]]; }
no_attempts() { [[ ! -e $ROOT/$STATE/firstboot-attempts/$1 ]]; }
says() { grep -qF -- "$1" "$WORK/out"; }
says_not() { ! says "$1"; }
# held <command>: the inhibitor held that exact command, with the options
# and the reason the script gives.
held_for() { grep -qxF -- "--what=shutdown --mode=block --who=hyprnux-droplet $WHY $1" "$WORK/inhibit"; }
reboot_flag() { [[ -e $ROOT/run/reboot-required ]]; }
no_reboot_flag() { ! reboot_flag; }
reboot_pkgs_are() { [[ "$(paste -sd' ' "$ROOT/run/reboot-required.pkgs" 2>/dev/null)" == "$1" ]]; }

check "the provisional exit code is read from the script and is none the CLI uses" \
    test -n "$NA_CODE" -a "$NA_CODE" -gt 2 -a "$NA_CODE" -lt 126

echo "-- live system --"
fresh
mkdir -p "$ROOT/run/archiso"
run
check "live: exit 0" test "$rc" -eq 0
check "live: nothing started" test -z "$(calls)"
check "live: no marker" no_done
check "live: says so" says "live system"

echo "-- no droplet matches: marker at once, no update, no inhibitor --"
fresh
FAKE_PLAN=$PLAN_NONE
run
check "none: exit 0" test "$rc" -eq 0
check "none: only the read-only plan, pacman never started" test "$(calls)" == "$PLAN_READ"
check "none: no pacman call at all" no_pacman_call
check "none: systemd-inhibit never called, not even to probe" test ! -s "$WORK/inhibit"
check "none: marker written" done_written
check "none: a clear journal line" says "<6>no droplet to apply on this machine: marker written, nothing changed, pacman not started"
check "none: no counter, no restart flag" test ! -e "$ROOT/$STATE/firstboot-attempts"
run
check "none, next boot: nothing started" test -z "$(calls)"
# The case above has no "updates_pending" key, as the engine writes none
# when nothing waits for updates: it is the check that an empty first plan
# alone still writes the marker at once and never starts pacman.

echo "-- updates pending at the first read: the update comes before the verdict --"
PENDING_NONE='{"selected": [], "apply": [], "already_applied": [], "blocked": [{"name": "camera-ipu6", "reasons": []}], "updates_pending": true}'
PLAN_ONE='{"apply": [{"name": "camera-ipu6", "requires": []}]}'
fresh
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PLAN_ONE
run
check "pending, empty plan: exit 0" test "$rc" -eq 0
check "pending, empty plan: plan, -Sy, keyrings, -Su, the plan again, then the install" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ipu6"
check "pending, empty plan: says the plan is read again after the update" says "<6>system updates are pending, so nothing can be planned yet: the plan is read again after the update"
check "pending, empty plan: no early marker line" says_not "marker written"
check "pending, empty plan: the droplet of the second plan is applied" test "$(applied)" == "camera-ipu6"
check "pending, empty plan: the update ran under the inhibitor" held_for "$SU"
check "pending, empty plan: marker written at the end" done_written
check "pending, empty plan: names the droplet" says "droplets applied in this run: camera-ipu6"

# The marker comes only at the end: with the update failing, none is written
# and the boot is counted as one without a droplet tried.
fresh
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PLAN_ONE
FAKE_SU_RC=1
run
check "pending, -Su fails: exit 1" test "$rc" -eq 1
check "pending, -Su fails: plan, -Sy, keyrings, -Su, nothing more" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU"
check "pending, -Su fails: no marker" no_done
check "pending, -Su fails: counted as a boot without a droplet tried" attempts_are .run 1

# Every droplet of the first plan abandoned, updates pending: the update
# runs, and the droplet that the update brings is applied.
fresh
mkdir -p "$ROOT/$STATE/firstboot-attempts"
echo 3 > "$ROOT/$STATE/firstboot-attempts/camera-ipu6"
FAKE_PLAN='{"apply": [{"name": "camera-ipu6", "requires": []}], "updates_pending": true}'
FAKE_PLAN_AFTER=$PLAN_TWO
run
check "pending, all abandoned: exit 0" test "$rc" -eq 0
check "pending, all abandoned: the update runs, then only the other droplet is installed" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ov08x40-cvs"
check "pending, all abandoned: no early marker line" says_not "marker written"
check "pending, all abandoned: marker written at the end" done_written

# The key false (the engine never writes it, the script reads it as absent):
# an empty plan still ends at once.
fresh
FAKE_PLAN='{"selected": [], "apply": [], "already_applied": [], "updates_pending": false}'
run
check "key false, empty plan: only the read-only plan, pacman never started" test "$(calls)" == "$PLAN_READ"
check "key false, empty plan: marker written at once" done_written

echo "-- updates still pending after the update: the droplets set aside are tried again, no marker --"
PENDING_ONE='{"apply": [{"name": "camera-ipu6", "requires": []}], "updates_pending": true}'
PENDING_LINE="<6>the droplets set aside for pending system updates are tried again at the next boot"
STILL_LINE="<3>system updates are still pending after the update, so the droplets set aside for them cannot be planned: they are tried again at the next boot"
GIVE_UP_LINE="<4>system updates are still pending after the update at 5 boots in a row: the droplets set aside for pending system updates are no longer tried at boot. To try again: sudo /usr/lib/hyprnux-droplet/firstboot --retry"

# (a) The second plan is empty and says updates are pending: nothing can be
# proved, the run fails, no marker.
fresh
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PENDING_NONE
run
check "still pending, empty plan: exit 1" test "$rc" -eq 1
check "still pending, empty plan: the update ran, the plan was read again, no install" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ"
check "still pending, empty plan: no marker" no_done
check "still pending, empty plan: counted in .pending" attempts_are .pending 1
check "still pending, empty plan: the update succeeded, so .run is not set" no_attempts .run
check "still pending, empty plan: says it and that the droplets are tried again" says "$STILL_LINE (boot 1 of 5)"
check "still pending, empty plan: no marker line, no 'nothing more to do'" says_not "nothing more to do"
# The next boot starts again (the marker is absent): the count goes up.
rm -f "$WORK/su-done"
run
check "still pending, second boot: exit 1" test "$rc" -eq 1
check "still pending, second boot: the whole sequence runs again" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ"
check "still pending, second boot: counted again" attempts_are .pending 2
check "still pending, second boot: no marker" no_done

# (a2) Every droplet of the second plan abandoned, updates still pending:
# the same.
fresh
mkdir -p "$ROOT/$STATE/firstboot-attempts"
echo 3 > "$ROOT/$STATE/firstboot-attempts/camera-ipu6"
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PENDING_ONE
run
check "still pending, all abandoned: exit 1" test "$rc" -eq 1
check "still pending, all abandoned: no install" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ"
check "still pending, all abandoned: no marker" no_done
check "still pending, all abandoned: counted in .pending" attempts_are .pending 1

# (b) The second plan lists a droplet and says updates are pending: the
# droplet is applied, the marker waits for the droplets set aside.
fresh
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PENDING_ONE
run
check "still pending, one droplet: exit 0" test "$rc" -eq 0
check "still pending, one droplet: the droplet is installed" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ipu6"
check "still pending, one droplet: applied" test "$(applied)" == "camera-ipu6"
check "still pending, one droplet: no marker" no_done
check "still pending, one droplet: counted in .pending" attempts_are .pending 1
check "still pending, one droplet: says the set-aside droplets are tried again" says "$PENDING_LINE (boot 1 of 5 with updates pending after the update): no marker written, applied in this run camera-ipu6"
check "still pending, one droplet: no 'droplets applied' marker line" says_not "droplets applied in this run"
rm -f "$WORK/su-done"
run
check "still pending, one droplet, next boot: the droplet is not applied twice" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ"
check "still pending, one droplet, next boot: exit 1 (nothing to try, still pending)" test "$rc" -eq 1
check "still pending, one droplet, next boot: counted again" attempts_are .pending 2

# (b2) The droplet fails and updates are pending: exit 1, no marker, the
# droplet's own count and the pending count both go up.
fresh
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PENDING_ONE
FAKE_FAIL=camera-ipu6
run
check "still pending, droplet fails: exit 1" test "$rc" -eq 1
check "still pending, droplet fails: no marker" no_done
check "still pending, droplet fails: the droplet's own count" attempts_are camera-ipu6 1
check "still pending, droplet fails: counted in .pending" attempts_are .pending 1

# (c) The fifth boot in a row: the script gives up on the droplets set aside.
fresh
mkdir -p "$ROOT/$STATE/firstboot-attempts"
echo 4 > "$ROOT/$STATE/firstboot-attempts/.pending"
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PENDING_NONE
run
check "still pending, fifth boot: exit 0" test "$rc" -eq 0
check "still pending, fifth boot: marker written" done_written
check "still pending, fifth boot: the warning, with the way to try again" says "$GIVE_UP_LINE"
check "still pending, fifth boot: no install" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ"
check "still pending, fifth boot: the count says 5" attempts_are .pending 5
check "still pending, fifth boot: the failure line is not said" says_not "$STILL_LINE"
run
check "after the fifth boot: nothing started again" test -z "$(calls)"
check "after the fifth boot: already done" says "already done"

fresh
mkdir -p "$ROOT/$STATE/firstboot-attempts"
echo 4 > "$ROOT/$STATE/firstboot-attempts/.pending"
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PENDING_ONE
run
check "still pending, fifth boot, one droplet: exit 0" test "$rc" -eq 0
check "still pending, fifth boot, one droplet: applied" test "$(applied)" == "camera-ipu6"
check "still pending, fifth boot, one droplet: marker written" done_written
check "still pending, fifth boot, one droplet: the warning" says "$GIVE_UP_LINE"
check "still pending, fifth boot, one droplet: the set-aside line is not said" says_not "$PENDING_LINE"

# The same, boot after boot from a clean state: four boots without a marker,
# the fifth gives up.
fresh
FAKE_PLAN=$PENDING_NONE
FAKE_PLAN_AFTER=$PENDING_NONE
for i in 1 2 3 4; do
    rm -f "$WORK/su-done"
    run
    check "five pending boots, boot $i: exit 1, no marker, counted $i" test "$rc" -eq 1 -a ! -e "$ROOT/$STATE/firstboot-done" -a "$(cat "$ROOT/$STATE/firstboot-attempts/.pending")" == "$i"
done
rm -f "$WORK/su-done"
run
check "five pending boots, boot 5: exit 0, marker written" test "$rc" -eq 0 -a -e "$ROOT/$STATE/firstboot-done"

# (d) A later boot whose second plan no longer says updates are pending: the
# count is removed and the marker is written as before.
for after in "$PLAN_NONE" "$PLAN_ONE"; do
    fresh
    mkdir -p "$ROOT/$STATE/firstboot-attempts"
    echo 3 > "$ROOT/$STATE/firstboot-attempts/.pending"
    FAKE_PLAN=$PENDING_NONE
    FAKE_PLAN_AFTER=$after
    run
    check "pending cleared (${after:0:20}): exit 0" test "$rc" -eq 0
    check "pending cleared (${after:0:20}): the .pending count is removed" no_attempts .pending
    check "pending cleared (${after:0:20}): marker written" done_written
    check "pending cleared (${after:0:20}): no warning, no failure line" test -z "$(grep -E 'still pending|set aside' "$WORK/out")"
done

# (e) --retry clears the count with the others.
fresh
mkdir -p "$ROOT/$STATE/firstboot-attempts"
echo 3 > "$ROOT/$STATE/firstboot-attempts/.pending"
run --retry
check "--retry: exit 0" test "$rc" -eq 0
check "--retry: clears the .pending count" no_attempts .pending
check "--retry: starts the unit" test "$(calls)" == "systemctl start hyprnux-droplet-firstboot.service"

echo "-- offline: no repository reachable --"
fresh
FAKE_SY_RC=1
FAKE_SY_OUT=$OFFLINE_OUT
run
check "offline: exit 0" test "$rc" -eq 0
check "offline: plan, then pacman -Sy only" test "$(calls)" == "$PLAN_READ|$SY"
check "offline: no marker" no_done
check "offline: no attempt counted" no_attempts .run
check "offline: a warning line for the journal" says "<4>the package repositories cannot be reached"

echo "-- pacman -Sy fails for another reason than offline: counted --"
for out in \
    "error: failed to update core (invalid or corrupted database (PGP signature))" \
    "error: database 'extra' is not valid (invalid or corrupted database (PGP signature))" \
    "error: could not open file /var/lib/pacman/sync/core.db: Unrecognized archive format" \
    "error: failed retrieving file 'core.db' from m.example : The requested URL returned error: 404
error: failed to synchronize all databases (invalid or corrupted database (PGP signature))" \
    ""; do
    fresh
    FAKE_SY_RC=1
    FAKE_SY_OUT=$out
    run
    check "-Sy '${out:0:48}': exit 1" test "$rc" -eq 1
    check "-Sy '${out:0:48}': counted as a boot without a droplet" attempts_are .run 1
    check "-Sy '${out:0:48}': no marker" no_done
    check "-Sy '${out:0:48}': no droplet installed" test -z "$(grep -F -- '--only' "$WORK/calls")"
    check "-Sy '${out:0:48}': no -Su" not_called "$SU"
    check "-Sy '${out:0:48}': not said to be offline" says_not "cannot be reached"
    check "-Sy '${out:0:48}': names pacman -Sy and the exit code" says "(pacman -Sy, exit 1"
    check "-Sy '${out:0:48}': no droplet attempt consumed" no_attempts camera-ipu6
done
fresh
FAKE_SY_RC=1
FAKE_SY_OUT="error: failed retrieving file 'core.db' from repo.hyprnux.org : Could not resolve host: repo.hyprnux.org"
run
check "offline reads the same words as the failures above, and is not counted" no_attempts .run

echo "-- success --"
fresh
run
check "success: exit 0" test "$rc" -eq 0
check "success: plan, -Sy, -Su, the plan again, then one install per droplet, in order" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ipu6|hyprnux-droplet install --only camera-ov08x40-cvs"
check "success: marker written" done_written
check "success: names the droplets" says "droplets applied in this run: camera-ipu6 camera-ov08x40-cvs"
check "success: the engine's own lines reach the journal" says "✓ camera-ipu6"
check "success: no restart asked, no flag" no_reboot_flag
check "success: no restart line" says_not "restart the computer"
run
check "after success: exit 0" test "$rc" -eq 0
check "after success: nothing started again" test -z "$(calls)"

echo "-- every pacman call and every install runs under a blocking inhibitor --"
fresh
run
check "inhibit: -Sy held" held_for "$SY"
check "inhibit: -Su held" held_for "$SU"
check "inhibit: the first install held" held_for "hyprnux-droplet install --only camera-ipu6"
check "inhibit: the second install held" held_for "hyprnux-droplet install --only camera-ov08x40-cvs"
check "inhibit: the keyring step held" held_for "$KEY"
check "inhibit: nothing else is held but the probe (the plan is read only)" test "$(grep -vc ' true$' "$WORK/inhibit")" -eq 5
check "inhibit: every transaction call went through it" test "$(grep -cE '^pacman -S|--only' "$WORK/calls")" -eq 5
check "inhibit: shutdown only, sleep is not blocked" test -z "$(grep -F 'sleep' "$WORK/inhibit")"
check "inhibit: it blocks (refuses), it does not delay" test -z "$(grep -v -- '--mode=block' "$WORK/inhibit")"
check "inhibit: the plan reads are not held" test -z "$(grep -F -- '--dry-run' "$WORK/inhibit")"
check "inhibit: the reason is in French, as asked" grep -qF -- "$WHY" "$WORK/inhibit"
fresh
FAKE_NO_INHIBIT=1
run
check "no logind: still exit 0" test "$rc" -eq 0
check "no logind: the droplets are applied without it" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "no logind: a warning says so" says "<4>no shutdown inhibitor"
check "no logind: nothing was held" test ! -s "$WORK/inhibit"

echo "-- the plan is read again after the update --"
fresh
FAKE_PLAN=$PLAN_TWO
FAKE_PLAN_AFTER=$PLAN_NONE
run
check "the update leaves nothing to apply: exit 0" test "$rc" -eq 0
check "the update leaves nothing to apply: no install, the plan read before and after -Su" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ"
check "the update leaves nothing to apply: marker written" done_written
check "the update leaves nothing to apply: says so" says "no droplet to apply on this machine, after the update either"
fresh
FAKE_PLAN=$PLAN_TWO
FAKE_PLAN_AFTER=$PLAN_TWO
run
check "a plan that stays the same: the plan read before and after -Su" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ipu6|hyprnux-droplet install --only camera-ov08x40-cvs"
fresh
FAKE_PLAN=$PLAN_TWO
FAKE_PLAN_AFTER=$PLAN_THREE
run
check "new droplet after -Su: applied too" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs camera-hm1092-ir"
check "new droplet after -Su: the journal lists the new plan" says "after the update, 3 droplet(s) to try"
fresh
FAKE_PLAN=$PLAN_THREE
FAKE_PLAN_AFTER='{"apply": [{"name": "camera-ov08x40-cvs", "requires": []}]}'
run
check "droplet gone after -Su: not asked for, no failure" test "$(applied)" == "camera-ov08x40-cvs"
check "droplet gone after -Su: exit 0" test "$rc" -eq 0
fresh
FAKE_PLAN=$PLAN_CAM
FAKE_PLAN_AFTER=$PLAN_CAM
mkdir -p "$ROOT/$STATE/firstboot-attempts"
echo 3 > "$ROOT/$STATE/firstboot-attempts/camera-face"
run
check "abandoned droplet stays abandoned in the plan read again" not_called "hyprnux-droplet install --only camera-face"
check "abandoned: its dependant skipped" not_called "hyprnux-droplet install --only camera-face-gaze"
check "abandoned: the colour camera still goes" called "hyprnux-droplet install --only camera-colour"
check "abandoned: said once only" test "$(grep -c 'droplet camera-face: abandoned' "$WORK/out")" -eq 1

echo "-- the kernel or a DKMS package changed: restart required --"
fresh
FAKE_SU_KERNEL=1
run
check "kernel updated: exit 0" test "$rc" -eq 0
check "kernel updated: the flag is written" reboot_flag
check "kernel updated: it names the kernel" reboot_pkgs_are "linux"
check "kernel updated: the journal asks for a restart and names the flag" says "<4>restart the computer to load the new kernel and the camera drivers (changed: linux); flag: /run/reboot-required"
check "kernel updated: the droplets still applied" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
fresh
FAKE_DKMS=camera-ov08x40-cvs
run
check "DKMS package installed: the flag is written" reboot_flag
check "DKMS package installed: it names it" reboot_pkgs_are "hyprnux-camera-dkms"
fresh
FAKE_SU_KERNEL=1
FAKE_DKMS=camera-ipu6
run
check "kernel and DKMS: both named" reboot_pkgs_are "hyprnux-camera-dkms linux"
fresh
FAKE_SU_KERNEL=1
FAKE_PLAN_RC=0
FAKE_FAIL=camera-ipu6
run
check "kernel updated, a droplet failed: the restart is asked all the same" says "restart the computer"
fresh
FAKE_SU_KERNEL=1
FAKE_SU_RC=0
FAKE_PLAN=$PLAN_TWO
FAKE_PLAN_AFTER=$PLAN_NONE
run
check "kernel updated, nothing left to apply after it: the restart is asked" reboot_flag

echo "-- a droplet without a driver for this kernel series: not applicable --"
fresh
FAKE_PLAN=$PLAN_CAM
FAKE_NA=camera-face
run
check "na: exit 0, nothing failed" test "$rc" -eq 0
check "na: the droplet was asked once" once "hyprnux-droplet install --only camera-face"
check "na: its dependant never started" not_called "hyprnux-droplet install --only camera-face-gaze"
check "na: the colour camera still goes" test "$(applied)" == "camera-colour"
check "na: nothing counted for it" no_attempts camera-face
check "na: nothing counted for its dependant" no_attempts camera-face-gaze
check "na: a clear journal line" says "<4>droplet camera-face: not applicable, no driver for the installed kernel series"
check "na: the dependant says why" says "<4>droplet camera-face-gaze: not applicable, its prerequisite camera-face has no driver for this kernel series"
check "na: no loop, the marker is written" done_written
check "na: the last line names it" says "not applicable camera-face camera-face-gaze"
run
check "na: the next boot starts nothing" test -z "$(calls)"

echo "-- the face droplet fails: the colour camera still goes --"
fresh
FAKE_PLAN=$PLAN_CAM
FAKE_FAIL=camera-face
run
check "boot 1: exit 1" test "$rc" -eq 1
check "boot 1: pacman -Sy once" once "$SY"
check "boot 1: pacman -Su once" once "$SU"
check "boot 1: the face droplet tried" called "hyprnux-droplet install --only camera-face"
check "boot 1: its dependant never started" not_called "hyprnux-droplet install --only camera-face-gaze"
check "boot 1: the colour camera tried after it" called "hyprnux-droplet install --only camera-colour"
check "boot 1: the colour camera applied" test "$(applied)" == "camera-colour"
check "boot 1: the journal names the droplet, its code and the reason" says "<3>droplet camera-face failed (exit 1): Error: droplet 'camera-face' failed and was rolled back"
check "boot 1: the journal names the skipped droplet and its prerequisite" says "<4>droplet camera-face-gaze: skipped, its prerequisite camera-face failed"
check "boot 1: attempt 1 of 3" says "(attempt 1 of 3): trying again at the next boot"
check "boot 1: counted for the face droplet only" attempts_are camera-face 1
check "boot 1: nothing counted for its dependant" no_attempts camera-face-gaze
check "boot 1: nothing counted for the colour camera" no_attempts camera-colour
check "boot 1: no marker, the face droplet is left to try" no_done
check "boot 1: no colour code in the journal (the engine got NO_COLOR)" says_not $'\033['
run
check "boot 2: exit 1" test "$rc" -eq 1
check "boot 2: the colour camera not installed again" not_called "hyprnux-droplet install --only camera-colour"
check "boot 2: the face droplet tried again" called "hyprnux-droplet install --only camera-face"
check "boot 2: attempt 2" attempts_are camera-face 2
check "boot 2: no marker" no_done
FAKE_COLOUR_ALWAYS=1
run
check "boot 3: exit 1" test "$rc" -eq 1
check "boot 3: attempt 3" attempts_are camera-face 3
check "boot 3: the face droplet abandoned, with the line to try again" says "(attempt 3 of 3): abandoned, no more attempts at boot. To try again: sudo /usr/lib/hyprnux-droplet/firstboot --retry"
check "boot 3: its dependant skipped as abandoned" says "<4>droplet camera-face-gaze: skipped, its prerequisite camera-face was abandoned"
check "boot 3: nothing left to try, marker written" done_written
check "boot 3: says what is applied in this run and what is abandoned" says "nothing left to try: applied in this run none; abandoned camera-face camera-face-gaze"
check "boot 3: the colour camera stays applied" test "$(applied)" == "camera-colour"
check "boot 3: nothing is disabled or undone" test -z "$(grep -E 'disable|undo' "$WORK/calls")"
check "boot 3: even a coloured engine line is stripped from the reason" test -z "$(grep '^<3>droplet' "$WORK/out" | grep -F $'\033[')"
check "boot 3: the colour sed is what did it (the engine ignored NO_COLOR here)" says $'\033[31mError: droplet'
unset FAKE_COLOUR_ALWAYS
run
check "boot 4: exit 0" test "$rc" -eq 0
check "boot 4: nothing started" test -z "$(calls)"
FAKE_FAIL=
run --retry
check "--retry: exit 0" test "$rc" -eq 0
check "--retry: starts the unit" test "$(calls)" == "systemctl start hyprnux-droplet-firstboot.service"
check "--retry: clears the counts" no_attempts camera-face
check "--retry: clears the marker" no_done
run
check "retry by hand: exit 0" test "$rc" -eq 0
check "retry by hand: the face droplet, then its dependant" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-face|hyprnux-droplet install --only camera-face-gaze"
check "retry by hand: all three applied" test "$(applied)" == "camera-colour camera-face camera-face-gaze"
check "retry by hand: marker written" done_written
check "retry by hand: no count left" no_attempts camera-face

echo "-- the dependant goes once its prerequisite succeeds at a later boot --"
fresh
FAKE_PLAN=$PLAN_CAM
FAKE_FAIL=camera-face
run
FAKE_FAIL=
run
check "next boot: exit 0" test "$rc" -eq 0
check "next boot: face then its dependant" test "$(applied)" == "camera-colour camera-face camera-face-gaze"
check "next boot: marker written" done_written
check "next boot: count removed" no_attempts camera-face

echo "-- every droplet left was abandoned before this boot --"
fresh
FAKE_PLAN=$PLAN_CAM
mkdir -p "$ROOT/$STATE/firstboot-attempts"
echo 3 > "$ROOT/$STATE/firstboot-attempts/camera-face"
echo camera-colour > "$WORK/applied"
run
check "abandoned: exit 0" test "$rc" -eq 0
check "abandoned: pacman never started" no_pacman_call
check "abandoned: marker written" done_written
check "abandoned: says so" says "nothing left to try"

echo "-- the system update fails: no droplet is given up, no marker --"
fresh
FAKE_SU_RC=1
run
check "update failure: exit 1" test "$rc" -eq 1
check "update failure: no droplet installed" test -z "$(grep -F -- '--only' "$WORK/calls")"
check "update failure: attempt 1 of the boots without a droplet" attempts_are .run 1
check "update failure: no droplet attempt consumed" no_attempts camera-ipu6
check "update failure: no marker" no_done
check "update failure: the journal carries pacman's error" says "(exit 1: error: failed to commit transaction (conflicting files))"
check "update failure: says it tries again" says "(boot 1 of 5 without a droplet tried): trying again at the next boot"
FAKE_SU_RC=0
run
check "then success: exit 0" test "$rc" -eq 0
check "then success: count removed" no_attempts .run
check "then success: the droplets applied" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "then success: marker written" done_written

echo "-- five boots that fail before any droplet: the script pauses --"
fresh
FAKE_SU_RC=1
for boot in 1 2 3 4; do
    run
    check "boot $boot of 5: exit 1" test "$rc" -eq 1
    check "boot $boot of 5: no marker" no_done
    check "boot $boot of 5: tries again" says "trying again at the next boot"
done
run
check "boot 5 of 5: exit 1" test "$rc" -eq 1
check "boot 5 of 5: counted 5" attempts_are .run 5
check "boot 5 of 5: the pause line, with the way to try again" says "<3>the system update (pacman -Su) failed, no droplet applied (exit 1: error: failed to commit transaction (conflicting files)) (boot 5 of 5 without a droplet tried): paused, nothing runs at the next boots and no droplet is given up. To try again: sudo /usr/lib/hyprnux-droplet/firstboot --retry"
check "boot 5 of 5: no marker, nothing given up" no_done
check "boot 5 of 5: no droplet attempt consumed" no_attempts camera-ipu6
run
check "boot 6: exit 0, paused" test "$rc" -eq 0
check "boot 6: nothing runs, not even the plan" test -z "$(calls)"
check "boot 6: a clear journal line" says "<4>paused: 5 boots in a row failed before any droplet was tried"
check "boot 6: the way to try again" says "To try again: sudo /usr/lib/hyprnux-droplet/firstboot --retry"
check "boot 6: still no marker" no_done
FAKE_SU_RC=0
run --retry
run
check "after --retry: exit 0" test "$rc" -eq 0
check "after --retry: the droplets applied" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "after --retry: marker written" done_written

echo "-- pacman locked: an orphan lock goes, a held one is waited for --"
fresh
: > "$ROOT/$LOCK"
run
check "orphan lock: exit 0" test "$rc" -eq 0
check "orphan lock: removed, with a journal line" says "<4>removed the pacman lock"
check "orphan lock: the lock is gone" test ! -e "$ROOT/$LOCK"
check "orphan lock: the run goes on, as without a lock" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ipu6|hyprnux-droplet install --only camera-ov08x40-cvs"
check "orphan lock: nothing counted" no_attempts .run
check "orphan lock: marker written" done_written
check "orphan lock: no wait" test ! -s "$WORK/sleeps"
fresh
: > "$ROOT/$LOCK"
touch -d '+2 days' "$ROOT/$LOCK"
run
check "orphan lock dated in the future (a clock that jumped): removed all the same" test ! -e "$ROOT/$LOCK"
check "orphan lock dated in the future: the run goes on" done_written
fresh
: > "$ROOT/$LOCK"
touch -d '2001-01-01' "$ROOT/$LOCK"
hold_lock
mkdir -p "$WORK/proc/77/fd"
chmod 000 "$WORK/proc/77/fd"
FIRSTBOOT_LOCK_WAIT=30
FIRSTBOOT_LOCK_STEP=10
run
chmod 755 "$WORK/proc/77/fd"
check "lock kept open by a process that is not pacman: exit 0" test "$rc" -eq 0
check "held lock: left alone, however old" test -e "$ROOT/$LOCK"
check "held lock: waited 30 s in 3 steps of 10 s, then gave up" test "$(paste -sd' ' "$WORK/sleeps")" == "10 10 10"
check "held lock: pacman never started by us" test "$(calls)" == "$PLAN_READ"
check "held lock: nothing counted" no_attempts .run
check "held lock: says it tries again" says "still locked after 30 s"
check "held lock: no marker" no_done
fresh
: > "$ROOT/$LOCK"
hold_lock
FIRSTBOOT_LOCK_WAIT=600
FIRSTBOOT_LOCK_STEP=10
FAKE_LOCK_FREE_AFTER=2
run
check "held, then released: exit 0" test "$rc" -eq 0
check "held, then released: waited twice, in steps of 10 s" test "$(paste -sd' ' "$WORK/sleeps")" == "10 10"
check "held, then released: the run goes on" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
fresh
: > "$ROOT/$LOCK"
touch -d '2001-01-01' "$ROOT/$LOCK"
FAKE_PACMAN_RUNNING=1
FIRSTBOOT_LOCK_WAIT=600
FIRSTBOOT_LOCK_STEP=10
FAKE_LOCK_FREE_AFTER=3
run
check "pacman running, then done: exit 0" test "$rc" -eq 0
check "pacman running: waited in steps of 10 s, never a tight loop" test "$(paste -sd' ' "$WORK/sleeps")" == "10 10 10"
check "pacman running: an old lock is not removed under a running pacman" says_not "removed the pacman lock"
check "pacman running: then the run goes on" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "pacman running: nothing counted" no_attempts .run
check "pacman running: says it waits" says "waiting for it (at most 600 s)"
fresh
: > "$ROOT/$LOCK"
FAKE_PACMAN_RUNNING=1
FIRSTBOOT_LOCK_WAIT=30
FIRSTBOOT_LOCK_STEP=10
for i in 1 2 3 4 5; do run; done
: > "$WORK/sleeps"
run
check "pacman running for ever: exit 0" test "$rc" -eq 0
check "pacman running for ever: waited 30 s then gave up (3 steps)" test "$(grep -c . "$WORK/sleeps")" -eq 3
check "pacman running for ever: pacman never started by us" test "$(calls)" == "$PLAN_READ"
check "pacman running for ever: never counted, even after six boots" no_attempts .run
check "pacman running for ever: not paused" says_not "paused"
check "pacman running for ever: no marker" no_done
check "pacman running for ever: the lock is not touched" test -e "$ROOT/$LOCK"
check "pacman running for ever: says it tries again" says "still locked after 30 s"

echo "-- the lock is looked at before EVERY pacman step and install --"
# A lock that appears after the first steps (the lock is made by the -Sy
# double, as another pacman would at that moment).
fresh
FAKE_LOCK_AFTER=sy
FIRSTBOOT_LOCK_WAIT=30
FIRSTBOOT_LOCK_STEP=10
hold_lock
run
check "lock after -Sy, held: the keyring step is not started" test "$(calls)" == "$PLAN_READ|$SY"
check "lock after -Sy, held: waited, then nothing counted" no_attempts .run
check "lock after -Sy, held: says it tries again" says "still locked after 30 s"
fresh
FAKE_LOCK_AFTER=key
FIRSTBOOT_LOCK_WAIT=30
FIRSTBOOT_LOCK_STEP=10
hold_lock
run
check "lock after the keyrings, held: -Su is not started" test "$(calls)" == "$PLAN_READ|$SY|$KEY"
fresh
FAKE_LOCK_AFTER=su
FIRSTBOOT_LOCK_WAIT=30
FIRSTBOOT_LOCK_STEP=10
hold_lock
run
check "lock after -Su, held: the first install is not started" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ"
check "lock after -Su, held: nothing counted" no_attempts camera-ipu6
fresh
FAKE_LOCK_AFTER=su
run
check "lock after -Su, orphan: removed before the installs, which then go" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "lock after -Su, orphan: the journal says so" says "removed the pacman lock"
echo "-- --retry also removes an orphan lock, and only an orphan --"
fresh
: > "$ROOT/$LOCK"
run --retry
check "--retry orphan lock: starts the unit" test "$(calls)" == "systemctl start hyprnux-droplet-firstboot.service"
check "--retry orphan lock: removed" test ! -e "$ROOT/$LOCK"
check "--retry orphan lock: says so" says "removed the pacman lock"
fresh
: > "$ROOT/$LOCK"
hold_lock
run --retry
check "--retry with the lock held: left alone" test -e "$ROOT/$LOCK"
fresh
: > "$ROOT/$LOCK"
FAKE_PACMAN_RUNNING=1
run --retry
check "--retry with a pacman running: lock left alone" test -e "$ROOT/$LOCK"

echo "-- the keyrings are updated before the system --"
fresh
run
check "keyring: -Sy, then the keyrings, then -Su, in that order" test "$(calls | cut -d'|' -f2-4)" == "$SY|$KEY|$SU"
check "keyring: the Hyprnux keyring is the package that exists, not the settings one" test "$KEY" == "pacman -S --needed --noconfirm archlinux-keyring hyprnux-keyring"
fresh
FAKE_KEY_RC=1
FAKE_KEY_OUT="error: archlinux-keyring: signature from \"X\" is unknown trust"
run
check "keyring fails (not offline): exit 1" test "$rc" -eq 1
check "keyring fails: counted as a boot without a droplet" attempts_are .run 1
check "keyring fails: no -Su, no install" test "$(calls)" == "$PLAN_READ|$SY|$KEY"
check "keyring fails: no marker" no_done
check "keyring fails: no droplet attempt consumed" no_attempts camera-ipu6
check "keyring fails: names the step and the exit code" says "the keyring update (pacman -S archlinux-keyring hyprnux-keyring) failed, no droplet applied (exit 1"
fresh
FAKE_KEY_RC=1
FAKE_KEY_OUT="error: failed retrieving file 'archlinux-keyring-20260101-1-any.pkg.tar.zst' from m.example : Could not resolve host: m.example"
run
check "keyring offline (the word keyring is in the file name): exit 0" test "$rc" -eq 0
check "keyring offline: nothing counted" no_attempts .run
check "keyring offline: stops there" test "$(calls)" == "$PLAN_READ|$SY|$KEY"
check "keyring offline: a warning line" says "<4>the package repositories cannot be reached (offline?): the keyrings were not updated"
check "keyring offline: no marker" no_done

echo "-- offline in -Su or in a droplet's install: nothing counted --"
fresh
FAKE_SU_RC=1
FAKE_SU_OUT=$OFFLINE_OUT
run
check "-Su offline: exit 0" test "$rc" -eq 0
check "-Su offline: nothing counted" no_attempts .run
check "-Su offline: no install, no second plan read" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU"
check "-Su offline: a warning line" says "<4>the package repositories cannot be reached (offline?): the system update stopped"
check "-Su offline: no marker" no_done
fresh
FAKE_SU_RC=1
FAKE_SU_OUT="error: failed retrieving file 'linux-7.3.5-1-x86_64.pkg.tar.zst' from m.example : The requested URL returned error: 404
error: failed to commit transaction (invalid or corrupted package (PGP signature))"
run
check "-Su signature failure: still counted" attempts_are .run 1
fresh
FAKE_OFFLINE_ON=camera-ipu6
run
check "install offline: exit 0" test "$rc" -eq 0
check "install offline: no attempt counted for the droplet" no_attempts camera-ipu6
check "install offline: the next droplet is not started" not_called "hyprnux-droplet install --only camera-ov08x40-cvs"
check "install offline: no marker" no_done
check "install offline: a warning line" says "<4>the package repositories cannot be reached (offline?): droplet camera-ipu6 was not installed"
check "install offline: nothing counted for the run either" no_attempts .run
FAKE_OFFLINE_ON=
run
check "install offline, then online: both applied" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "install offline, then online: marker written" done_written

echo "-- offline is strict: one error line that is not the network's is a failure --"
DEAD="error: failed retrieving file 'linux-7.3.5-1-x86_64.pkg.tar.zst' from m.example : Could not resolve host: m.example"
for out in \
    "$DEAD
error: failed to commit transaction (conflicting files)" \
    "$DEAD
error: target not found: hyprnux-camera-dkms" \
    "$DEAD
error: failed to prepare transaction (could not satisfy dependencies)" \
    "$DEAD
error: failed to commit transaction (not enough free disk space)" \
    "$DEAD
error: failed to update extra (invalid or corrupted database (PGP signature))" \
    "error: failed to commit transaction (conflicting files)"; do
    fresh
    FAKE_SU_RC=1
    FAKE_SU_OUT=$out
    run
    check "dead mirror then '${out##*$'\n'}' in -Su: counted as a failed boot" attempts_are .run 1
    check "dead mirror then '${out##*$'\n'}' in -Su: exit 1, no offline counter" test "$rc" -eq 1 -a ! -e "$ROOT/$STATE/firstboot-attempts/.offline"
done
fresh
FAKE_SY_RC=1
FAKE_SY_OUT="$DEAD
error: target not found: core"
run
check "dead mirror then another error in -Sy: counted" attempts_are .run 1
for out in \
    "$DEAD
error: failed to retrieve some files
error: failed to commit transaction (download library error)" \
    "error: failed retrieving file 'core.db' from m.example : Connection timed out after 10001 milliseconds
error: failed to synchronize all databases (unexpected error)" \
    "error: failed retrieving file 'extra.db' from m.example : Resolving timed out after 10000 milliseconds
error: failed to update extra (download library error)
error: failed to synchronize all databases (download library error)" \
    "error: failed retrieving file 'a.db' from m.example : Could not resolve host: m.example
warning: too bad
:: Synchronizing package databases...
error: failed to synchronize all databases"; do
    fresh
    FAKE_SY_RC=1
    FAKE_SY_OUT=$out
    run
    check "network lines and their summaries only ('${out:7:30}'): offline, nothing counted" test "$rc" -eq 0 -a ! -e "$ROOT/$STATE/firstboot-attempts/.run"
done
fresh
FAKE_SY_RC=1
FAKE_SY_OUT="error: failed to synchronize all databases (unexpected error)"
run
check "a summary line with no failed download is not offline" attempts_are .run 1
fresh
FAKE_SY_RC=1
FAKE_SY_OUT="warning: nothing to say"
run
check "no error line at all is not offline" attempts_are .run 1

echo "-- the exact words of pacman 7 for a name that does not resolve, and a refused connection --"
for out in \
    "error: failed retrieving file 'core.db' from hyprnux-test.invalid : Could not resolve host: hyprnux-test.invalid
warning: fatal error from hyprnux-test.invalid, skipping for the remainder of this transaction
error: failed to synchronize all databases (invalid url for server)" \
    "error: failed retrieving file 'core.db' from 127.0.0.1:9 : Failed to connect to 127.0.0.1:9 after 0 ms: Could not connect to server
error: failed to synchronize all databases (download library error)" \
    "error: failed retrieving file 'x.pkg.tar.zst' from hyprnux-test.invalid : Could not resolve host: hyprnux-test.invalid
error: failed to commit transaction (invalid url for server)" \
    "error: failed retrieving file 'x.pkg.tar.zst' from hyprnux-test.invalid : Could not resolve host: hyprnux-test.invalid
error: failed to retrieve some files (invalid url for server)"; do
    fresh
    FAKE_SY_RC=1
    FAKE_SY_OUT=$out
    run
    check "-Sy '${out:42:40}...${out: -34}': offline, nothing counted" test "$rc" -eq 0 -a ! -e "$ROOT/$STATE/firstboot-attempts/.run"
    check "-Sy '${out:42:40}...${out: -34}': counted as an offline boot" attempts_are .offline 1
done

echo "-- a droplet named run or offline never takes a counter of the script --"
fresh
FAKE_PLAN='{"apply": [{"name": "run", "requires": []}, {"name": "offline", "requires": []}]}'
FAKE_FAIL="run offline"
run
check "droplets run and offline failed: their own counts" test "$(cat "$ROOT/$STATE/firstboot-attempts/run")" == 1 -a "$(cat "$ROOT/$STATE/firstboot-attempts/offline")" == 1
check "droplets run and offline: the script's counters are other files" test ! -e "$ROOT/$STATE/firstboot-attempts/.run" -a ! -e "$ROOT/$STATE/firstboot-attempts/.offline"
FAKE_FAIL=
FAKE_SY_RC=1
FAKE_SY_OUT=$OFFLINE_OUT
run
check "then an offline boot: the droplets' counts are not touched" test "$(cat "$ROOT/$STATE/firstboot-attempts/run")" == 1 -a "$(cat "$ROOT/$STATE/firstboot-attempts/offline")" == 1
check "then an offline boot: the offline counter is its own" attempts_are .offline 1

echo "-- boots in a row that end offline: warned from the fifth, never paused --"
fresh
FAKE_SY_RC=1
FAKE_SY_OUT=$OFFLINE_OUT
for boot in 1 2 3 4; do
    run
    check "offline boot $boot: exit 0, counted on its own" test "$rc" -eq 0 -a "$(cat "$ROOT/$STATE/firstboot-attempts/.offline")" == "$boot"
    check "offline boot $boot: no warning about boots in a row yet" says_not "boots in a row"
done
run
check "offline boot 5: the counter says 5" attempts_are .offline 5
check "offline boot 5: a visible warning, with the --retry command" says "<4>offline for 5 boots in a row: still nothing installed. Check the network; to try again at once: sudo /usr/lib/hyprnux-droplet/firstboot --retry"
check "offline boot 5: still exit 0, no marker, not counted as a run failure" test "$rc" -eq 0 -a ! -e "$ROOT/$STATE/firstboot-attempts/.run"
run
check "offline boot 6: the warning again" says "offline for 6 boots in a row"
check "offline boot 6: never paused, the plan and -Sy are tried again" test "$(calls)" == "$PLAN_READ|$SY"
FAKE_SY_RC=0
run
check "back online: the counter is cleared" no_attempts .offline
check "back online: the droplets are applied" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
fresh
FAKE_SY_RC=1
FAKE_SY_OUT=$OFFLINE_OUT
for boot in 1 2 3 4 5; do run; done
run --retry
check "--retry clears the offline counter" no_attempts .offline
run
check "after --retry: counting starts again at 1, no warning" attempts_are .offline 1
check "after --retry: no warning" says_not "boots in a row"
fresh
FAKE_OFFLINE_ON=camera-ipu6
run
run
check "offline in a droplet's install, after -Sy answered: the counter restarts at each boot (a network step succeeded)" attempts_are .offline 1
check "offline in a droplet's install: still no attempt on the droplet" no_attempts camera-ipu6

echo "-- a stop request in -Sy, in the keyrings, and while waiting for the lock --"
fresh
FAKE_SIGNAL=sy
run
check "stop in -Sy: exit 0" test "$rc" -eq 0
check "stop in -Sy: it ended, nothing after it" test "$(calls)" == "$PLAN_READ|$SY"
check "stop in -Sy: the journal line" says "<4>arrêt demandé, reprise au prochain démarrage"
check "stop in -Sy: nothing counted, no marker" test ! -e "$ROOT/$STATE/firstboot-attempts" -a ! -e "$ROOT/$STATE/firstboot-done"
fresh
FAKE_SIGNAL=sy
FAKE_SY_RC=1
FAKE_SY_OUT="error: failed to update core (invalid or corrupted database (PGP signature))"
run
check "stop, then -Sy fails: exit 0, not counted" test "$rc" -eq 0 -a ! -e "$ROOT/$STATE/firstboot-attempts/.run"
fresh
FAKE_SIGNAL=key
run
check "stop in the keyrings: exit 0" test "$rc" -eq 0
check "stop in the keyrings: it ended, -Su never started" test "$(calls)" == "$PLAN_READ|$SY|$KEY"
check "stop in the keyrings: the journal line" says "<4>arrêt demandé, reprise au prochain démarrage"
check "stop in the keyrings: nothing counted, no marker" test ! -e "$ROOT/$STATE/firstboot-attempts" -a ! -e "$ROOT/$STATE/firstboot-done"
fresh
FAKE_SIGNAL=key
FAKE_KEY_RC=1
FAKE_KEY_OUT="error: archlinux-keyring: signature from \"X\" is unknown trust"
run
check "stop, then the keyrings fail: exit 0, not counted" test "$rc" -eq 0 -a ! -e "$ROOT/$STATE/firstboot-attempts/.run"
fresh
: > "$ROOT/$LOCK"
hold_lock
FAKE_SIGNAL=lock
FIRSTBOOT_LOCK_WAIT=600
FIRSTBOOT_LOCK_STEP=10
run
check "stop while waiting for the lock: exit 0" test "$rc" -eq 0
check "stop while waiting for the lock: it waited once, then left (no more steps)" test "$(grep -c . "$WORK/sleeps")" -eq 1
check "stop while waiting for the lock: pacman never started" test "$(calls)" == "$PLAN_READ"
check "stop while waiting for the lock: the journal line" says "<4>arrêt demandé, reprise au prochain démarrage"
check "stop while waiting for the lock: the lock is left, nothing counted" test -e "$ROOT/$LOCK" -a ! -e "$ROOT/$STATE/firstboot-attempts"

echo "-- a stop request (SIGINT to the script): the step ends, nothing more starts --"
fresh
FAKE_SIGNAL=su
run
check "stop in -Su: exit 0" test "$rc" -eq 0
check "stop in -Su: the update was let to finish, nothing after it" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU"
check "stop in -Su: the journal line" says "<4>arrêt demandé, reprise au prochain démarrage"
check "stop in -Su: no marker" no_done
check "stop in -Su: nothing counted" no_attempts .run
check "stop in -Su: no droplet counted" no_attempts camera-ipu6
check "stop in -Su: not reported as a failure" says_not "<3>"
FAKE_SIGNAL=
run
check "after the stop: the next boot goes on and applies everything" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "after the stop: marker written" done_written
fresh
FAKE_SIGNAL=su
FAKE_SU_RC=1
run
check "stop, then -Su fails: exit 0" test "$rc" -eq 0
check "stop, then -Su fails: not counted as a failed boot" no_attempts .run
check "stop, then -Su fails: the journal line, no failure line" says "arrêt demandé, reprise au prochain démarrage"
check "stop, then -Su fails: no failure line" says_not "the system update (pacman -Su) failed"
check "stop, then -Su fails: no marker" no_done
fresh
FAKE_SIGNAL=camera-ipu6
run
check "stop in the first install: exit 0" test "$rc" -eq 0
check "stop in the first install: it kept its real result (applied)" test "$(applied)" == "camera-ipu6"
check "stop in the first install: the second never started" not_called "hyprnux-droplet install --only camera-ov08x40-cvs"
check "stop in the first install: no marker" no_done
check "stop in the first install: nothing counted" no_attempts camera-ipu6
check "stop in the first install: the journal line" says "<4>arrêt demandé, reprise au prochain démarrage"
FAKE_SIGNAL=
run
check "after the stop: the second droplet goes at the next boot" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "after the stop: marker written" done_written
fresh
FAKE_SIGNAL=camera-ipu6
FAKE_FAIL=camera-ipu6
run
check "stop, then the install fails: exit 0" test "$rc" -eq 0
check "stop, then the install fails: no attempt counted" no_attempts camera-ipu6
check "stop, then the install fails: no failure line" says_not "<3>droplet"
check "stop, then the install fails: the second never started" not_called "hyprnux-droplet install --only camera-ov08x40-cvs"
check "stop, then the install fails: no marker" no_done
fresh
FAKE_SIGNAL=camera-ov08x40-cvs
run
check "stop in the last install: exit 0" test "$rc" -eq 0
check "stop in the last install: applied all the same" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "stop in the last install: no marker written by this run" no_done
FAKE_SIGNAL=
run
check "after it: the next boot has nothing to apply, writes the marker, no pacman" test "$(calls)" == "$PLAN_READ" -a -e "$ROOT/$STATE/firstboot-done"

echo "-- a stop during the wait, the lock gone at the same time: nothing starts --"
fresh
: > "$ROOT/$LOCK"
hold_lock
FAKE_SIGNAL=lock
FAKE_LOCK_FREE_AFTER=1
FIRSTBOOT_LOCK_WAIT=600
FIRSTBOOT_LOCK_STEP=10
run
check "stop, lock released, before a pacman step: exit 0" test "$rc" -eq 0
check "stop, lock released: pacman never started" test "$(calls)" == "$PLAN_READ"
check "stop, lock released: the journal line" says "<4>arrêt demandé, reprise au prochain démarrage"
check "stop, lock released: nothing counted" test ! -e "$ROOT/$STATE/firstboot-attempts"
fresh
FAKE_LOCK_AFTER=su
hold_lock
FAKE_SIGNAL=lock
FAKE_LOCK_FREE_AFTER=1
FIRSTBOOT_LOCK_WAIT=600
FIRSTBOOT_LOCK_STEP=10
run
check "stop, lock released, before an install: exit 0" test "$rc" -eq 0
check "stop, lock released, before an install: no install started" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ"
check "stop, lock released, before an install: nothing counted" no_attempts camera-ipu6

echo "-- plan unreadable --"
fresh
FAKE_PLAN_RC=1
run
check "plan fails: exit 1" test "$rc" -eq 1
check "plan fails: counted" attempts_are .run 1
check "plan fails: pacman never started" no_pacman_call
for bad_plan in 'not json' '{"apply": {}}' '{"apply": [{"requires": []}]}' '{"apply": [{"name": "a b"}]}'; do
    fresh
    FAKE_PLAN=$bad_plan
    run
    check "plan '$bad_plan': exit 1" test "$rc" -eq 1
    check "plan '$bad_plan': pacman never started" no_pacman_call
    check "plan '$bad_plan': no marker" no_done
done

echo "-- the plan names an action: upgrade, downgrade, repair --"
# The script reads `action` only: the command run is the same whatever it is,
# the journal names it. A droplet with no `action` (an older engine) or a
# null one is an install.
PLAN_ACTIONS='{"apply": [{"name": "camera-ipu6", "action": "install", "from_version": null, "requires": []}, {"name": "camera-ov08x40-cvs", "action": "upgrade", "from_version": 2, "requires": []}, {"name": "camera-face", "action": "downgrade", "from_version": 6, "requires": []}, {"name": "camera-colour", "action": "repair", "from_version": 2, "requires": []}]}'
fresh
FAKE_PLAN=$PLAN_ACTIONS
run
check "actions: exit 0" test "$rc" -eq 0
check "actions: one install --only per droplet, in order, the same command whatever the action" test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ipu6|hyprnux-droplet install --only camera-ov08x40-cvs|hyprnux-droplet install --only camera-face|hyprnux-droplet install --only camera-colour"
check "actions: an install is applying" says "droplet camera-ipu6: applying"
check "actions: an upgrade is upgrading" says "droplet camera-ov08x40-cvs: upgrading"
check "actions: a downgrade is downgrading" says "droplet camera-face: downgrading"
check "actions: a repair is repairing" says "droplet camera-colour: repairing"
check "actions: all four applied" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs camera-face camera-colour"
check "actions: marker written" done_written
for plan_without in "$PLAN_TWO" '{"apply": [{"name": "camera-ipu6", "action": null, "requires": []}, {"name": "camera-ov08x40-cvs", "requires": []}]}'; do
    fresh
    FAKE_PLAN=$plan_without
    run
    check "no action: exit 0" test "$rc" -eq 0
    check "no action: both are applying" test "$(grep -c ': applying' "$WORK/out")" -eq 2
    check "no action: none is upgrading, downgrading or repairing" test "$(grep -cE ': (upgrading|downgrading|repairing)' "$WORK/out")" -eq 0
    check "no action: both applied, in order" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
done

echo "-- an upgrade that fails is counted like any droplet: abandoned at the third failure --"
fresh
FAKE_PLAN='{"apply": [{"name": "camera-ov08x40-cvs", "action": "upgrade", "from_version": 2, "requires": []}]}'
FAKE_FAIL=camera-ov08x40-cvs
run
check "upgrade boot 1: exit 1" test "$rc" -eq 1
check "upgrade boot 1: tried, as an upgrade" says "droplet camera-ov08x40-cvs: upgrading"
check "upgrade boot 1: attempt 1 of 3" says "(attempt 1 of 3): trying again at the next boot"
check "upgrade boot 1: counted" attempts_are camera-ov08x40-cvs 1
check "upgrade boot 1: no marker" no_done
run
check "upgrade boot 2: exit 1" test "$rc" -eq 1
check "upgrade boot 2: tried again" once "hyprnux-droplet install --only camera-ov08x40-cvs"
check "upgrade boot 2: attempt 2" attempts_are camera-ov08x40-cvs 2
run
check "upgrade boot 3: exit 1" test "$rc" -eq 1
check "upgrade boot 3: attempt 3" attempts_are camera-ov08x40-cvs 3
check "upgrade boot 3: abandoned, with the line to try again" says "(attempt 3 of 3): abandoned, no more attempts at boot. To try again: sudo /usr/lib/hyprnux-droplet/firstboot --retry"
check "upgrade boot 3: marker written" done_written
check "upgrade boot 3: nothing applied" test -z "$(applied)"
run
check "upgrade boot 4: exit 0" test "$rc" -eq 0
check "upgrade boot 4: nothing started" test -z "$(calls)"

echo "-- an action the script does not know is refused cleanly --"
for bad_action in '"remove"' '"Upgrade"' '"up grade"' '"install; true"'; do
    fresh
    FAKE_PLAN="{\"apply\": [{\"name\": \"camera-ipu6\", \"action\": $bad_action, \"requires\": []}]}"
    run
    check "action $bad_action: exit 1" test "$rc" -eq 1
    check "action $bad_action: says what it refused" says "the plan names an unexpected action for droplet camera-ipu6"
    check "action $bad_action: pacman never started" no_pacman_call
    check "action $bad_action: no install started" test "$(calls)" == "$PLAN_READ"
    check "action $bad_action: no marker" no_done
    check "action $bad_action: counted as a run failure" attempts_are .run 1
    check "action $bad_action: not counted against the droplet" no_attempts camera-ipu6
done
for bad_action in '7' '["upgrade"]' '{"x": 1}'; do
    fresh
    FAKE_PLAN="{\"apply\": [{\"name\": \"camera-ipu6\", \"action\": $bad_action, \"requires\": []}]}"
    run
    check "action $bad_action: exit 1" test "$rc" -eq 1
    check "action $bad_action: the plan is not readable" says "the plan of hyprnux-droplet is not readable"
    check "action $bad_action: pacman never started" no_pacman_call
    check "action $bad_action: no marker" no_done
done

echo "-- the catalogue is asked for before each plan read --"
# Before the first read, and again after the update, the fetch unit then the
# admission unit; the reads and the pacman steps are those of the checks
# above, and the units go to their own log.
fresh
run
check "catalogue: exit 0" test "$rc" -eq 0
check "catalogue: the units are started in order before each of the two plan reads" \
    test "$(catalog)" == "$CAT_FETCH|$CAT_ADMIT|plan|$CAT_FETCH|$CAT_ADMIT|plan"
check "catalogue: the other calls are untouched by it" \
    test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ipu6|hyprnux-droplet install --only camera-ov08x40-cvs"
check "catalogue: nothing is said when both units end well" says_not "the catalogue of droplets"

fresh
FAKE_PLAN=$PLAN_NONE
run
check "catalogue, no droplet: asked once, before the only read, and no pacman" \
    test "$(catalog)" == "$CAT_FETCH|$CAT_ADMIT|plan"
check "catalogue, no droplet: marker written as before" done_written

fresh
mkdir -p "$ROOT/run/archiso"
run
check "catalogue, live system: never asked" test -z "$(catalog)"

fresh
run
check "catalogue, first run done" done_written
run
check "catalogue, already done: never asked" test -z "$(catalog)"

echo "-- a catalogue unit that fails or runs out of time is one warning, nothing more --"
fresh
FAKE_CATALOG_RC=1
run
check "failing units: exit 0" test "$rc" -eq 0
check "failing units: both are started each time, the admission after a failed fetch too" \
    test "$(catalog)" == "$CAT_FETCH|$CAT_ADMIT|plan|$CAT_FETCH|$CAT_ADMIT|plan"
check "failing units: the script goes on exactly as before" \
    test "$(calls)" == "$PLAN_READ|$SY|$KEY|$SU|$PLAN_READ|hyprnux-droplet install --only camera-ipu6|hyprnux-droplet install --only camera-ov08x40-cvs"
check "failing units: the droplets are applied" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "failing units: marker written" done_written
check "failing units: nothing counted" test ! -e "$ROOT/$STATE/firstboot-attempts"
check "failing units: the fetch is one warning line each time" \
    test "$(grep -cF "<4>the catalogue of droplets: $CAT_FETCH did not finish (exit 1), going on" "$WORK/out")" == 2
check "failing units: the admission is one warning line each time" \
    test "$(grep -cF "<4>the catalogue of droplets: $CAT_ADMIT did not finish (exit 1), going on" "$WORK/out")" == 2

fresh
FAKE_CATALOG_HANG=1
FIRSTBOOT_CATALOG_WAIT=1
run
check "units that hang: exit 0" test "$rc" -eq 0
check "units that hang: the script goes on and applies the droplets" test "$(applied)" == "camera-ipu6 camera-ov08x40-cvs"
check "units that hang: marker written" done_written
check "units that hang: says the unit is not waited for any longer" \
    says "<4>the catalogue of droplets: $CAT_FETCH is still running after 1 s, not waited for any longer"
check "units that hang: the admission is tried all the same" \
    says "<4>the catalogue of droplets: $CAT_ADMIT is still running after 1 s, not waited for any longer"
check "units that hang: nothing counted" test ! -e "$ROOT/$STATE/firstboot-attempts"

# A failure of the catalogue changes nothing about the offline rules: the
# plan read still happens, and an offline pacman is still not counted.
fresh
FAKE_CATALOG_RC=1
FAKE_SY_RC=1
FAKE_SY_OUT=$OFFLINE_OUT
run
check "failing units, then offline: exit 0" test "$rc" -eq 0
check "failing units, then offline: nothing counted against a droplet" no_attempts camera-ipu6
check "failing units, then offline: no marker" no_done
check "failing units, then offline: the plan was read after one asking only" \
    test "$(catalog)" == "$CAT_FETCH|$CAT_ADMIT|plan"

echo "== $passed passed, $failed failed =="
(( failed == 0 ))
