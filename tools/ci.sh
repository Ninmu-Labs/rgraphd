#!/usr/bin/env bash
# Everything that has to pass before a change is merged, in about three minutes. Leaves nothing in
# the home directory: Blood, its packages and its cache go to a temporary one, and clang too if there is none.
set -euo pipefail
cd "$(dirname "$0")/.."
missing=
for command in curl git python3 sha256sum tar; do
  command -v "$command" >/dev/null || missing+=" $command"
done
if [ -n "$missing" ]; then
  echo "Install these on the runner first:$missing" >&2
  exit 127
fi
HOME=$(mktemp -d); export HOME
trap 'rm -rf "$HOME"' EXIT
export PATH="$HOME/.blood/bin:$PATH"

step() { echo; echo "== $*"; "$@"; }
# Blood needs clang 16 or newer.
if ! clang -dumpversion 2>/dev/null | awk -F. '{ exit !($1 >= 16) }'; then
  step ./fetch-clang.sh "$HOME/clang"
  export PATH="$HOME/clang/bin:$PATH"
fi
step ./fetch-blood.sh
step ./fetch-grammars.sh
step blood pkg fetch
step blood check .
step blood test .
step blood build . -o build/rgraphd --opt 3 --lto thin
step python3 tools/hostile.py build/rgraphd
step python3 tools/serve.py build/rgraphd
