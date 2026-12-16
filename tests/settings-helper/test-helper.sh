#!/usr/bin/env bash
# Tests of settings/settings-helper (the privileged helper the Settings
# pages use to install, remove or undo a droplet) and of its polkit action.
# Run it without privilege, from anywhere:
#
#   tests/settings-helper/test-helper.sh
#
# 1. Static checks of the script and of the policy: bash -n, shellcheck and
#    xmllint when they are installed, one systemd-run call and no exec, no
#    inhibitor, no eval, no sh -c, no variable of the caller, the order of
#    the checks, the texts and the defaults of the policy.
# 2. Every refusal that comes before the root test (label, verb, number of
#    arguments: exit 2; droplet name: exit 4), and a valid request without
#    root (exit 3), each run with a hostile environment and each proved to
#    start nothing.
# 3. The root paths, in a throwaway user and mount namespace (unshare -rm)
#    where a private tmpfs replaces /usr/bin and holds stand-ins for
#    systemd-run, systemctl and the engine: the exact command line systemd-run
#    receives for install, remove and undo, and the exits 0, 5, 6 and 7.
#    Nothing outside the namespace is mounted or changed. When unshare -rm is
#    refused, this part is skipped, and said so.
#
# One FAIL line per problem, one ok line per group of checks, a count at the
# end, a non-zero exit when anything failed. The helper has no hook for these
# tests: the namespace is the only way in.
# The patterns below hold literal dollar signs in single quotes on purpose.
# shellcheck disable=SC2016
set -euo pipefail

PKG=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
SELF=$PKG/tests/settings-helper/test-helper.sh
HELPER=$PKG/settings/settings-helper
POLICY=$PKG/polkit/org.hyprnux.droplet.apply.policy
WORK=""
CALLS=""
checks=0
fail=0
mark=0
skipped=0

bad() { echo "FAIL - $1"; fail=$((fail + 1)); }
# group <name>: prints ok when no check since the last group failed.
group() {
    if (( fail == mark )); then echo "ok   - $1"; fi
    mark=$fail
}
skip() { echo "skipped: $1" >&2; skipped=$((skipped + 1)); }
# active <file>: the lines that are not comments or empty.
active() { grep -vE '^[[:space:]]*(#|$)' "$1" || true; }
# count_active <file> <ERE>: how many active lines match.
count_active() { active "$1" | grep -cE -- "$2" || true; }
# need_text <file> <text>: the file holds that text.
need_text() {
    checks=$((checks + 1))
    grep -qF -- "$2" "$1" || bad "$(basename "$1"): missing '$2'"
}

# --- what every run of the helper gets: a hostile environment ---
# Hooks that would run code if the helper read its caller's environment, and
# variables named like the helper's own. Nothing here may have any effect.
make_hostile() {
    local fn
    printf 'echo pwned >> %q\n' "$WORK/pwned" > "$WORK/benv"
    printf -v fn '() { echo pwned >> %q; }' "$WORK/pwned"
    HOSTILE=(
        "BASH_ENV=$WORK/benv" "ENV=$WORK/benv" "BASH_FUNC_printf%%=$fn"
        SHELLOPTS=xtrace BASHOPTS=xpg_echo PS4=hostile CDPATH=/ GLOBIGNORE='*'
        PATH=/nonexistent IFS=x LANGUAGE=fr HOME="$WORK" TMPDIR="$WORK"
        ENGINE=/usr/bin/true UNIT=other name=evil verb=remove argv=evil
        state=LoadState=loaded PKEXEC_UID=0 SYSTEMD_LOG_LEVEL=debug
        HYPRNUX_TEST=1 DROPLET_OP_UNIT=other
    )
}

# run ARG...: the helper with the hostile environment; sets rc, out, err.
run() {
    rc=0
    [[ -z $CALLS ]] || : > "$CALLS"
    rm -f "$WORK/pwned"
    env "${HOSTILE[@]}" "$HELPER" "$@" > "$WORK/out" 2> "$WORK/err" || rc=$?
    out=$(<"$WORK/out")
    err=$(<"$WORK/err")
}

# expect CODE LABEL ARG...: the helper exits with CODE, writes nothing to
# stdout, one short line to stderr on a refusal (nothing on success), copies
# no argument into it, lets the hostile environment do nothing, and a refusal
# calls none of the tools the namespace records.
expect() {
    local want=$1 label=$2
    shift 2
    run "$@"
    checks=$((checks + 1))
    (( rc == want )) || bad "$label: exit $rc, wanted $want"
    [[ -z $out ]] || bad "$label: it wrote to stdout"
    [[ ! -e $WORK/pwned ]] || bad "$label: the hostile environment ran code"
    [[ $err != *zzmarker* ]] || bad "$label: an argument was copied into a message"
    if (( want == 0 )); then
        [[ -z $err ]] || bad "$label: it wrote to stderr: $err"
    else
        [[ $err == "settings-helper: "* && $err != *$'\n'* ]] && (( ${#err} <= 100 )) \
            || bad "$label: stderr is not one short line"
    fi
    if [[ -n $CALLS ]] && (( want != 0 && want != 5 && want != 6 )); then
        [[ ! -s $CALLS ]] || bad "$label: it called systemd-run or systemctl"
    fi
}

# name_refused LABEL NAME: install and remove refuse NAME with exit 4.
name_refused() {
    expect 4 "install, $1" droplets-v1 install "$2"
    expect 4 "remove, $1" droplets-v1 remove "$2"
}

# The refusals that come before the root test: they hold for any user.
refusals() {
    local n64 n65
    printf -v n64 '%*s' 64 ''
    n64=${n64// /a}
    n65=${n64}a
    expect 2 "no argument"
    expect 2 "empty label" ''
    expect 2 "other contract label" droplets-v2 install camera-ipu6
    expect 2 "label in capitals" DROPLETS-V1 install camera-ipu6
    expect 2 "no label, the verb first" install camera-ipu6
    expect 2 "the verb alone" install
    expect 2 "the label alone" droplets-v1
    expect 2 "empty verb" droplets-v1 ''
    expect 2 "unknown verb" droplets-v1 frobnicate-zzmarker camera-ipu6
    expect 2 "verb in capitals" droplets-v1 INSTALL camera-ipu6
    expect 2 "the engine's own verb" droplets-v1 op install camera-ipu6
    expect 2 "finish is not reachable" droplets-v1 finish
    expect 2 "resume is not reachable" droplets-v1 resume
    expect 2 "an option" --help
    expect 2 "install without a name" droplets-v1 install
    expect 2 "remove without a name" droplets-v1 remove
    expect 2 "undo with a name" droplets-v1 undo camera-ipu6
    expect 2 "install with two names" droplets-v1 install camera-ipu6 camera-libcamera
    expect 2 "remove with two names" droplets-v1 remove camera-ipu6 camera-libcamera
    expect 2 "undo with two arguments" droplets-v1 undo camera-ipu6 camera-libcamera
    expect 2 "install with an empty extra" droplets-v1 install camera-ipu6 ''
    name_refused "a parent folder" ../zzmarker
    name_refused "a path" a/zzmarker
    name_refused "capitals" Camera-zzmarker
    name_refused "all capitals" ZZMARKER
    name_refused "a capital last" zzmarkerA
    name_refused "a capital inside" zzmarker-Camera
    name_refused "65 characters" "$n65"
    name_refused "starting with a dash" -zzmarker
    name_refused "starting with an underscore" _zzmarker
    name_refused "starting with a dot" .zzmarker
    name_refused "empty" ''
    name_refused "a space" 'a zzmarker'
    name_refused "a newline" $'a\nzzmarker'
    name_refused "a trailing newline" $'zzmarker\n'
    name_refused "a dot" a.zzmarker
    name_refused "a semicolon" 'a;zzmarker'
    name_refused "a dollar sign" 'a$zzmarker'
    name_refused "a command substitution" '$(zzmarker)'
    name_refused "a glob" 'zzmarker*'
    name_refused "a backslash" 'a\zzmarker'
    name_refused "a quote" "a'zzmarker"
    name_refused "a non-ASCII letter" 'zzmarkeré'
    name_refused "an option" --zzmarker
    refused_bytes
}

# refused_bytes: every ASCII byte 0x01 to 0x7f outside [a-z0-9_-], first in
# a name and inside one, is refused with exit 4 (a class widened by mistake
# fails here). The byte is the whole difference between the names.
refused_bytes() {
    local i ch
    for (( i = 1; i <= 127; i++ )); do
        if (( (i >= 48 && i <= 57) || (i >= 97 && i <= 122) || i == 95 || i == 45 )); then
            continue
        fi
        printf -v ch '%02x' "$i"
        printf -v ch '%b' "\\x$ch"
        name_refused "the byte $i first" "${ch}zzmarker"
        name_refused "the byte $i inside" "zz${ch}zzmarker"
    done
}

# --- the namespace part ---

# make_stubs: the stand-ins in the private /usr/bin. Each records its argument
# list and the names and values of its environment in $WORK/calls, then
# answers as the files in $WORK say (run.rc, show.out, show.rc).
make_stubs() {
    local w
    printf -v w '%q' "$WORK"
    {
        printf '#!/usr/bin/bash\n# settings-helper test stub (systemd-run)\nW=%s\n' "$w"
        cat <<'EOF'
{
    echo '--- systemd-run'
    printf 'ARG %s\n' "$@"
    while IFS= read -r v; do printf 'ENV %s=%s\n' "$v" "${!v}"; done < <(compgen -e)
} >> "$W/calls"
rc=0
[[ -r $W/run.rc ]] && read -r rc < "$W/run.rc"
exit "${rc:-0}"
EOF
    } > /usr/bin/systemd-run
    {
        printf '#!/usr/bin/bash\n# settings-helper test stub (systemctl)\nW=%s\n' "$w"
        cat <<'EOF'
{
    echo '--- systemctl'
    printf 'ARG %s\n' "$@"
    while IFS= read -r v; do printf 'ENV %s=%s\n' "$v" "${!v}"; done < <(compgen -e)
} >> "$W/calls"
if [[ -r $W/show.out ]]; then
    while IFS= read -r l; do printf '%s\n' "$l"; done < "$W/show.out"
fi
rc=0
[[ -r $W/show.rc ]] && read -r rc < "$W/show.rc"
exit "${rc:-0}"
EOF
    } > /usr/bin/systemctl
    chmod 755 /usr/bin/systemd-run /usr/bin/systemctl
    engine_good
}

# engine_good: the engine as it must be: a regular file of root, 0755.
engine_good() {
    if (( engine_mounted )); then umount -n /usr/bin/hyprnux-droplet; engine_mounted=0; fi
    rm -rf /usr/bin/hyprnux-droplet
    printf '#!/usr/bin/bash\n# settings-helper test stub (engine)\nexit 99\n' > /usr/bin/hyprnux-droplet
    chmod 755 /usr/bin/hyprnux-droplet
}

# parse_calls: what the stand-ins recorded, in sr_count, sr_args, sr_env
# (systemd-run) and sc_count, sc_args (systemctl).
parse_calls() {
    local line cur=""
    sr_count=0 sc_count=0 sr_args=() sc_args=() sr_env=()
    while IFS= read -r line; do
        case $line in
            '--- systemd-run') cur=sr; sr_count=$((sr_count + 1)) ;;
            '--- systemctl') cur=sc; sc_count=$((sc_count + 1)) ;;
            'ARG '*)
                if [[ $cur == sr ]]; then sr_args+=("${line#ARG }"); else sc_args+=("${line#ARG }"); fi ;;
            'ENV PWD='* | 'ENV SHLVL='* | 'ENV OLDPWD='* | 'ENV _='*) ;;
            'ENV '*)
                if [[ $cur == sr ]]; then sr_env+=("${line#ENV }"); fi ;;
        esac
    done < "$CALLS"
    return 0
}

same() { [[ "$1" == "$2" ]]; }

# The command line systemd-run must receive, up to the engine's own verb.
BASE_ARGV=(
    --unit=hyprnux-droplet-op --collect --quiet --no-block
    "--description=Hyprnux hardware droplets"
    --setenv=PATH=/usr/bin --setenv=LC_ALL=C
    --property=KillMode=mixed --property=KillSignal=SIGINT
    --property=TimeoutStopSec=20min --property=Nice=10
    "--property=ExecStopPost=/usr/bin/hyprnux-droplet op finish"
    --
    /usr/bin/hyprnux-droplet
)

# check_started LABEL VERB [NAME]: exit 0 after exactly one systemd-run with
# the exact command line, a closed environment, and no systemctl.
check_started() {
    local label=$1 want got envs
    shift
    expect 0 "$label" droplets-v1 "$@"
    parse_calls
    checks=$((checks + 1))
    (( sr_count == 1 )) || bad "$label: systemd-run was called $sr_count times"
    (( sc_count == 0 )) || bad "$label: systemctl was called on a successful start"
    want=$(printf '%s\n' "${BASE_ARGV[@]}" op "$@")
    got=$(printf '%s\n' "${sr_args[@]}")
    same "$got" "$want" || bad "$label: systemd-run got a different command line:"$'\n'"$got"
    envs=$(printf '%s\n' "${sr_env[@]}" | sort | tr '\n' ' ')
    same "$envs" "LC_ALL=C PATH=/usr/bin " || bad "$label: systemd-run got a different environment: $envs"
}

# check_failed_start LABEL CODE SHOW_OUT SHOW_RC: systemd-run fails; systemctl
# answers SHOW_OUT with status SHOW_RC; the helper exits CODE.
check_failed_start() {
    local label=$1 want=$2 got
    printf '1\n' > "$WORK/run.rc"
    if [[ -n $3 ]]; then printf '%s\n' "$3" > "$WORK/show.out"; else rm -f "$WORK/show.out"; fi
    printf '%s\n' "$4" > "$WORK/show.rc"
    expect "$want" "$label" droplets-v1 install camera-ipu6
    parse_calls
    checks=$((checks + 1))
    (( sr_count == 1 && sc_count == 1 )) || bad "$label: $sr_count systemd-run and $sc_count systemctl calls, wanted one each"
    got=$(printf '%s\n' "${sc_args[@]}")
    same "$got" $'show\n--property=LoadState\n--property=ActiveState\n--\nhyprnux-droplet-op.service' \
        || bad "$label: systemctl got a different command line:"$'\n'"$got"
    rm -f "$WORK/run.rc" "$WORK/show.out" "$WORK/show.rc"
}

# check_engine_refused LABEL: exit 7 and nothing started.
check_engine_refused() {
    expect 7 "$1" droplets-v1 install camera-ipu6
    expect 7 "$1 (remove)" droplets-v1 remove camera-ipu6
    expect 7 "$1 (undo)" droplets-v1 undo
}

in_namespace() {
    local a b c n64 name
    read -r a b c < /proc/self/uid_map || exit 1
    if [[ "$a $b $c" == "0 0 4294967295" || $EUID != 0 ]]; then
        echo "FAIL - the namespace part refuses to run outside a throwaway user namespace" >&2
        exit 1
    fi
    umask 022
    WORK=$1
    CALLS=$WORK/calls
    local orig=$WORK/orig
    engine_mounted=0
    mkdir -p "$orig"
    # The real /usr/bin stays reachable as $orig, for the test's own tools
    # only; the helper sees a /usr/bin with bash, env, stat and the stand-ins.
    mount -n --bind /usr/bin "$orig" || exit 77
    PATH=$orig
    mount -n -t tmpfs -o mode=0755 tmpfs /usr/bin || exit 77
    cp "$orig/bash" "$orig/env" "$orig/stat" /usr/bin/ || exit 77
    make_stubs
    [[ $(head -n 2 /usr/bin/systemd-run) == *"test stub"* ]] || exit 1
    make_hostile

    printf -v n64 '%*s' 64 ''
    n64=${n64// /a}

    # --- the helper starts the unit, with nothing but the validated name ---
    check_started "install" install camera-ipu6
    check_started "remove" remove camera-ipu6
    check_started "undo" undo
    for name in a 0 a- a_ camera-ipu6 face-ipu6-hm1092 "$n64"; do
        check_started "install of the valid name '$name'" install "$name"
    done
    check_started "remove of the valid name of 64 characters" remove "$n64"
    group "[namespace] install, remove and undo start one transient unit with the exact command line, the closed environment and no systemctl"

    # --- the refusals, now as root: still no systemd-run ---
    refusals
    group "[namespace] as root the refusals still start nothing"

    # --- a start that fails: 5 when the unit is there, 6 otherwise ---
    check_failed_start "the unit is loaded and active" 5 $'LoadState=loaded\nActiveState=active' 0
    check_failed_start "the unit is activating" 5 $'LoadState=loaded\nActiveState=activating' 0
    check_failed_start "the unit is deactivating" 5 $'LoadState=loaded\nActiveState=deactivating' 0
    check_failed_start "the unit is loaded" 5 $'LoadState=loaded\nActiveState=inactive' 0
    check_failed_start "the unit is not found" 6 $'LoadState=not-found\nActiveState=inactive' 0
    check_failed_start "systemctl says nothing" 6 '' 0
    check_failed_start "systemctl fails" 6 '' 1
    check_failed_start "systemctl fails: its output is not trusted" 6 $'LoadState=loaded\nActiveState=active' 1
    group "[namespace] a failed start is 5 when the unit exists and 6 otherwise"

    # --- the engine must be root's, ordinary, and not writable ---
    rm -f /usr/bin/hyprnux-droplet
    check_engine_refused "the engine is missing"
    engine_good; rm -f /usr/bin/hyprnux-droplet; ln -s bash /usr/bin/hyprnux-droplet
    check_engine_refused "the engine is a link to a good file"
    engine_good; rm -f /usr/bin/hyprnux-droplet; ln -s /usr/bin/zzmarker-nothing /usr/bin/hyprnux-droplet
    check_engine_refused "the engine is a dangling link"
    engine_good; chmod 775 /usr/bin/hyprnux-droplet
    check_engine_refused "the engine is writable by its group"
    engine_good; chmod 757 /usr/bin/hyprnux-droplet
    check_engine_refused "the engine is writable by others"
    engine_good; chmod 777 /usr/bin/hyprnux-droplet
    check_engine_refused "the engine is writable by everyone"
    engine_good; chmod 644 /usr/bin/hyprnux-droplet
    check_engine_refused "the engine is not executable"
    engine_good; rm -f /usr/bin/hyprnux-droplet; mkdir /usr/bin/hyprnux-droplet
    check_engine_refused "the engine is a folder"
    if [[ -x $orig/true ]]; then
        engine_good; rm -f /usr/bin/hyprnux-droplet; : > /usr/bin/hyprnux-droplet
        mount -n --bind "$orig/true" /usr/bin/hyprnux-droplet
        engine_mounted=1
        check_engine_refused "the engine is not owned by root"
    else
        skip "$orig/true is missing: the engine owned by another user was not tried"
    fi
    engine_good
    check_started "install with the engine as it must be" install camera-ipu6
    group "[namespace] a missing, linked, writable, not executable or foreign engine is refused with 7 before anything starts"

    # --- the order of the checks ---
    rm -f /usr/bin/hyprnux-droplet
    expect 4 "a bad name comes before the engine" droplets-v1 install ../zzmarker
    expect 2 "a bad verb comes before the engine" droplets-v1 frobnicate camera-ipu6
    engine_good
    group "[namespace] the arguments are checked before the engine"

    echo "$checks" > "$WORK/ns-checks"
    exit $(( fail > 0 ))
}

# --- the namespace stage, started by the test itself ---
if [[ ${1-} == --in-namespace ]]; then
    [[ -n ${2-} ]] || exit 1
    in_namespace "$2"
fi

WORK=$(mktemp -d "${TMPDIR:-/tmp}/settings-helper-test.XXXXXX")
trap 'rm -rf -- "$WORK"' EXIT
make_hostile

# --- the script ---
[[ -f $HELPER && -x $HELPER ]] || { echo "FAIL - $HELPER is missing or not executable"; exit 1; }
checks=$((checks + 1))
[[ $(head -n 1 "$HELPER") == '#!/bin/bash -p' ]] || bad "the helper does not start with #!/bin/bash -p (privileged mode ignores BASH_ENV and imported functions)"
active "$HELPER" | grep -qxF 'set -euo pipefail' || bad "the helper does not set -euo pipefail"
bash -n "$HELPER" || bad "bash -n finds a syntax error in the helper"
bash -n "$SELF" || bad "bash -n finds a syntax error in the test"
if command -v shellcheck > /dev/null; then
    shellcheck -s bash "$HELPER" "$SELF" || bad "shellcheck finds a problem"
else
    skip "shellcheck is not installed: the helper and the test were not linted"
fi
group "the helper is a bash -p script that parses (and lints clean where shellcheck is installed)"

checks=$((checks + 1))
(( $(count_active "$HELPER" 'systemd-run') == 1 )) || bad "the helper does not call systemd-run exactly once"
(( $(count_active "$HELPER" '(^|[^[:alnum:]_])exec([^[:alnum:]_]|$)') == 0 )) || bad "the helper uses exec (a failed systemd-run would hide exits 5 and 6)"
(( $(count_active "$HELPER" 'systemd-inhibit') == 0 )) || bad "the helper takes an inhibitor (the engine holds it)"
(( $(count_active "$HELPER" '(^|[^[:alnum:]_])eval([^[:alnum:]_]|$)') == 0 )) || bad "the helper uses eval"
(( $(count_active "$HELPER" '(^|[^[:alnum:]_])(ba|da|k|z|c)?sh[[:space:]]+-[[:alpha:]]*c') == 0 )) || bad "the helper runs a shell with -c"
(( $(count_active "$HELPER" '(^|[;&|[:space:]])(source|\.)[[:space:]]') == 0 )) || bad "the helper sources a file"
(( $(count_active "$HELPER" '`') == 0 )) || bad "the helper uses a backtick substitution"
(( $(count_active "$HELPER" 'getopts|printenv|\$\{!') == 0 )) || bad "the helper parses options or reads the environment by name"
(( $(count_active "$HELPER" '/usr/bin/env ') == $(count_active "$HELPER" '/usr/bin/env -i ') )) || bad "an env call of the helper does not clear the environment"
checks=$((checks + 1))
vars=$(active "$HELPER" | grep -oE '\$\{?[A-Z_][A-Z0-9_]*' | tr -d '${' | sort -u | tr '\n' ' ')
# EUID is the shell's own and is only read in the root test, without a dollar sign.
same "$vars" "ENGINE UNIT " || bad "the helper reads variables other than its constants ENGINE and UNIT: $vars"
checks=$((checks + 1))
grep -qF -- '--no-block' "$HELPER" || bad "the helper waits for the unit (no --no-block)"
group "the helper has one systemd-run, no exec, inhibitor, eval, sh -c or caller variable"

# The order: arguments, then the name, then root, then the engine, then the start.
line() { grep -nE -- "$1" "$HELPER" | grep -vE '^[0-9]+:[[:space:]]*#' | head -n 1 | cut -d: -f1 || true; }
l_label=$(line '^\[\[ \$\{1-\} == droplets-v1 \]\]')
l_name=$(line 'valid_name "\$name" \|\| die 4')
l_root=$(line '\(\( EUID == 0 \)\) \|\| die 3')
l_engine=$(line '^engine_ok \|\| die 7')
l_run=$(line 'systemd-run')
checks=$((checks + 1))
if [[ -z $l_label || -z $l_name || -z $l_root || -z $l_engine || -z $l_run ]] \
    || ! (( l_label < l_name && l_name < l_root && l_root < l_engine && l_engine < l_run )); then
    bad "the checks are not in the order label and verb, name, root, engine, start (lines: ${l_label:-none} ${l_name:-none} ${l_root:-none} ${l_engine:-none} ${l_run:-none})"
fi
group "the checks come in the order label, name, root, engine, start"

# The hardening lines are active, and come before the first read of $1.
hardening() {
    local what=$1 re=$2 l
    checks=$((checks + 1))
    l=$(line "$re")
    if [[ -z $l || -z $l_label ]] || ! (( l < l_label )); then
        bad "the helper does not have the active line '$what' before it reads its arguments"
    fi
}
hardening 'umask 077' '^umask 077$'
hardening 'export PATH=/usr/bin LC_ALL=C' '^export PATH=/usr/bin LC_ALL=C$'
hardening 'IFS reset' "^IFS=\\\$' \\\\t\\\\n'\$"
hardening 'set -f' '^set -f$'
hardening 'shopt -s globasciiranges' '^shopt -s globasciiranges$'
hardening "trap '' PIPE" "^trap '' PIPE\$"
# systemctl and systemd-run are only ever called by their absolute path.
checks=$((checks + 1))
bare=$(active "$HELPER" | sed -E 's#/usr/bin/(systemctl|systemd-run)##g' | grep -cE 'systemctl|systemd-run' || true)
(( bare == 0 )) || bad "the helper names systemctl or systemd-run without the /usr/bin/ path"
(( $(count_active "$HELPER" '/usr/bin/systemctl') >= 1 )) || bad "the helper does not call /usr/bin/systemctl"
group "the hardening lines come before the first argument is read, and the tools are called by absolute path"

# --- the policy ---
if command -v xmllint > /dev/null; then
    checks=$((checks + 1))
    xmllint --noout "$POLICY" || bad "the policy is not well-formed XML"
else
    skip "xmllint is not installed: the policy was not parsed"
fi
need_text "$POLICY" '<vendor>Hyprnux</vendor>'
need_text "$POLICY" '<vendor_url>https://hyprnux.org</vendor_url>'
need_text "$POLICY" '<action id="org.hyprnux.droplet.apply">'
need_text "$POLICY" '<description>Change the hardware droplets of this computer</description>'
need_text "$POLICY" '<description xml:lang="fr">Modifier les droplets matériels de l’ordinateur</description>'
need_text "$POLICY" '<message>Settings wants to install or remove hardware droplets on this computer.</message>'
need_text "$POLICY" '<message xml:lang="fr">Réglages veut installer ou retirer des droplets matériels sur cet ordinateur.</message>'
need_text "$POLICY" '<allow_any>no</allow_any>'
need_text "$POLICY" '<allow_inactive>no</allow_inactive>'
need_text "$POLICY" '<allow_active>auth_admin</allow_active>'
need_text "$POLICY" '<annotate key="org.freedesktop.policykit.exec.path">/usr/lib/hyprnux-droplet/settings-helper</annotate>'
checks=$((checks + 1))
(( $(grep -c '<annotate' "$POLICY") == 2 )) || bad "the policy has an annotation other than exec.path and exec.argv1"
(( $(grep -c '<annotate key="org.freedesktop.policykit.exec.argv1"' "$POLICY") == 1 )) || bad "the policy does not hold exactly one exec.argv1 annotation"
need_text "$POLICY" '<annotate key="org.freedesktop.policykit.exec.argv1">droplets-v1</annotate>'
# The annotated value is the label the helper accepts (its active test of $1).
grep -qF -- '[[ ${1-} == droplets-v1 ]]' "$HELPER" || bad "the helper does not test the label the policy annotates"
(( $(grep -c '<action ' "$POLICY") == 1 )) || bad "the policy does not hold exactly one action"
if grep -qE '_keep|auth_self|\$\(command_line\)' "$POLICY"; then
    bad "the policy keeps the authentication, asks for the user's own password or shows the command line"
fi
grep -qF -- '/usr/lib/hyprnux-droplet/settings-helper' "$HELPER" || bad "the helper's header does not name the path the policy binds"
group "the policy is one action, auth_admin never kept, bound to the helper's path and the droplets-v1 label"

# --- the refusals, with no privilege ---
refusals
group "every refused label, verb, argument count and name exits 2 or 4, says it in one short line and copies nothing"

# A refusal whose stderr is a pipe with no reader keeps its exit code (4):
# the message cannot be written, and that must not kill the helper.
if command -v python3 > /dev/null; then
    cat > "$WORK/closed-pipe.py" <<'PY'
import os
import subprocess
import sys

r, w = os.pipe()
os.close(r)
rc = subprocess.run(
    [sys.argv[1], "droplets-v1", "install", "../refused"],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=w,
).returncode
sys.exit(rc if rc >= 0 else 100 - rc)
PY
    rc=0
    python3 -I "$WORK/closed-pipe.py" "$HELPER" || rc=$?
    checks=$((checks + 1))
    (( rc == 4 )) || bad "with stderr a pipe whose reader is closed the helper exits $rc (100 plus a signal number when killed), wanted 4"
    group "a closed stderr pipe does not change the exit code"
else
    skip "python3 is not installed: the closed stderr pipe was not tried"
fi

if (( EUID == 0 )); then
    skip "run as root: the valid requests were not tried, they would go on to the engine"
else
    expect 3 "install, valid, not root" droplets-v1 install camera-ipu6
    expect 3 "remove, valid, not root" droplets-v1 remove camera-ipu6
    expect 3 "undo, not root" droplets-v1 undo
    expect 3 "install, 64 characters, not root" droplets-v1 install "$(printf '%*s' 64 '' | tr ' ' a)"
    expect 3 "install, a digit first, not root" droplets-v1 install 0a_b-c
    # A bad name wins over the missing root, a bad verb over both.
    expect 4 "a bad name, not root" droplets-v1 install ../zzmarker
    expect 2 "a bad verb, not root" droplets-v1 frobnicate camera-ipu6
    group "a valid request without root exits 3, and the checks before it still win"

    # The shell's own trace: refused and valid-but-not-root runs never reach
    # systemd-run or systemctl.
    for args in '' 'droplets-v2 install camera-ipu6' 'droplets-v1 install' 'droplets-v1 undo camera-ipu6' \
        'droplets-v1 install ../zzmarker' 'droplets-v1 install camera-ipu6' 'droplets-v1 remove camera-ipu6' 'droplets-v1 undo'; do
        checks=$((checks + 1))
        # shellcheck disable=SC2086 # the cases hold no space inside an argument
        env "${HOSTILE[@]}" "$BASH" -px "$HELPER" $args > /dev/null 2> "$WORK/trace" || :
        if grep -qE 'systemd-run|systemctl|--unit' "$WORK/trace"; then
            bad "the trace of '${args:-no argument}' shows a start"
        fi
    done
    group "the shell's trace of refused and non-root runs shows no systemd-run and no systemctl"
fi

# --- the root paths, in a throwaway namespace ---
if ! command -v unshare > /dev/null || ! unshare -rm true 2> /dev/null; then
    skip "unshare -rm is not permitted here: the root paths (exact command line, exits 0, 5, 6, 7) were not run"
else
    rc=0
    unshare -rm --propagation private -- "$BASH" "$SELF" --in-namespace "$WORK" || rc=$?
    case $rc in
        0) [[ ! -s $WORK/ns-checks ]] || checks=$((checks + $(<"$WORK/ns-checks"))) ;;
        77) skip "the namespace refused its private mounts: the root paths were not run" ;;
        *) bad "the namespace part failed (exit $rc, see above)" ;;
    esac
fi

echo "settings-helper: $checks checks, $fail failed, $skipped skipped"
exit $(( fail > 0 ))
