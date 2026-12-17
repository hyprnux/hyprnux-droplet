#!/usr/bin/env bash
# Static checks of the first-boot, resume, upgrade and inventory units of
# hyprnux-droplet, of the units, the user and the hook of the catalogue
# fetch, of the PKGBUILD lines that install them and of the paths the
# scripts share with the units and the engine. It only reads files: bash and
# grep, no systemd, no docker, safe to run anywhere. One FAIL line per
# problem, one ok line per group of checks, a non-zero exit when anything
# failed.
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

# --- the upgrade unit brings the applied droplets up to date, at boot only ---
UPGRADE=$SD/hyprnux-droplet-upgrade.service
for line in \
    'Type=oneshot' \
    'ExecStart=/usr/bin/hyprnux-droplet install --upgrade-only' \
    'Environment=PATH=/usr/bin LC_ALL=C' \
    'ConditionPathExists=/var/lib/hyprnux/droplets/firstboot-done' \
    'ConditionPathExists=!/run/archiso' \
    'DefaultDependencies=no' \
    'Wants=network-online.target' \
    'Conflicts=shutdown.target' \
    'Before=shutdown.target' \
    'KillMode=mixed' \
    'KillSignal=SIGINT' \
    'WantedBy=multi-user.target'; do
    need "$UPGRADE" "$line"
done
timeout_upgrade=$(active "$UPGRADE" | sed -n 's/^TimeoutStartSec=//p')
[[ $timeout_upgrade =~ ^[0-9]+(s|min)$ ]] \
    || bad "TimeoutStartSec of the upgrade unit is not a bound (got '${timeout_upgrade:-nothing}')"
for target in graphical.target multi-user.target display-manager.service; do
    active "$UPGRADE" | grep -E '^(Before|RequiredBy|Requires)=' | grep -qF "$target" \
        && bad "the upgrade unit holds $target back"
done
after=$(active "$UPGRADE" | sed -n 's/^After=//p' | tr ' ' '\n')
for unit in network-online.target sysinit.target basic.target \
    hyprnux-droplet-resume.service hyprnux-droplet-firstboot.service; do
    grep -qxF "$unit" <<< "$after" || bad "the upgrade unit is not ordered after $unit"
done
if active "$UPGRADE" | grep -E '^Before=' | grep -vxF 'Before=shutdown.target' | grep -q .; then
    bad "the upgrade unit orders itself before something other than shutdown.target"
fi
if active "$UPGRADE" | grep -qE '^(Restart|RemainAfterExit)='; then
    bad "the upgrade unit restarts itself or stays active: a failed upgrade must show as failed and end"
fi
stop=$(active "$UPGRADE" | sed -n 's/^TimeoutStopSec=//p')
case $stop in
    *min) (( ${stop%min} >= 10 )) || bad "TimeoutStopSec=$stop of the upgrade unit is too short for a transaction" ;;
    *) bad "TimeoutStopSec of the upgrade unit is not set in minutes (got '${stop:-nothing}')" ;;
esac
if active "$UPGRADE" | grep -qE 'pacman|--only|-Sy|-Su'; then
    bad "the upgrade unit runs pacman or one droplet: it only upgrades what is applied, never a system update"
fi
# The first-boot script writes the marker the condition names, and a hook
# would start the unit under pacman's database lock: it has none.
grep -qxF 'DONE="$STATE_DIR/firstboot-done"' "$SCRIPT" \
    || bad "the upgrade unit's marker is not the one the first-boot script writes"
if compgen -G "$PKG/hooks/*upgrade*" > /dev/null \
    || grep -lE 'start.*hyprnux-droplet-upgrade' "$PKG"/hooks/* 2> /dev/null | grep -q .; then
    bad "a pacman hook starts the upgrade unit: it would run under pacman's database lock"
fi
group "the upgrade unit runs at boot once the first boot is done, after the resume and first-boot units, never in the live ISO, and starts no pacman hook"
if (( have_recipe )); then
grep -qF 'install -Dm644 systemd/hyprnux-droplet-upgrade.service \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/hyprnux-droplet-upgrade.service"' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the upgrade unit in usr/lib/systemd/system"
grep -qF 'ln -s ../hyprnux-droplet-upgrade.service \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/multi-user.target.wants/hyprnux-droplet-upgrade.service"' "$PKGBUILD" \
    || bad "the PKGBUILD does not ship the upgrade unit's link in multi-user.target.wants"
group "the package installs the upgrade unit and its link"
fi

# --- the folder of the operation file is made at every boot ---
TMPFILES=$PKG/tmpfiles.d/hyprnux-droplet.conf
if [[ $(active "$TMPFILES") != 'd /run/org.hyprnux.droplet 0755 root root -' ]]; then
    bad "hyprnux-droplet.conf (tmpfiles.d) must hold exactly the line 'd /run/org.hyprnux.droplet 0755 root root -'"
fi
grep -qF 'pub const OPERATION_DIR: &str = "/run/org.hyprnux.droplet";' "$PKG/core/src/engine/operation.rs" \
    || bad "the tmpfiles.d folder is not the engine's OPERATION_DIR"
if (( have_recipe )); then
grep -qF 'install -Dm644 tmpfiles.d/hyprnux-droplet.conf "$pkgdir/usr/lib/tmpfiles.d/hyprnux-droplet.conf"' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the tmpfiles.d rule in usr/lib/tmpfiles.d"
fi
group "tmpfiles.d makes the folder of the operation file, the one the engine writes in"

# --- the inventory the Settings pages read is written at boot, by root ---
INVENTORY=$SD/hyprnux-droplet-inventory.service
for line in \
    'Type=oneshot' \
    'ExecStart=/usr/bin/hyprnux-droplet inventory --write' \
    'Environment=PATH=/usr/bin LC_ALL=C' \
    'After=local-fs.target hyprnux-droplet-resume.service' \
    'WantedBy=multi-user.target' \
    'UMask=0022' \
    'NoNewPrivileges=yes' \
    'ProtectSystem=strict' \
    'ReadWritePaths=/run/org.hyprnux.droplet' \
    'ProtectHome=read-only' \
    'PrivateTmp=yes' \
    'PrivateDevices=yes' \
    'PrivateNetwork=yes' \
    'ProtectKernelLogs=yes' \
    'ProtectControlGroups=yes' \
    'ProtectClock=yes' \
    'CapabilityBoundingSet=' \
    'RestrictAddressFamilies=AF_UNIX' \
    'RestrictNamespaces=yes' \
    'RestrictSUIDSGID=yes' \
    'RestrictRealtime=yes' \
    'LockPersonality=yes' \
    'MemoryDenyWriteExecute=yes' \
    'SystemCallArchitectures=native'; do
    need "$INVENTORY" "$line"
done
group "the inventory unit runs once at boot, as root, after the resume unit, with no network and the Secure Boot unit's hardening"

# The inventory reads /usr/lib/modules, so the unit must not hide it; it only
# writes the one folder, which tmpfiles.d makes, not a runtime folder of its
# own; it never restarts, stays active or waits for anything.
if active "$INVENTORY" | grep -qE '^(ProtectKernelModules|RuntimeDirectory[A-Za-z]*|Restart|RemainAfterExit|User|Group|DynamicUser)='; then
    bad "the inventory unit hides /usr/lib/modules, owns a runtime folder, restarts itself, stays active or runs as someone other than root"
fi
if active "$INVENTORY" | grep -E '^(ReadWritePaths|ReadWriteDirectories)=' | grep -vxF 'ReadWritePaths=/run/org.hyprnux.droplet' | grep -q .; then
    bad "the inventory unit may write somewhere other than /run/org.hyprnux.droplet"
fi
if active "$INVENTORY" | grep -E '^(Before|Requires|RequiredBy|Wants|WantedBy)=' | grep -vxF 'WantedBy=multi-user.target' | grep -q .; then
    bad "the inventory unit orders itself before, or pulls in, something other than multi-user.target"
fi
if active "$INVENTORY" | grep -qE '^Condition'; then
    bad "the inventory unit has a condition: it must run on every boot"
fi
timeout_inventory=$(active "$INVENTORY" | sed -n 's/^TimeoutStartSec=//p')
[[ $timeout_inventory =~ ^[0-9]+(s|min)$ ]] \
    || bad "TimeoutStartSec of the inventory unit is not a bound (got '${timeout_inventory:-nothing}')"
group "the inventory unit keeps /usr/lib/modules readable, writes one folder, owns no runtime folder and never restarts"

# The command, the folder and the file the unit names are the engine's.
grep -qF 'pub const INVENTORY_FILE: &str = "inventory.json";' "$PKG/core/src/engine/operation.rs" \
    || bad "the engine's inventory file is not inventory.json"
grep -qF 'conflicts_with_all = ["droplets_dir", "sysroot"]' "$PKG/cli/src/cli/mod.rs" \
    || bad "the --write flag of inventory is not refused with a read flag in cli/src/cli/mod.rs"
grep -qF 'hide = true, conflicts_with_all' "$PKG/cli/src/cli/mod.rs" \
    || bad "the --write flag of inventory is not hidden from the help"
grep -qF 'check-compat --quiet' "$PKG/hooks/hyprnux-droplet.hook" \
    || bad "the pacman hook no longer runs check-compat, which writes the inventory again"
grep -qxF 'ReadWritePaths=/run/org.hyprnux.droplet' <<< "$(active "$INVENTORY")" \
    && [[ $(active "$TMPFILES" | awk '{print $2}') == /run/org.hyprnux.droplet ]] \
    || bad "the inventory unit writes a folder that tmpfiles.d does not make"
group "the inventory unit runs the engine's own command and writes the folder tmpfiles.d makes"
if (( have_recipe )); then
grep -qF 'install -Dm644 systemd/hyprnux-droplet-inventory.service \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/hyprnux-droplet-inventory.service"' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the inventory unit in usr/lib/systemd/system"
grep -qF 'ln -s ../hyprnux-droplet-inventory.service \' "$PKGBUILD" \
    && grep -qF '"$pkgdir/usr/lib/systemd/system/multi-user.target.wants/hyprnux-droplet-inventory.service"' "$PKGBUILD" \
    || bad "the PKGBUILD does not ship the inventory unit's link in multi-user.target.wants"
group "the package installs the inventory unit and its link"
fi

# --- the catalogue fetch: no privilege, the narrowest unit there is ---
FETCH=$SD/hyprnux-droplet-catalog-fetch.service
ADMIT=$SD/hyprnux-droplet-catalog-admit.service
for line in \
    'Type=oneshot' \
    'User=hyprnux-droplet-fetch' \
    'Group=hyprnux-droplet-fetch' \
    'ExecStart=/usr/bin/hyprnux-droplet catalog fetch' \
    'Environment=PATH=/usr/bin LC_ALL=C' \
    'RuntimeDirectory=hyprnux-droplet-catalog' \
    'RuntimeDirectoryMode=0700' \
    'RuntimeDirectoryPreserve=yes' \
    'ConditionPathExists=/etc/hyprnux/.first-boot-done' \
    'ConditionPathExists=!/run/archiso' \
    'Wants=network-online.target' \
    'After=network-online.target time-sync.target' \
    'OnSuccess=hyprnux-droplet-catalog-admit.service' \
    'OnFailure=hyprnux-droplet-catalog-admit.service' \
    'ProtectSystem=strict' \
    'ProtectHome=yes' \
    'PrivateTmp=yes' \
    'PrivateDevices=yes' \
    'NoNewPrivileges=yes' \
    'CapabilityBoundingSet=' \
    'RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX' \
    'RestrictNamespaces=yes' \
    'SystemCallArchitectures=native' \
    'SystemCallFilter=@system-service' \
    'ProtectKernelTunables=yes' \
    'ProtectKernelModules=yes' \
    'ProtectKernelLogs=yes' \
    'ProtectClock=yes' \
    'ProtectControlGroups=yes' \
    'ProtectHostname=yes' \
    'ProtectProc=invisible' \
    'ProcSubset=pid' \
    'LockPersonality=yes' \
    'MemoryDenyWriteExecute=yes' \
    'RestrictRealtime=yes' \
    'RestrictSUIDSGID=yes' \
    'UMask=0077'; do
    need "$FETCH" "$line"
done
group "the fetch unit runs as its own user, one-shot, with the first-boot unit's conditions and the whole hardening"

# The bounds: a file size above the largest cap of the fetch (the index), a
# memory limit that holds a whole publication in the runtime folder, and a
# start time limit that is not infinity.
fsize=$(active "$FETCH" | sed -n 's/^LimitFSIZE=//p')
case $fsize in
    [0-9]*M) (( ${fsize%M} >= 2 )) || bad "LimitFSIZE=$fsize is not above the index cap of 1 MiB" ;;
    *) bad "LimitFSIZE is not set in MiB (got '${fsize:-nothing}')" ;;
esac
grep -qF 'pub const MAX_INDEX_BYTES: usize = 1 << 20;' "$PKG/core/src/catalog/index.rs" \
    || bad "the index cap the fetch unit's LimitFSIZE was sized for is no longer 1 MiB"
grep -qF 'pub const MAX_STORE_BYTES: u64 = 64 << 20;' "$PKG/core/src/catalog/store.rs" \
    || bad "the publication cap the fetch unit's MemoryMax was sized for is no longer 64 MiB"
memory=$(active "$FETCH" | sed -n 's/^MemoryMax=//p')
case $memory in
    [0-9]*M) (( ${memory%M} >= 128 )) || bad "MemoryMax=$memory cannot hold a publication of 64 MiB and the programs" ;;
    [0-9]*G) ;;
    *) bad "MemoryMax is not bounded in M or G (got '${memory:-nothing}')" ;;
esac
timeout_start=$(active "$FETCH" | sed -n 's/^TimeoutStartSec=//p')
[[ $timeout_start =~ ^[0-9]+(s|min)$ ]] || bad "TimeoutStartSec of the fetch unit is not a bound (got '${timeout_start:-nothing}')"
group "the fetch unit's size, memory and start-time bounds are set and fit the caps of the fetch"

# The runtime folder is the one the admission reads, and the user is the one
# sysusers.d makes.
fetch_dir=$(sed -n 's/^pub const FETCH_DIR: &str = "\(.*\)";$/\1/p' "$PKG/core/src/catalog/admit.rs")
runtime=$(active "$FETCH" | sed -n 's/^RuntimeDirectory=//p')
if [[ -z $fetch_dir || $fetch_dir != "/run/$runtime" ]]; then
    bad "the fetch unit's RuntimeDirectory (/run/${runtime:-nothing}) is not the engine's FETCH_DIR (${fetch_dir:-nothing})"
fi
SYSUSERS=$PKG/sysusers.d/hyprnux-droplet.conf
fetch_user=$(active "$FETCH" | sed -n 's/^User=//p')
if [[ $(active "$SYSUSERS") != 'u hyprnux-droplet-fetch - "Hyprnux droplet catalogue fetch" /var/empty /usr/bin/nologin' ]]; then
    bad "hyprnux-droplet.conf (sysusers.d) must hold exactly the line that makes the fetch user, with no shell and /var/empty as its home"
fi
[[ $(active "$SYSUSERS" | awk '{print $2}') == "$fetch_user" ]] \
    || bad "the sysusers.d user is not the fetch unit's User="
group "the fetch unit's runtime folder is the engine's FETCH_DIR, and its user is made by sysusers.d with no shell"

# Started on demand and not installed: nothing starts it by itself, and the
# unit never restarts or stays active.
for unit_file in "$FETCH" "$ADMIT"; do
    if active "$unit_file" | grep -qE '^\[Install\]|^(Restart|RemainAfterExit)='; then
        bad "$(basename "$unit_file") is installed, restarts itself or stays active"
    fi
done
if compgen -G "$SD/*.timer" > /dev/null; then
    bad "a timer starts a unit: the catalogue is looked for after an update, never by a timer"
fi
group "the catalogue units have no [Install], no restart and no timer"

# --- the catalogue admission: root, but with no network and one capability ---
for line in \
    'Type=oneshot' \
    'ExecStart=/usr/bin/hyprnux-droplet catalog admit' \
    'Environment=PATH=/usr/bin LC_ALL=C' \
    'ConditionPathExists=/etc/hyprnux/.first-boot-done' \
    'ConditionPathExists=!/run/archiso' \
    'CapabilityBoundingSet=CAP_DAC_READ_SEARCH' \
    'PrivateNetwork=yes' \
    'RestrictAddressFamilies=AF_UNIX' \
    'ProtectSystem=strict' \
    'ProtectHome=yes' \
    'PrivateTmp=yes' \
    'PrivateDevices=yes' \
    'NoNewPrivileges=yes' \
    'RestrictNamespaces=yes' \
    'SystemCallArchitectures=native' \
    'SystemCallFilter=@system-service' \
    'ProtectKernelTunables=yes' \
    'ProtectKernelModules=yes' \
    'ProtectKernelLogs=yes' \
    'ProtectClock=yes' \
    'ProtectControlGroups=yes' \
    'ProtectHostname=yes' \
    'ProtectProc=invisible' \
    'ProcSubset=pid' \
    'LockPersonality=yes' \
    'MemoryDenyWriteExecute=yes' \
    'RestrictRealtime=yes' \
    'RestrictSUIDSGID=yes' \
    'UMask=0077'; do
    need "$ADMIT" "$line"
done
if active "$ADMIT" | grep -qE '^(User|Group|DynamicUser)='; then
    bad "the admission unit runs as someone other than root"
fi
if active "$ADMIT" | grep -E '^(AmbientCapabilities|CapabilityBoundingSet)=' | grep -vxF 'CapabilityBoundingSet=CAP_DAC_READ_SEARCH' | grep -q .; then
    bad "the admission unit asks for a capability other than CAP_DAC_READ_SEARCH"
fi
grep -qF 'confirmed by a real run' "$ADMIT" || bad "the admission unit does not say that its capability is yet to be confirmed by a real run"
timeout_admit=$(active "$ADMIT" | sed -n 's/^TimeoutStartSec=//p')
[[ $timeout_admit =~ ^[0-9]+(s|min)$ ]] || bad "TimeoutStartSec of the admission unit is not a bound (got '${timeout_admit:-nothing}')"
group "the admission unit is root with one capability, no network and the same hardening"

# The folders the admission names are the engine's: the store it writes, the
# folder of the operation file and the fetch folder (read only).
store_dir=$(sed -n 's/^pub const STORE_DIR: &str = "\(.*\)";$/\1/p' "$PKG/core/src/catalog/store.rs")
state_dir=$(active "$ADMIT" | sed -n 's/^StateDirectory=//p')
if [[ -z $store_dir || $store_dir != "/var/lib/$state_dir" ]]; then
    bad "the admission unit's StateDirectory (/var/lib/${state_dir:-nothing}) is not the engine's STORE_DIR (${store_dir:-nothing})"
fi
need "$ADMIT" 'ReadWritePaths=-/run/org.hyprnux.droplet'
need "$ADMIT" "ReadOnlyPaths=-$fetch_dir"
group "the admission unit writes the store and the folder of the operation file, and only reads the fetch folder"

# --- the hook that looks for the catalogue after a system update ---
HOOK=$PKG/hooks/hyprnux-droplet-catalog.hook
for line in \
    '[Trigger]' \
    'Operation = Upgrade' \
    'Type = Package' \
    'Target = *' \
    '[Action]' \
    'When = PostTransaction' \
    "Exec = /usr/bin/sh -c '[ -d /run/systemd/system ] || exit 0; exec /usr/bin/systemctl start --no-block hyprnux-droplet-catalog-fetch.service'"; do
    need "$HOOK" "$line"
done
if active "$HOOK" | grep -qE '^Operation = (Install|Remove)$'; then
    bad "the catalogue hook runs for an install or a removal: it looks for the catalogue after an update only"
fi
active "$HOOK" | grep -qE '^Description = .' || bad "the catalogue hook has no description"
group "the hook starts the fetch, without waiting, at the end of a system update only"

# --- the first-boot script asks for the catalogue before each plan read ---
grep -qxF 'CATALOG_UNITS=(hyprnux-droplet-catalog-fetch.service hyprnux-droplet-catalog-admit.service)' "$SCRIPT" \
    || bad "the script does not name the fetch unit and then the admission unit"
for unit_file in "$FETCH" "$ADMIT"; do
    grep -qF "$(basename "$unit_file")" <<< "$(grep -F 'CATALOG_UNITS=(' "$SCRIPT")" \
        || bad "the script does not start $(basename "$unit_file")"
done
grep -qF 'timeout --kill-after=5 "$CATALOG_WAIT" systemctl start "$unit" > /dev/null 2>&1 || code=$?' "$SCRIPT" \
    || bad "the script does not start each catalogue unit under a time limit, with its failure kept from stopping it"
if [[ $(grep -c '^fetch_catalog$' "$SCRIPT") != 2 ]] || [[ $(grep -A1 '^fetch_catalog$' "$SCRIPT" | grep -c '^read_plan$') != 2 ]]; then
    bad "the script does not ask for the catalogue right before each of its two plan reads"
fi
if grep -vE '^[[:space:]]*#' "$SCRIPT" | grep -E 'fetch_catalog|catalog' | grep -E '\b(run_failed|bump|exit [1-9])' | grep -q .; then
    bad "a failed catalogue unit stops or counts against the script"
fi
group "the script starts the fetch and the admission, each under a time limit, before each plan read, and goes on when one fails"

# --- the package installs the catalogue units, the user and the hook ---
if (( have_recipe )); then
for unit_name in hyprnux-droplet-catalog-fetch.service hyprnux-droplet-catalog-admit.service; do
    grep -qF "systemd/$unit_name" "$PKGBUILD" \
        || bad "the PKGBUILD does not install $unit_name"
    grep -qF "\"\$pkgdir/usr/lib/systemd/system/$unit_name\"" "$PKGBUILD" \
        || bad "the PKGBUILD installs $unit_name elsewhere than usr/lib/systemd/system"
    if grep -qE "wants/$unit_name" "$PKGBUILD"; then
        bad "the PKGBUILD enables $unit_name: it is started on demand, never by a link"
    fi
done
grep -qF 'sysusers.d/hyprnux-droplet.conf' "$PKGBUILD" \
    || bad "the PKGBUILD does not install sysusers.d/hyprnux-droplet.conf"
grep -qF '"$pkgdir/usr/lib/sysusers.d/hyprnux-droplet.conf"' "$PKGBUILD" \
    || bad "the PKGBUILD installs the sysusers.d file elsewhere than usr/lib/sysusers.d"
grep -qF 'hooks/hyprnux-droplet-catalog.hook' "$PKGBUILD" \
    || bad "the PKGBUILD does not install the catalogue hook"
grep -qF '"$pkgdir/usr/share/libalpm/hooks/hyprnux-droplet-catalog.hook"' "$PKGBUILD" \
    || bad "the PKGBUILD installs the catalogue hook elsewhere than usr/share/libalpm/hooks"
group "the package installs the catalogue units, their user and the hook, and enables nothing"
fi

(( have_recipe )) || echo "skipped: the recipe is in the hyprnux-packages repository (hyprnux-droplet/PKGBUILD): pass PKGBUILD=<path>" >&2
exit $(( fail > 0 ))
