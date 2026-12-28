#!/usr/bin/env bash
# Puts clang 18 in the directory given, for machines that have none, without needing root: about
# 85 MB from conda-forge, each file checked. It uses the C library and linker of the machine.
set -euo pipefail
to=${1:?usage: fetch-clang.sh DIRECTORY}
[ "$(uname -sm)" = "Linux x86_64" ] || { echo "No clang to fetch for $(uname -sm): install clang 16 or newer" >&2; exit 1; }
command -v ld >/dev/null || { echo "No linker here: install build-essential or the like" >&2; exit 1; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
curl -fsSL -o "$tmp/micromamba" https://github.com/mamba-org/micromamba-releases/releases/download/2.10.0-1/micromamba-linux-64
echo "73ffc9f5294c552c6abf3c647a014e3076a19e6dccd01286302e923a1cba9d1d  $tmp/micromamba" | sha256sum -c --quiet
chmod +x "$tmp/micromamba"
echo @EXPLICIT >"$tmp/list"
while read -r name sum; do
  echo "https://conda.anaconda.org/conda-forge/linux-64/$name#sha256:$sum" >>"$tmp/list"
done <<'EOF'
libgcc-16.2.0-ha9f2e26_10.conda 33ebbb8512f7df4586553b20f8b3639cb7c317eff04f77157a24d5c5d9b7f108
libstdcxx-16.2.0-h934c35e_10.conda e1f2d7ab4cbb175629a609b0386d20db4ef0b7da3dcf2775c130fd0a994ddb44
icu-79.1-py314hb486520_0.conda 9a339bedff62e63bb949383edc656956abef1f23663c879f7fcb66a004a18ef9
libiconv-1.18-h0cb94f2_3.conda f943117edb9cd4d9c61cc972eee5a34291dc55ea7a6e9e38da104995841cbcb6
liblzma-5.8.5-h7cc23a3_0.conda 1c8eed71afb44eb91bb021853327bf9ae32d42087cb099a2af129000b1cebabb
libzlib-1.3.2-hc0fcb76_4.conda 0b0ff174da9faea7d76cbb844cc6bc566a1bb2ab7a03d1d4d2959ea984d247c3
libxml2-16-2.15.4-h8e18bcb_2.conda 3b856d9f0aebb61e94c5ad92796f176438f62e14054f2ce98674fabbab37adb3
libxml2-2.15.4-he62e462_2.conda e1984aba9fc49279cc458bb9871f89f2a8dec244bcb2db3e33a71bf079907ec4
zstd-1.6.0-h5c3369b_0.conda 9be09472e95d66a2785b4cea74e7705b3da1e31202d5fcf6127aaa4d8557eb61
libllvm18-18.1.8-default_h52875ef_13.conda 0e49a7c75f80589bc774ad6def4208102435bcd3653e8c9918737690e2ac8748
libclang-cpp18.1-18.1.8-default_h99862b1_18.conda c54c902679012a22ed1727d5a5b87b0e46727d1e2b201e3a79c19188fbb5b829
clang-18-18.1.8-default_h99862b1_18.conda 1d9e3e5b32e25aa4bfb313d7930056913679f68f0661a605eb943aba6551ba0d
clang-18.1.8-default_h36abe19_18.conda b5c165b748f2995224dec1856ed48d2d734d87fa2f17975ff2c9b704c87b21f6
EOF
"$tmp/micromamba" create -y -q --no-rc --no-env -r "$tmp/root" -p "$to" --file "$tmp/list" ||
  { echo "clang could not be fetched from conda.anaconda.org, or a checksum was wrong" >&2; exit 1; }
"$to/bin/clang" --version
