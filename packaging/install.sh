#!/bin/sh
# Installs terra from beside this script, without the network, into
# TERRA_INSTALL_DIR or /usr/local/bin.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if ! [ -f "$here/terra" ]; then
  echo "terrarium: $here does not contain terra - run this script from the extracted release archive" >&2
  exit 1
fi

bin="${TERRA_INSTALL_DIR:-/usr/local/bin}"

if [ -e "$bin/terra" ] && ! [ -f "$bin/terra" ] && ! [ -L "$bin/terra" ]; then
  echo "terrarium: $bin/terra exists but is not a regular file - move it aside first" >&2
  exit 1
fi
mkdir -p "$bin"
install -m 755 "$here/terra" "$bin/terra"
installed_version=$("$bin/terra" --version 2>/dev/null || true)
echo "installed ${installed_version:-terra} at $bin/terra"
