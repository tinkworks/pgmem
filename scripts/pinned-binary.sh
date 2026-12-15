#!/usr/bin/env bash
# Prints the path of a tool's pinned binary (version in ci/tools.txt, SHA-256 in ci/tools.sha256),
# downloading its GitHub release once into target/tools/, or $PINNED_DIR. Compiles nothing.
#
#   bin=$(scripts/pinned-binary.sh owner/name)
#
# Exit 3: the download failed after its retries. The caller decides whether that stops it.
# Exit 1: no SHA-256 for this platform's archive, or a wrong one. Exit 2: no prebuilt binary.
set -euo pipefail
cd "$(dirname "$0")/.."
repo=$1
name=${repo#*/}

case "$(uname -s) $(uname -m)" in
  "Linux x86_64") target=x86_64-unknown-linux-musl ;;
  "Linux aarch64") target=aarch64-unknown-linux-musl ;;
  "Darwin arm64") target=aarch64-apple-darwin ;;
  *) echo "$name: no prebuilt binary for $(uname -sm)" >&2; exit 2 ;;
esac

sum() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

version=$(awk -v n="$name" '$1 == n { print $2 }' ci/tools.txt)
[[ -n "$version" ]] || { echo "$name: not in ci/tools.txt" >&2; exit 1; }
archive="$name-$target-v$version.tar.gz"
want=$(awk -v n="$archive" '$2 == n { print $1 }' ci/tools.sha256)
[[ -n "$want" ]] || { echo "$name: no SHA-256 for $archive in ci/tools.sha256" >&2; exit 1; }

# The SHA-256 is in the name, so a bump or a corrected hash never reuses an older binary.
tools=${PINNED_DIR:-target/tools}
bin="$tools/$name-$want"
if [[ ! -x "$bin" ]]; then
  mkdir -p "$tools"
  tmp=$(mktemp -d "$tools/$name.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --retry-max-time 60 --connect-timeout 5 --max-time 20 -o "$tmp/$archive" \
    "https://github.com/$repo/releases/download/v$version/$archive" >&2 ||
    { echo "$name: could not download $archive" >&2; exit 3; }
  got=$(sum "$tmp/$archive" | cut -d' ' -f1)
  [[ "$got" == "$want" ]] || { echo "$archive: SHA-256 $got, expected $want" >&2; exit 1; }
  tar -xzf "$tmp/$archive" -C "$tmp" "$name"
  mv "$tmp/$name" "$bin"
fi
echo "$bin"
