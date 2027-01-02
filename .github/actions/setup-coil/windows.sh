#!/usr/bin/env bash
# Install the Windows coil toolkit of a coil-lang release on x86-64 Linux,
# with Wine to run it and what it compiles.
#
#   .github/actions/setup-coil/windows.sh CHANNEL DIR BIN_DIR
#
# DIR gets the toolkit and the Wine prefix, BIN_DIR the command `coil-windows`.
# Ubuntu 24.04 and later; uses apt-get when Wine is missing.
set -euo pipefail

channel="${1:?usage: windows.sh CHANNEL DIR BIN_DIR}"
dir="${2:?usage: windows.sh CHANNEL DIR BIN_DIR}"
bin="${3:?usage: windows.sh CHANNEL DIR BIN_DIR}"

if [[ "$(uname -sm)" != "Linux x86_64" ]]; then
  echo "::error::setup-coil: windows needs an x86-64 Linux runner" >&2
  exit 1
fi

# The 64-bit loader itself: the `wine` command asks for 32-bit support too.
find_wine() {
  local loader
  for loader in /usr/lib/wine/wine64 /usr/lib/x86_64-linux-gnu/wine/wine; do
    if [[ -x "$loader" ]]; then echo "$loader"; return; fi
  done
}
wine="$(find_wine)"
if [[ -z "$wine" ]]; then
  sudo apt-get update -qq
  sudo apt-get install -y -qq --no-install-recommends wine64 >/dev/null
  wine="$(find_wine)"
fi
if [[ -z "$wine" ]]; then
  echo "::error::setup-coil: no 64-bit Wine after installing wine64" >&2
  exit 1
fi

asset=coil-x86_64-pc-windows-gnu.tar.gz
base="https://github.com/ardax-corp/coil-lang/releases/download/$channel"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fetch() {
  curl -fsSL --retry 3 --retry-delay 2 --proto '=https' --proto-redir '=https' -o "$2" "$1"
}
fetch "$base/$asset" "$tmp/$asset"
if fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" 2>/dev/null; then
  (cd "$tmp" && grep -F "  $asset" SHA256SUMS | sha256sum -c -)
elif [[ "$channel" == edge ]]; then
  echo "::error::setup-coil: the edge release has no SHA256SUMS" >&2
  exit 1
fi
mkdir -p "$dir/toolkit" "$bin"
tar -xzf "$tmp/$asset" -C "$dir/toolkit" --strip-components=1

# Wine 9 can abort with "free(): invalid pointer" in a large environment, so
# the program gets a small one. `mscoree` and `mshtml` off: a new prefix
# otherwise asks whether to install Mono and Gecko.
cat > "$bin/coil-windows" <<EOF
#!/bin/sh
exec env -i HOME="\$HOME" PATH="\$PATH" CI="\${CI:-}" WINEPREFIX="$dir/prefix" WINEDEBUG=-all \\
  WINEDLLOVERRIDES="mscoree,mshtml=" "$wine" "$dir/toolkit/coil.exe" "\$@"
EOF
chmod +x "$bin/coil-windows"

# The first start makes the prefix.
timeout 120 "$bin/coil-windows" --version
