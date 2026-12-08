#!/usr/bin/env bash
# Static checks of the first-boot unit of hyprnux-droplet, of the
# PKGBUILD lines that install it and of the paths its script shares with the
# unit and the engine. It only reads files: bash and grep, no systemd, no
# docker, safe to run anywhere. One FAIL line per problem, one ok line per
# group of checks, a non-zero exit when anything failed.
#
#   tests/units/test-units.sh
set -euo pipefail

PKG=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
SD=$PKG/systemd
UNIT=$SD/hyprnux-droplet-firstboot.service
SCRIPT=$PKG/firstboot/firstboot.sh
# The recipe is in the hyprnux-packages repository (folder hyprnux-droplet):
# PKGBUILD=<path> checks it; without it the checks of the recipe are skipped,
# with one line on stderr.
PKGBUILD=${PKGBUILD:-$PKG/PKGBUILD}
have_recipe=0
[[ -f $PKGBUILD ]] && have_recipe=1
fail=0
mark=0

bad() { echo "FAIL - $1"; fail=$((fail + 1)); }
# group <name>: prints ok when no check since the last group failed.
group() {
    if (( fail == mark )); then echo "ok   - $1"; fi
    mark=$fail
}
# active <file>: the lines that are not comments or empty.
active() { grep -vE '^[[:space:]]*([#;]|$)' "$1" || true; }
# has <file> <line>: the file holds exactly that active line.
has() { active "$1" | grep -qxF -- "$2"; }
need() { has "$1" "$2" || bad "$(basename "$1"): missing '$2'"; }

# --- when it runs ---
for line in \
    'Type=oneshot' \
    'ExecStart=/usr/lib/hyprnux-droplet/firstboot' \
    'ConditionPathExists=/etc/hyprnux/.first-boot-done' \
    'ConditionPathExists=!/var/lib/hyprnux/droplets/firstboot-done' \
    'ConditionPathExists=!/run/archiso' \
    'Wants=network-online.target' \
    'WantedBy=multi-user.target'; do
    need "$UNIT" "$line"
done
after=$(active "$UNIT" | sed -n 's/^After=//p' | tr ' ' '\n')
for unit in network-online.target hyprnux-firstboot-arm.service sysinit.target basic.target; do
    grep -qxF "$unit" <<< "$after" || bad "the unit is not ordered after $unit"
done
group "the unit runs once the first boot is done, with the network, never in the live ISO"

# --- nothing waits for it, nothing restarts it ---
need "$UNIT" 'DefaultDependencies=no'
if active "$UNIT" | grep -E '^Before=' | grep -vxF 'Before=shutdown.target' | grep -q .; then
    bad "the unit orders itself before something other than shutdown.target"
fi
if active "$UNIT" | grep -qE '^(Restart|RemainAfterExit)='; then
    bad "the unit restarts itself or stays active: a counted failure must end the boot's run"
fi
if compgen -G "$SD/*.path" > /dev/null || compgen -G "$SD/*.timer" > /dev/null; then
    bad "a .path or .timer unit starts the service again (systemd.path(5): restarted as soon as it stops)"
fi
need "$UNIT" 'TimeoutStartSec=infinity'
group "the login screen never waits for it, no unit restarts it, no time limit cuts pacman"

# --- a stop never cuts pacman in the middle of a package ---
need "$UNIT" 'KillMode=mixed'
need "$UNIT" 'KillSignal=SIGINT'
stop=$(active "$UNIT" | sed -n 's/^TimeoutStopSec=//p')
case $stop in
    *min) (( ${stop%min} >= 10 )) || bad "TimeoutStopSec=$stop is too short for a transaction" ;;
    *) bad "TimeoutStopSec is not set in minutes (got '${stop:-nothing}')" ;;
esac
if active "$UNIT" | grep -qE '^IOSchedulingClass='; then
    bad "the unit sets an I/O scheduling class: idle I/O stretches the half-updated window"
fi
group "a stop sends SIGINT to the script alone and waits for the transaction, with the normal I/O class"

# --- the package installs and enables it ---
if (( have_recipe )); then
grep -qF 'install -Dm755 firstboot/firstboot.sh "$pkgdir/usr/lib/hyprnux-droplet/firstboot"' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the script as /usr/lib/hyprnux-droplet/firstboot (755)"
grep -qF 'install -Dm644 systemd/hyprnux-droplet-firstboot.service \' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the unit"
grep -qF '"$pkgdir/usr/lib/systemd/system/hyprnux-droplet-firstboot.service"' "$PKGBUILD" \
    || bad "the PKGBUILD installs the unit elsewhere than usr/lib/systemd/system"
grep -qF 'ln -s ../hyprnux-droplet-firstboot.service \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/multi-user.target.wants/hyprnux-droplet-firstboot.service"' "$PKGBUILD" \
    || bad "the PKGBUILD does not ship the unit's link in multi-user.target.wants"
grep -qF 'install -Dm644 systemd/hyprnux-firstboot-droplet.conf \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/hyprnux-firstboot.service.d/50-hyprnux-droplet.conf"' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the drop-in on hyprnux-firstboot.service"
grep -qE "^    depends=\(.*'jq'.*'systemd'.*'procps-ng'" "$PKGBUILD" \
    || bad "hyprnux-droplet does not depend on jq, systemd and procps-ng (pgrep), which the script and the unit need"
group "the package installs the script, the unit and its link"
fi

# --- one set of paths ---
grep -qxF 'STATE_DIR="$ROOT/var/lib/hyprnux/droplets"' "$SCRIPT" \
    || bad "the script's state folder is not /var/lib/hyprnux/droplets"
grep -qF 'const DEFAULT_CACHE_DIR: &str = "/var/lib/hyprnux/droplets";' "$PKG/core/src/repo/config.rs" \
    || bad "the engine's folder under /var/lib is no longer /var/lib/hyprnux/droplets"
if (( have_recipe )); then
grep -qF 'install -dm755 "$pkgdir/var/lib/hyprnux/droplets"' "$PKGBUILD" \
    || bad "the package no longer makes /var/lib/hyprnux/droplets"
fi
grep -qxF 'DONE="$STATE_DIR/firstboot-done"' "$SCRIPT" \
    || bad "the script's marker is not the one the unit's condition names"
grep -qxF 'LIVE="$ROOT/run/archiso"' "$SCRIPT" \
    || bad "the script's live check is not the one the unit's condition names"
grep -qF 'pub const STATE_FILE: &str = "/etc/hyprnux/droplets/state.yaml";' "$PKG/core/src/engine/state.rs" \
    && grep -qF '/etc/hyprnux/droplets/state.yaml' "$SCRIPT" \
    || bad "the script does not name the engine's state file as the engine does"
group "the script, the unit and the engine name the same paths"

# --- the script reads before it changes anything ---
plan_at=$(grep -n 'hyprnux-droplet install --dry-run --json' "$SCRIPT" | grep -v '^[0-9]*:#' | head -n1 | cut -d: -f1)
pacman_at=$(grep -n 'pacman -S' "$SCRIPT" | grep -v '^[0-9]*:[[:space:]]*#' | head -n1 | cut -d: -f1)
if [[ -z $plan_at || -z $pacman_at ]] || (( plan_at >= pacman_at )); then
    bad "the script does not read the plan before it starts pacman (plan line ${plan_at:-none}, pacman line ${pacman_at:-none})"
fi
if grep -vE '^[[:space:]]*#' "$SCRIPT" | grep -qE -- '-dd|--overwrite|-Rdd|--nodeps'; then
    bad "the script passes pacman an option that skips its checks"
fi
grep -qxF 'MAX_ATTEMPTS=3' "$SCRIPT" || bad "the script does not stop after three failed attempts"
grep -vE '^[[:space:]]*#' "$SCRIPT" | grep -qF 'hyprnux-droplet install --only "$name"' \
    || bad "the script does not apply the droplets one by one (install --only)"
if grep -vE '^[[:space:]]*#' "$SCRIPT" | grep -qE 'hyprnux-droplet install([[:space:]]*$|[[:space:]]*;|[[:space:]]*\))'; then
    bad "the script runs a whole install, where one droplet's failure stops the others"
fi
grep -qF 'n=$(bump "$ATTEMPTS/$name")' "$SCRIPT" || bad "the script does not count the attempts per droplet"
# Every pacman transaction and every install runs under the inhibitor: a
# command line that starts with pacman or the install is one that skipped it.
grep -qF -- '--what=shutdown --mode=block --who=hyprnux-droplet' "$SCRIPT" \
    || bad "the script takes no blocking shutdown inhibitor"
if grep -F -- '--what=shutdown:' "$SCRIPT" | grep -q .; then
    bad "the script blocks more than the shutdown (sleep suspends pacman, it does not cut it)"
fi
if grep -E '^[[:space:]]*(pacman -S|hyprnux-droplet install --only)' "$SCRIPT" | grep -q .; then
    bad "a pacman transaction or an install in the script runs outside the inhibitor"
fi
grep -qF 'inhibit "$@" 2>&1 | tee -i' "$SCRIPT" || bad "the pacman steps do not go through the inhibitor"
if grep -vE '^[[:space:]]*#' "$SCRIPT" | grep -E '\btee\b' | grep -vqE 'tee -i '; then
    bad "a pipeline of the script uses tee without -i: a stray SIGINT would break pacman's pipe"
fi
grep -qF "trap 'stop_requested=1' INT TERM" "$SCRIPT" || bad "the script does not trap INT and TERM to stop between the steps"
grep -qF 'arrêt demandé, reprise au prochain démarrage' "$SCRIPT" || bad "the script has no journal line for a stop request"
grep -qF 'pacman -S --needed --noconfirm archlinux-keyring hyprnux-keyring' "$SCRIPT" \
    || bad "the script does not update the keyrings before the system update"
grep -qxF 'MAX_RUN_ATTEMPTS=5' "$SCRIPT" || bad "the script's bound on boots that fail before any droplet is not five"
grep -qE '^EXIT_KERNEL_SERIES_NOT_COVERED=[0-9]+$' "$SCRIPT" || bad "the script has no named constant for the kernel-series exit code"
group "the script reads the plan first, keeps pacman's checks, holds the inhibitor, applies each droplet on its own and gives up on one after three failures"

# --- the end of the assistant starts it in the same boot ---
DROPIN=$SD/hyprnux-firstboot-droplet.conf
need "$DROPIN" '[Unit]'
need "$DROPIN" 'OnSuccess=hyprnux-droplet-firstboot.service'
if active "$DROPIN" | grep -vxF -e '[Unit]' -e 'OnSuccess=hyprnux-droplet-firstboot.service' | grep -q .; then
    bad "the drop-in on hyprnux-firstboot.service sets more than OnSuccess= (OnSuccessJobMode= must stay fail)"
fi
group "the drop-in starts the unit when the assistant ends, and nothing else"

# --- the console fallback of the assistant starts it too ---
CONSOLE=$SD/hyprnux-firstboot-console-droplet.conf
need "$CONSOLE" '[Unit]'
need "$CONSOLE" 'OnSuccess=hyprnux-droplet-firstboot.service'
if active "$CONSOLE" | grep -vxF -e '[Unit]' -e 'OnSuccess=hyprnux-droplet-firstboot.service' | grep -q .; then
    bad "the drop-in on hyprnux-firstboot-console.service sets more than OnSuccess="
fi
if (( have_recipe )); then
grep -qF 'install -Dm644 systemd/hyprnux-firstboot-console-droplet.conf \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/hyprnux-firstboot-console.service.d/50-hyprnux-droplet.conf"' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the drop-in on hyprnux-firstboot-console.service"
fi
group "the console fallback of the assistant starts the unit in the same boot too"

# --- the resume unit finishes a cut run before the first-boot unit ---
RESUME=$SD/hyprnux-droplet-resume.service
for line in \
    'Type=oneshot' \
    'DefaultDependencies=no' \
    'After=local-fs.target' \
    'Before=hyprnux-droplet-firstboot.service' \
    'Conflicts=shutdown.target' \
    'Before=shutdown.target' \
    'ConditionPathExists=/etc/hyprnux/droplets/journal.yaml' \
    'ExecStart=/usr/bin/hyprnux-droplet resume' \
    'Environment=PATH=/usr/bin LC_ALL=C' \
    'WantedBy=multi-user.target'; do
    need "$RESUME" "$line"
done
if active "$RESUME" | grep -E '^Before=' \
    | grep -vxF -e 'Before=hyprnux-droplet-firstboot.service' -e 'Before=shutdown.target' | grep -q .; then
    bad "the resume unit orders itself before something other than the first-boot unit and shutdown.target"
fi
if active "$RESUME" | grep -qE '^(Restart|RemainAfterExit)='; then
    bad "the resume unit restarts itself or stays active: a failed replay must show as failed and end"
fi
need "$RESUME" 'KillMode=mixed'
need "$RESUME" 'KillSignal=SIGINT'
grep -qF 'pub const JOURNAL_FILE: &str = "/etc/hyprnux/droplets/journal.yaml";' "$PKG/core/src/engine/journal.rs" \
    || bad "the resume unit's condition is not the engine's journal file"
if (( have_recipe )); then
grep -qF 'install -Dm644 systemd/hyprnux-droplet-resume.service \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/hyprnux-droplet-resume.service"' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the resume unit in usr/lib/systemd/system"
grep -qF 'ln -s ../hyprnux-droplet-resume.service \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/multi-user.target.wants/hyprnux-droplet-resume.service"' "$PKGBUILD" \
    || bad "the PKGBUILD does not ship the resume unit's link in multi-user.target.wants"
fi
group "the resume unit replays the journal a cut left, at boot, before the first-boot unit, and never restarts"

# --- the folder of the operation file is made at every boot ---
TMPFILES=$PKG/tmpfiles.d/hyprnux-droplet.conf
if [[ $(active "$TMPFILES") != 'd /run/hyprnux-droplet 0755 root root -' ]]; then
    bad "hyprnux-droplet.conf (tmpfiles.d) must hold exactly the line 'd /run/hyprnux-droplet 0755 root root -'"
fi
grep -qF 'pub const OPERATION_DIR: &str = "/run/hyprnux-droplet";' "$PKG/core/src/engine/operation.rs" \
    || bad "the tmpfiles.d folder is not the engine's OPERATION_DIR"
if (( have_recipe )); then
grep -qF 'install -Dm644 tmpfiles.d/hyprnux-droplet.conf "$pkgdir/usr/lib/tmpfiles.d/hyprnux-droplet.conf"' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the tmpfiles.d rule in usr/lib/tmpfiles.d"
fi
group "tmpfiles.d makes the folder of the operation file, the one the engine writes in"

(( have_recipe )) || echo "skipped: hyprnux-packages/hyprnux-droplet/PKGBUILD is only in the Hyprnux meta repository" >&2
exit $(( fail > 0 ))
