#!/usr/bin/env bash
# Download coil-fmt, coil-doc, coil-lsp and coil-verify, which ardax-corp/spool builds and
# releases (its tools/), into DIR. `spool setup` does the same for users; this
# is for CI and for work on coil without spool.
#
#   scripts/install_coil_tools.sh DIR [CHANNEL]     (CHANNEL: edge, or a tag)
#
# Linux, macOS, and Windows from a POSIX shell (MSYS2, Git Bash).
set -euo pipefail

dest="${1:?usage: install_coil_tools.sh DIR [CHANNEL]}"
channel="${2:-edge}"

case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) echo "error: no coil tools for $(uname -m)" >&2; exit 1 ;;
esac
case "$(uname -s)" in
  # Static, so one build runs on every Linux.
  Linux) triple="$arch-unknown-linux-gnu" ;;
  Darwin) triple="$arch-apple-darwin" ;;
  MINGW* | MSYS* | CYGWIN*) triple="$arch-pc-windows-gnu" ;;
  *) echo "error: no coil tools for $(uname -s)" >&2; exit 1 ;;
esac

base="https://github.com/ardax-corp/spool/releases/download/$channel"
asset="coil-tools-$triple.tar.gz"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fetch() {
  curl -fsSL --retry 3 --retry-delay 2 --proto '=https' --proto-redir '=https' -o "$tmp/$1" "$base/$1"
}
fetch "$asset" || { echo "error: no $asset in the spool '$channel' release" >&2; exit 1; }
fetch SHA256SUMS || { echo "error: no SHA256SUMS in the spool '$channel' release" >&2; exit 1; }

want="$(awk -v f="$asset" '$2 == f { print $1 }' "$tmp/SHA256SUMS")"
if command -v sha256sum >/dev/null 2>&1; then
  have="$(sha256sum "$tmp/$asset" | cut -d' ' -f1)"
else
  have="$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)"
fi
if [[ -z "$want" || "$want" != "$have" ]]; then
  echo "error: checksum of $asset: want '${want}', got '$have'" >&2
  exit 1
fi

mkdir -p "$dest"
tar -xzf "$tmp/$asset" -C "$dest"
echo "installed $("$dest/coil-fmt" --version), $("$dest/coil-doc" --version), $("$dest/coil-lsp" --version) and $("$dest/coil-verify" --version) in $dest"
