#!/bin/sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin" "$tmp/release"
cat > "$tmp/release/terra" <<'EOF'
#!/bin/sh
test "${1:-}" = --version && echo "terra 1.2.3"
exit 0
EOF
chmod +x "$tmp/release/terra"
tar -czf "$tmp/release/terra-x86_64-linux.tar.gz" -C "$tmp/release" terra
tar -czf "$tmp/release/terra-aarch64-linux.tar.gz" -C "$tmp/release" terra
tar -czf "$tmp/release/terra-aarch64-macos.tar.gz" -C "$tmp/release" terra
cp "$tmp/release/terra" "$tmp/original-terra"
printf '{"tag_name": "v1.3.0-rc.1"}\n' > "$tmp/release/releases.json"
(
  cd "$tmp/release"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum terra-*.tar.gz
  else
    shasum -a 256 terra-*.tar.gz
  fi > SHA256SUMS
)

cat > "$tmp/bin/uname" <<'EOF'
#!/bin/sh
case "$1" in
  -s) echo "${INSTALL_OS:-Linux}" ;;
  -m) echo "${INSTALL_ARCH:-x86_64}" ;;
esac
EOF
cat > "$tmp/bin/curl" <<'EOF'
#!/bin/sh
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) output=$2; shift 2 ;;
    *) url=$1; shift ;;
  esac
done
echo "$url" >> "$INSTALL_FIXTURES/urls"
case "$url" in
  https://api.github.com/*) cp "$INSTALL_FIXTURES/releases.json" "$output" ;;
  *) cp "$INSTALL_FIXTURES/${url##*/}" "$output" ;;
esac
EOF
cat > "$tmp/bin/gh" <<'EOF'
#!/bin/sh
test "$1" = attestation && test "$2" = verify && test "${GH_FAIL:-0}" = 0
EOF
cat > "$tmp/bin/sudo" <<'EOF'
#!/bin/sh
echo "$*" >> "$INSTALL_FIXTURES/sudo-calls"
exit 1
EOF
chmod +x "$tmp/bin/uname" "$tmp/bin/curl" "$tmp/bin/gh" "$tmp/bin/sudo"

# Fakes that record instead of touching the default destination.
mkdir "$tmp/record" "$tmp/broken"
cat > "$tmp/record/mkdir" <<'EOF'
#!/bin/sh
echo "mkdir $*" >> "$INSTALL_FIXTURES/calls"
[ "$*" = "-p /usr/local/bin" ] || exec /bin/mkdir "$@"
EOF
cat > "$tmp/record/install" <<'EOF'
#!/bin/sh
echo "install $1 $2 $4" >> "$INSTALL_FIXTURES/calls"
EOF
cat > "$tmp/broken/install" <<'EOF'
#!/bin/sh
echo "fake install: permission denied" >&2
exit 1
EOF
chmod +x "$tmp/record/mkdir" "$tmp/record/install" "$tmp/broken/install"

dest="$tmp/dest/bin"
export PATH="$tmp/bin:$PATH" INSTALL_FIXTURES="$tmp/release" TERRA_INSTALL_DIR="$dest" TERRA_VERSION=1.2.3
unset TERRA_PRERELEASE

sh "$root/install.sh" > "$tmp/output"
grep -qx "installed terra 1.2.3 at $dest/terra" "$tmp/output"
cmp "$tmp/original-terra" "$dest/terra"
test -x "$dest/terra"

# The documented one-liner pipes the script into sh and selects prereleases by environment.
rm -f "$dest/terra" "$tmp/release/urls"
TERRA_VERSION= TERRA_PRERELEASE=1 sh < "$root/install.sh" >/dev/null
cmp "$tmp/original-terra" "$dest/terra"
grep -qx 'https://github.com/terrarium-sh/terrarium/releases/download/v1.3.0-rc.1/terra-x86_64-linux.tar.gz' "$tmp/release/urls"

rm -f "$dest/terra"
INSTALL_ARCH=aarch64 sh "$root/install.sh" >/dev/null 2>&1
cmp "$tmp/original-terra" "$dest/terra"

rm -f "$dest/terra" "$tmp/release/urls"
TERRA_VERSION= sh "$root/install.sh" --prerelease >/dev/null
cmp "$tmp/original-terra" "$dest/terra"
grep -qx 'https://github.com/terrarium-sh/terrarium/releases/download/v1.3.0-rc.1/terra-x86_64-linux.tar.gz' "$tmp/release/urls"

rm -f "$dest/terra" "$tmp/release/urls"
TERRA_VERSION= sh "$root/install.sh" >/dev/null 2>&1
grep -qx 'https://github.com/terrarium-sh/terrarium/releases/latest/download/terra-x86_64-linux.tar.gz' "$tmp/release/urls"
! grep -q api.github.com "$tmp/release/urls" || exit 1

rm -f "$dest/terra"
if GH_FAIL=1 sh "$root/install.sh" >/dev/null 2>&1; then
  echo 'installer accepted a failed attestation' >&2
  exit 1
fi
test ! -e "$dest/terra"

rm "$tmp/release/terra-x86_64-linux.tar.gz"
INSTALL_OS=Darwin INSTALL_ARCH=arm64 sh "$root/install.sh" >/dev/null
cmp "$tmp/original-terra" "$dest/terra"

# The archive's own installer runs offline from any directory; a GitHub artifact
# drops the executable bit, so the extracted terra may not be executable.
mkdir "$tmp/extracted"
cp "$tmp/original-terra" "$tmp/extracted/terra"
chmod -x "$tmp/extracted/terra"
cp "$root/packaging/install.sh" "$tmp/extracted/install.sh"
rm -f "$dest/terra"
(cd "$tmp" && sh extracted/install.sh) > "$tmp/output"
grep -qx "installed terra 1.2.3 at $dest/terra" "$tmp/output"
cmp "$tmp/original-terra" "$dest/terra"

# Without the override both installers write to /usr/local/bin, also on macOS.
for installer in "$root/install.sh" "$tmp/extracted/install.sh"; do
  for platform in Linux/aarch64 Darwin/arm64; do
    rm -f "$tmp/release/calls"
    PATH="$tmp/record:$PATH" TERRA_INSTALL_DIR= INSTALL_OS="${platform%/*}" INSTALL_ARCH="${platform#*/}" \
      sh "$installer" > "$tmp/output" 2>/dev/null
    grep -qx 'mkdir -p /usr/local/bin' "$tmp/release/calls"
    grep -qx 'install -m 755 /usr/local/bin/terra' "$tmp/release/calls"
    grep -q ' at /usr/local/bin/terra$' "$tmp/output"
  done
done

# A failed installation ends with the tool's own error and never escalates.
: > "$tmp/not-a-directory"
for installer in "$root/install.sh" "$tmp/extracted/install.sh"; do
  if TERRA_INSTALL_DIR="$tmp/not-a-directory/bin" INSTALL_ARCH=aarch64 sh "$installer" > "$tmp/output" 2> "$tmp/errors"; then
    echo "$installer ignored a failed mkdir" >&2
    exit 1
  fi
  grep -q 'mkdir.*not-a-directory' "$tmp/errors"
  ! grep -q '^installed' "$tmp/output" || exit 1

  if PATH="$tmp/broken:$PATH" INSTALL_ARCH=aarch64 sh "$installer" > "$tmp/output" 2> "$tmp/errors"; then
    echo "$installer ignored a failed install" >&2
    exit 1
  fi
  grep -qx 'fake install: permission denied' "$tmp/errors"
  ! grep -q '^installed' "$tmp/output" || exit 1
done
test ! -e "$tmp/release/sudo-calls"

rm "$tmp/extracted/terra" "$dest/terra"
if sh "$tmp/extracted/install.sh" >/dev/null 2>&1; then
  echo 'archive installer ran without terra beside it' >&2
  exit 1
fi
test ! -e "$dest/terra"
