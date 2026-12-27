#!/usr/bin/env bash
# Puts the C sources of tree-sitter and the grammars in vendor/ (about 46 MB, not committed).
# Same versions and checksums as the Rust build: both come from ../Cargo.lock.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p vendor
for name in tree-sitter tree-sitter-{rust,go,typescript,javascript,python,elixir}; do
  read -r version sum < <(awk -v n="$name" '$0=="name = \""n"\""{f=1} f&&/^version/{gsub(/"/,"",$3);v=$3} f&&/^checksum/{gsub(/"/,"",$3);print v,$3;exit}' ../Cargo.lock)
  [ -e "vendor/$name/.version" ] && [ "$(cat "vendor/$name/.version")" = "$version" ] && continue
  tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
  curl -fsSL -o "$tmp/c.tgz" "https://static.crates.io/crates/$name/$name-$version.crate"
  echo "$sum  $tmp/c.tgz" | sha256sum -c --quiet
  tar -xzf "$tmp/c.tgz" -C "$tmp"
  rm -rf "vendor/$name"; mv "$tmp/$name-$version" "vendor/$name"
  echo "$version" > "vendor/$name/.version"
  echo "$name $version"
done
