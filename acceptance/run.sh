#!/bin/sh
# Checks that terra works on this machine: boots boxes from the acceptance
# recipes in a private home and drives every feature through the terra CLI.
# Needs only terra, curl and tar. Run alone, it fetches the suite of the release
# terra reports, verified against its SHA256SUMS, and runs that release's copy.
set -eu

usage="usage: run.sh [--terra PATH] [--suite DIR]"
repo="terrarium-sh/terrarium"
boxes="probe setup-mounts setup-workdir setup-bad-workdir nested-mounts overlapping-mounts isolated offline podman wireguard readonly overlay bad-bake rebuild"

terra=terra
suite=
while [ $# -gt 0 ]; do
  case "$1" in
    --terra) terra=${2:?$usage}; shift 2 ;;
    --suite) suite=${2:?$usage}; shift 2 ;;
    *) echo "$usage" >&2; exit 2 ;;
  esac
done
case "$terra" in
  */*) terra=$(cd "$(dirname "$terra")" && pwd)/$(basename "$terra") ;;
  *) terra=$(command -v "$terra") || { echo "terra is not on PATH; pass --terra" >&2; exit 2; } ;;
esac
# A terminal on stdin would make terra prompt instead of refusing, as it does in CI.
exec </dev/null
if [ -z "$suite" ] && [ -f "$(dirname "$0")/recipes/probe.yaml" ]; then
  suite=$(dirname "$0")
fi

# A release or git build reports <version>+<hash>; a build outside a git checkout
# reports only the crate version, which names no release.
terra_version() {
  version_text=$("$terra" --version) || return $?
  version=$(printf '%s\n' "$version_text" | cut -d' ' -f2) || return $?
  case "$version" in
    *+*) echo "${version%%+*}" ;;
    *) echo dev ;;
  esac
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    checksum=$(sha256sum < "$1") || return $?
  else
    checksum=$(shasum -a 256 < "$1") || return $?
  fi
  printf '%s\n' "${checksum%% *}"
}

# --- Without a suite: hand over to the runner of the release terra reports,
# --- so runner and recipes always match.

if [ -z "$suite" ]; then
  version=$(terra_version)
  if [ "$version" = dev ]; then
    echo "terra is a development build; pass --suite <checkout>/acceptance" >&2
    exit 2
  fi
  download=$(mktemp -d)
  trap 'rm -rf "$download"' EXIT
  base="https://github.com/$repo/releases/download/v$version"
  curl -fsSL --proto '=https' --tlsv1.2 "$base/SHA256SUMS" -o "$download/SHA256SUMS"
  curl -fsSL --proto '=https' --tlsv1.2 "$base/terra-acceptance.tar.gz" -o "$download/suite.tar.gz"
  expected=$(awk '$2 == "terra-acceptance.tar.gz" { print $1 }' "$download/SHA256SUMS")
  if [ -z "$expected" ] || ! actual=$(sha256 "$download/suite.tar.gz") || [ "$actual" != "$expected" ]; then
    echo "terra-acceptance.tar.gz does not match the v$version SHA256SUMS - not running it" >&2
    exit 1
  fi
  mkdir "$download/suite"
  tar -xzf "$download/suite.tar.gz" -C "$download/suite"
  status=0
  sh "$download/suite/run.sh" --terra "$terra" || status=$?
  exit "$status"
fi

# --- A private home and project, removed again unless a step fails.

# /tmp rather than TMPDIR: box control sockets must fit the local-socket path limit.
work=$(mktemp -d /tmp/terraaXXXXXXXX)
project="$work/project"
log="$work/step.log"
step=
step_started=
results=
suite_started=$(date +%s)
mkdir "$work/h"
HOME="$work/h"
export HOME

finish() {
  status=$?
  if [ "$status" -ne 0 ] && [ -n "$step_started" ]; then
    record FAIL
  fi
  if [ "$status" -ne 0 ]; then
    echo "FAIL"
    echo "$step failed (exit $status):"
    sed 's/^/    /' "$log" 2>/dev/null || true
  fi
  if [ -d "$project" ]; then
    cd "$project"
    for name in $boxes; do
      "$terra" "$name" rm --force --purge --timeout 5 >/dev/null 2>&1 || true
    done
  fi
  if [ -t 1 ]; then
    summary
  fi
  if [ "$status" -eq 0 ]; then
    rm -rf "$work"
  else
    echo "kept $work for inspection"
  fi
  exit "$status"
}
trap finish EXIT
trap 'exit 130' INT TERM HUP

# --- Step helpers. Every command's output goes to the step log, which is
# --- printed when the step fails.

begin() {
  step=$1
  step_started=$(date +%s)
  printf '%-58s ' "$1"
  : > "$log"
}

passed() {
  echo ok
  record ok
}

record() {
  results="$results$1 $(( $(date +%s) - step_started )) $step
"
  step_started=
}

duration() {
  if [ "$1" -ge 60 ]; then
    printf '%dm%02ds' $(( $1 / 60 )) $(( $1 % 60 ))
  else
    printf '%ds' "$1"
  fi
}

summary() {
  green= red= reset=
  if [ -z "${NO_COLOR:-}" ]; then
    green=$(printf '\033[32m') red=$(printf '\033[31m') reset=$(printf '\033[0m')
  fi
  echo
  printf '%s' "$results" | while read -r result seconds name; do
    if [ "$result" = ok ]; then color=$green; else color=$red; fi
    printf '  %s%-4s%s %6s  %s\n' "$color" "$result" "$reset" "$(duration "$seconds")" "$name"
  done
  failed=$(printf '%s' "$results" | grep -c '^FAIL ' || true)
  ok=$(printf '%s' "$results" | grep -c '^ok ' || true)
  printf '  %s passed, %s failed in %s\n' "$ok" "$failed" "$(duration $(( $(date +%s) - suite_started )))"
}

note() {
  printf '%s\n' "$*" >> "$log"
}

run() {
  "$terra" "$@" >> "$log" 2>&1
}

output() {
  status=0
  "$terra" "$@" > "$work/output" 2>&1 || status=$?
  cat "$work/output" >> "$log" || return $?
  cat "$work/output" || return $?
  return "$status"
}

exit_status() {
  "$terra" "$@" >> "$log" 2>&1 && echo 0 || echo $?
}

guest_check() {
  script=$1
  shift
  run probe exec --no-tty "$@" -- sh -e "/suite/guest/$script"
}

expect() {
  [ "$1" = "$2" ] || { note "expected '$2', got '$1'"; return 1; }
}

expect_file() {
  file_text=$(cat "$1" 2>> "$log") || return $?
  expect "$file_text" "$2"
}

expect_contains() {
  case "$1" in
    *"$2"*) ;;
    *) note "$1"; note "expected output containing '$2'"; return 1 ;;
  esac
}

expect_listed() {
  listed=$(output ls --state "$2" --quiet)
  expect_contains "$listed" "$1"
}

expect_unlisted() {
  listed=$(output ls --quiet)
  if printf '%s\n' "$listed" | grep -Fxq "$1"; then
    note "$1 is still listed"
    return 1
  fi
}

# --- Steps.

begin "terra runs"
version=$(terra_version 2>> "$log")
passed

mkdir -p "$project/work" "$project/readonly" "$project/setup-work"
cp -R "$suite" "$project/suite"
cd "$project"
printf HOST_SEED > work/host
printf INITIAL > work/host-update
printf READ_ONLY > readonly/seed
printf '#!/bin/sh\necho HOST_EXECUTABLE\n' > work/host-run
chmod 755 work/host-run
# Below every OS's ephemeral range, so no outgoing connection already holds the port.
allowed_port=$(( $$ % 12000 + 20000 ))
denied_port=$(( allowed_port + 1 ))
podman_port=$(( allowed_port + 2 ))
wireguard_port=$(( allowed_port + 3 ))
wireguard_denied_port=$(( allowed_port + 4 ))
setup_port=$(( allowed_port + 5 ))
for recipe in $boxes; do
  sed -e "s/{allowed_port}/$allowed_port/g" -e "s/{denied_port}/$denied_port/g" \
    -e "s/{podman_port}/$podman_port/g" -e "s/{setup_port}/$setup_port/g" \
    -e "s/{wireguard_port}/$wireguard_port/g" -e "s/{wireguard_denied_port}/$wireguard_denied_port/g" \
    "suite/recipes/$recipe.yaml" > "$recipe.yaml"
done

begin "setup bakes only the reviewed recipe, and asks before it replaces the root"
if refused=$(output ./probe.yaml setup --dry-run); then
  note "a dry run of a new recipe without --trust-recipe succeeded"
  false
fi
hash=$(printf '%s\n' "$refused" | sed -n 's/.*--trust-recipe=\([0-9a-f]\{64\}\).*/\1/p' | tail -n 1)
if [ -z "$hash" ]; then
  note "the refusal printed no hash"
  false
fi
cp probe.yaml probe.reviewed
printf 'components:\n  memory_mib: 32\n' >> probe.yaml
if stale=$(output ./probe.yaml setup --trust-recipe="$hash"); then
  note "setup applied a recipe edited after its review"
  false
fi
expect_contains "$stale" "another review"
mv probe.reviewed probe.yaml
setup_output=$(output ./probe.yaml setup --trust-recipe="$hash")
expect_contains "$setup_output" BAKE_OK
if refused=$(output probe setup); then
  note "setup replaced a finished root without --trust-recipe"
  false
fi
expect_contains "$refused" --trust-recipe
expect_listed probe stopped
passed

begin "show prints the hash setup asserts"
shown=$(output probe show --json)
expect_contains "$shown" recipe-value
pinned=$(printf '%s\n' "$shown" | sed -n 's/.*"review_hash": "\([0-9a-f]\{64\}\)".*/\1/p')
dry_run=$(output probe setup --dry-run --trust-recipe="$pinned")
expect_contains "$dry_run" "$pinned"
expect_contains "$dry_run" "would rebuild"
expect_listed probe stopped
if refused=$(output probe setup --dry-run --trust-recipe="$(printf '%064d' 0)"); then
  note "setup --dry-run accepted the hash of another recipe"
  false
fi
expect_contains "$refused" "another review"
passed

begin "setup refuses an env_file a writable mount reaches"
mkdir env-share
printf 'A=1\n' > env-share/box.env
printf 'env_file: ./env-share/box.env\nworkload:\n  mounts: [./env-share:/work:rw]\n' > env-file.yaml
if refused=$(output ./env-file.yaml setup --dry-run --trust-recipe); then
  note "setup accepted an env_file inside a writable mount"
  false
fi
expect_contains "$refused" "inside the writable mount"
passed

begin "setup mounts: read-write, read-only, phase isolation"
printf RUNTIME_ONLY > work/runtime-only-seed
setup_output=$(output ./setup-mounts.yaml setup --trust-recipe)
expect_contains "$setup_output" SETUP_MOUNTS_OK
test ! -e suite/forbidden
expect_file setup-work/setup-result SETUP_WROTE
run setup-mounts -d
run setup-mounts exec --no-tty -- sh -ec 'for i in $(seq 1 30); do [ -s /work/runtime-result ] && break; sleep 1; done; grep -qx RUNTIME_WROTE /work/runtime-result; test ! -e /work/guest/namespaces.sh; test ! -e /setup-only/setup-result; grep -qx SETUP_COPY /setup-output'
expect_file work/on-start ON_START
expect_file work/daemon DAEMON
run setup-mounts stop
expect_file work/pre-stop PRE_STOP
mv setup-work "$work/previous-setup-work"
shown=$(output setup-mounts show --json)
expect_contains "$shown" '"./suite:/work:ro"'
passed

begin "storage import defers setup sources and local approval"
run setup-mounts storage export "$work/setup-mounts.terra"
run setup-mounts storage import --trust-recipe "$work/setup-mounts.terra"
run setup-mounts reconfigure
run setup-mounts -d
run setup-mounts exec --no-tty -- sh -ec 'grep -qx SETUP_COPY /setup-output'
run setup-mounts stop
mkdir setup-work
if refused=$(output setup-mounts setup); then
  note "setup after import succeeded without local approval"
  false
fi
expect_contains "$refused" "no setup approval is recorded"
expect_contains "$refused" --trust-recipe
setup_output=$(output setup-mounts setup --trust-recipe)
expect_contains "$setup_output" SETUP_MOUNTS_OK
passed

begin "setup workdirs: created in the root, and a file is refused"
run ./setup-workdir.yaml setup --trust-recipe
workload_output=$(output setup-workdir --foreground)
expect_contains "$workload_output" SETUP_WORKDIR_OK
if failed=$(output ./setup-bad-workdir.yaml setup --trust-recipe); then
  note "setup with an unusable workdir succeeded"
  false
fi
expect_contains "$failed" "terra-agent: setup failed: creating setup workdir /etc/passwd"
expect_contains "$failed" "setup failed - fix the recipe"
expect_listed setup-bad-workdir needs_setup
passed

begin "terra.yaml vars give boxes of one recipe their own values"
vars_project="$work/vars"
mkdir "$vars_project"
cp suite/recipes/vars.yaml "$vars_project/box.yaml"
printf 'boxes:\n  small: ./box.yaml\n  big: {recipe: ./box.yaml, vars: {cpus: 2, greeting: big}}\n' \
  > "$vars_project/terra.yaml"
vars_shown=$(output --project "$vars_project" small show --json)
expect_contains "$vars_shown" '"cpus": 1'
expect_contains "$vars_shown" '"echo VARS_SPREAD"'
expect_contains "$vars_shown" '"echo VARS_AFTER"'
run --project "$vars_project" big setup --trust-recipe
workload_output=$(output --project "$vars_project" big --foreground)
expect_contains "$workload_output" "VARS_OK 2 big"
passed

begin "a project with terra.yaml refuses a recipe path"
if failed=$(output --project "$vars_project" ./box.yaml setup); then
  note "setup applied a recipe path beside terra.yaml"
  false
fi
expect_contains "$failed" "names this project's boxes (big, small)"
passed

begin "nested mount targets are refused before setup"
if failed=$(output ./nested-mounts.yaml setup --trust-recipe); then
  note "setup with nested mount targets succeeded"
  false
fi
expect_contains "$failed" "overlap in setup"
expect_contains "$failed" "mount at separate paths"
expect_unlisted nested-mounts
passed

begin "overlapping mount host directories are refused before setup"
if failed=$(output ./overlapping-mounts.yaml setup --trust-recipe); then
  note "setup with overlapping mount host directories succeeded"
  false
fi
expect_contains "$failed" "overlap on the host"
expect_contains "$failed" "Mount separate host directories"
expect_unlisted overlapping-mounts
passed

begin "a detached box runs on_start commands, daemons and its workload"
run probe -d
guest_check exercise-ready.sh
expect_file work/ready recipe-value
expect_listed probe running
passed

begin "exec: user, root, hostname, env, workdir, status, streams"
user_id=$(output probe exec --no-tty -- id -u)
expect "$user_id" 1000
root_id=$(output probe exec --no-tty --root -- id -u)
expect "$root_id" 0
hostname=$(output probe exec --no-tty -- hostname)
expect "$hostname" probe
run probe exec --no-tty --env PROBE=exec-value --workdir /tmp -- \
  sh -ec 'test "$PROBE" = exec-value; current_workdir=$(pwd); test "$current_workdir" = /tmp'
expect "$(exit_status probe exec --no-tty -- sh -c 'exit 7')" 7
streams_status=0
"$terra" probe exec --no-tty -- sh -c 'echo out; echo err >&2' > "$work/stdout" 2> "$work/stderr" || streams_status=$?
cat "$work/stdout" "$work/stderr" >> "$log"
[ "$streams_status" -eq 0 ] || exit "$streams_status"
expect_file "$work/stdout" out
expect_file "$work/stderr" err
tty_output=$(output probe exec --tty -- sh -ec 'test -t 0; test -t 1; echo TTY_OK')
expect_contains "$tty_output" TTY_OK
passed

begin "the guest runs containers: namespaces, cgroups, overlayfs"
run probe exec --no-tty --root -- sh -c 'echo ROOT_WRITE > /etc/workload-probe'
guest_check namespaces.sh
guest_check overlay.sh --root
passed

begin "the guest gets no hardware virtualization"
guest_check no-virtualization.sh --root
passed

begin "shares: read-write, read-only, links"
guest_check shares.sh
printf LIVE_UPDATE > work/host-update
guest_check host-update.sh
host_run_output=$(output probe exec --no-tty -- /work/host-run)
expect "$host_run_output" HOST_EXECUTABLE
expect_file work/host linked
expect_file work/after renamed
readonly_entries=$(ls -A readonly 2>> "$log")
expect "$readonly_entries" seed
guest_check shares-persisted.sh
passed

begin "put and get copy one file each way"
head -c 65536 /dev/urandom > put-source.bin
run probe put ./put-source.bin /tmp/
run probe exec --no-tty -- sh -ec 'test $(stat -c %a:%u /tmp/put-source.bin) = 644:$(id -u)'
run probe put --root ./put-source.bin /tmp/root-copy.bin
run probe exec --no-tty -- sh -ec 'test $(stat -c %u /tmp/root-copy.bin) = 0'
expect "$(exit_status probe put ./put-source.bin /tmp/root-copy.bin)" 1
run probe exec --root --no-tty -- sh -ec 'umask 077; printf secret > /tmp/root-secret'
expect "$(exit_status probe get /tmp/root-secret ./got-secret)" 1
run probe get --root /tmp/root-secret ./got-secret
expect_file got-secret secret
mkdir got
run probe get /tmp/put-source.bin ./got/
cmp put-source.bin got/put-source.bin >> "$log" 2>&1
run probe exec --no-tty -- ln -s /tmp/put-source.bin /tmp/put-link
expect "$(exit_status probe put ./put-source.bin /tmp/put-link)" 1
run probe exec --no-tty -- test -L /tmp/put-link
passed

begin "network: published ports, allowlist, local DNS, denial"
body=$(curl -fsS --retry 60 --retry-delay 1 --retry-all-errors --max-time 5 \
  "http://127.0.0.1:$allowed_port/" 2>> "$log")
expect "$body" GUEST_NETWORK
body=$(curl -fsS --max-time 5 "http://127.0.0.1:$denied_port/" 2>> "$log")
expect "$body" DENIED_ROUTE
network_output=$(output probe exec --no-tty \
  --env "ALLOWED_PORT=$allowed_port" --env "DENIED_PORT=$denied_port" \
  -- sh -e /suite/guest/network.sh)
expect_contains "$network_output" NETWORK_OK
passed

begin "network: setup and workload follow their own allowlists"
network_output=$(output ./isolated.yaml setup --trust-recipe)
expect_contains "$network_output" SETUP_REACHED
expect_contains "$network_output" SETUP_PUBLISHED
network_output=$(output isolated --foreground)
expect_contains "$network_output" ISOLATED_OK
passed

begin "network: a box with networking off keeps loopback"
run ./offline.yaml setup --trust-recipe
run offline -d
network_output=$(output offline exec --no-tty -- sh -e /suite/guest/local-only.sh)
expect_contains "$network_output" LOCAL_ONLY_OK
run offline stop
expect_listed offline stopped
passed

begin "network: podman's published port reaches the host"
run ./podman.yaml setup --trust-recipe
run podman -d
run podman exec --no-tty -- sh -e /suite/guest/podman-publish.sh
body=$(curl -fsS --retry 30 --retry-delay 1 --retry-all-errors --max-time 5 \
  "http://127.0.0.1:$podman_port/" 2>> "$log")
expect "$body" CONTAINER_NETWORK
run podman stop
passed

begin "network: wireguard-go encrypts IPv4 and IPv6 through direct UDP sockets"
run ./wireguard.yaml setup --trust-recipe
run wireguard -d
network_output=$(output wireguard exec --no-tty -- sh -e /suite/guest/wireguard.sh)
expect_contains "$network_output" WIREGUARD_UNPRIVILEGED_OK
network_output=$(output wireguard exec --no-tty --root -- sh -e /suite/guest/wireguard.sh "$wireguard_port" "$wireguard_denied_port")
expect_contains "$network_output" WIREGUARD_OK
run wireguard stop
passed

begin "a read-only root prepares workdirs and refuses writes; boot-lifetime volumes start empty"
run ./readonly.yaml setup --trust-recipe
run readonly -d
workdir=$(output readonly exec --no-tty -- pwd)
expect "$workdir" /prepared/deep
touch_error=$(output readonly exec --no-tty --root -- sh -c 'touch /etc/probe 2>&1; true')
expect_contains "$touch_error" "Read-only file system"
run readonly exec --no-tty -- sh -ec 'echo KEPT > /kept/value; echo GONE > /scratch/value'
run readonly stop
run readonly -d
workdir=$(output readonly exec --no-tty -- pwd)
expect "$workdir" /prepared/deep
kept_value=$(output readonly exec --no-tty -- cat /kept/value)
expect "$kept_value" KEPT
run readonly exec --no-tty -- sh -ec 'test ! -e /scratch/value'
run readonly stop
passed

begin "a dropped volume retains its data through setup"
cp readonly.yaml "$work/readonly-original.yaml"
sed '/^  - [{]name: kept,/d' "$work/readonly-original.yaml" > readonly.yaml
run ./readonly.yaml setup --trust-recipe
storage=$(output readonly storage show --json)
if ! printf '%s\n' "$storage" | awk '
  /^[[:space:]]*[{]/ { kept = unused = 0 }
  /^[[:space:]]*"name": "vol-kept[.]img",?$/ { kept = 1 }
  /^[[:space:]]*"is_unused": true,?$/ { unused = 1 }
  /^[[:space:]]*[}]/ && kept && unused { found = 1 }
  END { exit !found }
'; then
  note "expected vol-kept.img to be unused"
  false
fi
cp "$work/readonly-original.yaml" readonly.yaml
run ./readonly.yaml setup --trust-recipe
run readonly -d
kept_value=$(output readonly exec --no-tty -- cat /kept/value)
expect "$kept_value" KEPT
run readonly stop
passed

begin "a rootfs overlay makes a read-only root writable for one boot"
run ./overlay.yaml setup --trust-recipe
run overlay -d
run overlay exec --no-tty --root -- sh -ec 'echo CHANGED > /etc/overlay-probe'
overlay_value=$(output overlay exec --no-tty -- cat /etc/overlay-probe)
expect "$overlay_value" CHANGED
run overlay stop
run overlay -d
run overlay exec --no-tty -- sh -ec 'test ! -e /etc/overlay-probe'
run overlay stop
passed

begin "stop runs pre_stop and keeps the box"
run probe stop
expect_listed probe stopped
hooks=$(tr '\n' ' ' 2>> "$log" < work/hooks)
expect "$hooks" "start stop "
passed

begin "storage: inspect, export, persist, import"
storage=$(output probe storage show --json)
expect_contains "$storage" rootfs.img
expect_contains "$storage" vol-data.img
run probe storage export "$work/storage.terra"
test -s "$work/storage.terra"
run probe storage prune
run probe -d
restart_output=$(output probe exec --no-tty --root -- sh -e /suite/guest/storage-restart.sh)
expect_contains "$restart_output" RESTART_OK
run probe stop
hooks=$(tr '\n' ' ' 2>> "$log" < work/hooks)
expect "$hooks" "start stop start stop "
if refused=$(output probe storage import "$work/storage.terra"); then
  note "import without --trust-recipe succeeded"
  false
fi
expect_contains "$refused" gate.test
expect_contains "$refused" --trust-recipe
run probe storage import --trust-recipe "$work/storage.terra"
run probe -d
restore_output=$(output probe exec --no-tty -- \
  sh -ec 'value=$(cat /data/value); test "$value" = PERSISTED; echo RESTORED_OK')
expect_contains "$restore_output" RESTORED_OK
run probe stop
imported="$work/imported"
mkdir -p "$imported/work" "$imported/readonly"
cp -R "$project/suite" "$imported/suite"
run --project "$imported" probe storage import --trust-recipe "$work/storage.terra"
listed=$(output --project "$imported" ls --state stopped --quiet)
expect_contains "$listed" probe
run --project "$imported" probe -d
restore_output=$(output --project "$imported" probe exec --no-tty -- \
  sh -ec 'value=$(cat /data/value); test "$value" = PERSISTED; echo RESTORED_OK')
expect_contains "$restore_output" RESTORED_OK
run --project "$imported" probe stop
passed

begin "logs show host and guest diagnostics"
run probe logs --tail 20
run probe logs --diagnostics --tail 20
passed

begin "a failing bake fails setup and is diagnosable"
if bake=$(output ./bad-bake.yaml setup --trust-recipe); then
  note "setup succeeded"
  false
fi
expect_contains "$bake" FAILED_BAKE
diagnostics=$(output bad-bake logs --diagnostics)
expect_contains "$diagnostics" "init failed"
expect_listed bad-bake needs_setup
passed

begin "setup --timeout stops a setup that hangs"
sed 's/exit 9/sleep 600/' bad-bake.yaml > bad-bake.next
mv bad-bake.next bad-bake.yaml
if late=$(output ./bad-bake.yaml setup --trust-recipe --timeout 15s); then
  note "setup succeeded"
  false
fi
expect_contains "$late" "did not finish within --timeout 15s"
case "$late" in
  *"host log:"*) note "the timeout printed terra's internal logs"; false ;;
esac
expect_listed bad-bake needs_setup
passed

begin "reconfigure applies run-time changes in place and refuses setup changes"
setup_output=$(output ./rebuild.yaml setup --trust-recipe)
expect_contains "$setup_output" BAKED_ONE
run rebuild -d
run rebuild exec --no-tty -- sh -ec 'echo KEPT > /data/value; echo KEPT > /cache/value; echo KEPT > ~/value'
run rebuild stop
sed 's/^hw: .*/hw: {cpus: 2, mem_mib: 512, rootfs_mib: 1024}/; s/size_mib: 8/size_mib: 64/g' rebuild.yaml > rebuild.next
mv rebuild.next rebuild.yaml
if refused=$(output ./rebuild.yaml reconfigure); then
  note "reconfigure applied a changed recipe without --trust-recipe"
  false
fi
expect_contains "$refused" --trust-recipe
run ./rebuild.yaml reconfigure --trust-recipe
run rebuild -d
run rebuild exec --no-tty -- sh -ec 'test $(nproc) = 2; set -- $(grep MemTotal /proc/meminfo); test $2 -gt 262144; set -- $(df -m / | tail -n 1); test $2 -gt 600; set -- $(df -m /data | tail -n 1); test $2 -gt 40; set -- $(df -m /cache | tail -n 1); test $2 -gt 40; grep -qx KEPT /data/value; grep -qx KEPT /cache/value; grep -qx KEPT ~/value'
run rebuild stop
sed 's/BAKED_ONE/BAKED_TWO/' rebuild.yaml > rebuild.next
mv rebuild.next rebuild.yaml
if refused=$(output ./rebuild.yaml reconfigure --trust-recipe); then
  note "reconfigure applied a changed setup"
  false
fi
expect_contains "$refused" '`setup.run` changed - run `terra ./rebuild.yaml setup`'
expect_listed rebuild stopped
passed

begin "setup starts from scratch: it empties setup volumes and keeps box volumes"
setup_output=$(output ./rebuild.yaml setup --trust-recipe)
expect_contains "$setup_output" "deletes the data in these volumes: cache."
expect_contains "$setup_output" BAKED_TWO
run rebuild -d
run rebuild exec --no-tty -- sh -ec 'grep -qx KEPT /data/value; test ! -e /cache/value; test ! -e ~/value'
run rebuild stop
passed

begin "a failed setup leaves a finished box in need of setup"
sed 's/echo BAKED_TWO/exit 9/' rebuild.yaml > rebuild.next
mv rebuild.next rebuild.yaml
if failed=$(output ./rebuild.yaml setup --trust-recipe); then
  note "setup succeeded"
  false
fi
expect_contains "$failed" "setup failed - fix the recipe"
expect_contains "$failed" '`terra ./rebuild.yaml setup`'
expect_listed rebuild needs_setup
if refused=$(output rebuild -d); then
  note "a box whose setup failed started"
  false
fi
expect_contains "$refused" "is not set up"
expect_contains "$(output rebuild setup --dry-run)" "deletes the data in these volumes: cache"
sed 's/exit 9/echo BAKED_THREE/' rebuild.yaml > rebuild.next
mv rebuild.next rebuild.yaml
setup_output=$(output ./rebuild.yaml setup --trust-recipe)
expect_contains "$setup_output" BAKED_THREE
passed

begin "a foreground workload's exit status is terra's"
sed 's/exec sleep 600/exit 7/' rebuild.yaml > rebuild.next
mv rebuild.next rebuild.yaml
run ./rebuild.yaml reconfigure --trust-recipe
expect "$(exit_status rebuild --foreground)" 7
passed

begin "prune removes boxes whose project is gone, and only those"
for gone_box in leftover stray; do
  mkdir "$work/$gone_box"
  printf 'setup: {network: {enabled: false}}\n' > "$work/$gone_box/$gone_box.yaml"
  run --project "$work/$gone_box" "$work/$gone_box/$gone_box.yaml" setup --trust-recipe
  rm -rf "$work/$gone_box"
done
tab=$(printf '\t')
before=$(output ls --all --tsv)
expect_contains "$before" "gone${tab}leftover${tab}"
expect_contains "$before" "gone${tab}stray${tab}"
run --project "$work/leftover" prune --yes
after=$(output ls --all --tsv)
expect "$after" "$(printf '%s\n' "$before" | grep -vF "${tab}leftover${tab}")"
run prune --yes
after=$(output ls --all --tsv)
expect "$after" "$(printf '%s\n' "$before" | grep -vF -e "${tab}leftover${tab}" -e "${tab}stray${tab}")"
passed

begin "rm discards the box, --purge forgets it"
run probe rm
expect_listed probe not_created
run probe rm --purge
expect_unlisted probe
passed

echo "terra $version works on this machine"
