#!/usr/bin/env bash
# Puts the C sources of tree-sitter and the grammars in vendor/ (about 46 MB, not committed).
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p vendor
while read -r name version sum; do
  [ -e "vendor/$name/.version" ] && [ "$(cat "vendor/$name/.version")" = "$version" ] && continue
  tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
  curl -fsSL -o "$tmp/c.tgz" "https://static.crates.io/crates/$name/$name-$version.crate"
  echo "$sum  $tmp/c.tgz" | sha256sum -c --quiet
  tar -xzf "$tmp/c.tgz" -C "$tmp"
  rm -rf "vendor/$name"; mv "$tmp/$name-$version" "vendor/$name"
  echo "$version" > "vendor/$name/.version"
  echo "$name $version"
done <<'EOF'
tree-sitter 0.25.10 78f873475d258561b06f1c595d93308a7ed124d9977cb26b148c2084a4a3cc87
tree-sitter-rust 0.23.3 ca8ccb3e3a3495c8a943f6c3fd24c3804c471fd7f4f16087623c7fa4c0068e8a
tree-sitter-go 0.23.4 b13d476345220dbe600147dd444165c5791bf85ef53e28acbedd46112ee18431
tree-sitter-typescript 0.23.2 6c5f76ed8d947a75cc446d5fccd8b602ebf0cde64ccf2ffa434d873d7a575eff
tree-sitter-javascript 0.23.1 bf40bf599e0416c16c125c3cec10ee5ddc7d1bb8b0c60fa5c4de249ad34dc1b1
tree-sitter-python 0.23.6 3d065aaa27f3aaceaf60c1f0e0ac09e1cb9eb8ed28e7bcdaa52129cffc7f4b04
tree-sitter-elixir 0.3.5 66dd064a762ed95bfc29857fa3cb7403bb1e5cb88112de0f6341b7e47284ba40
EOF
