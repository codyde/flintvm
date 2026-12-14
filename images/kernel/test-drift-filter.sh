#!/usr/bin/env bash
# Unit test for images/kernel/filter-drift.awk.
#
# The filter must drop compiler/toolchain probes but keep every real feature
# difference, including added and removed symbols.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

cat >"$tmp/diff" <<'SAMPLE'
CC_VERSION_TEXT "Ubuntu clang version 18.1.3" -> "Ubuntu clang version 23.1.5"
CC_IS_CLANG y -> n
CC_HAS_ASM_GOTO_OUTPUT y -> n
CLANG_VERSION 180103 -> 230105
LLVM_VERSION 0 -> 230105
GCC_VERSION 0 -> 140000
AS_VERSION 180103 -> 230105
LD_VERSION 0 -> 230105
TOOLCHAIN_HAS_OBJTOOL y -> n
PAHOLE_VERSION 0 -> 110001
RUSTC_VERSION 0 -> 109000
RUSTC_LLVM_VERSION 0 -> 190001
RUSTC_HAS_FILE_AS_C_STR n -> y
CFI_ICALL_NORMALIZE_INTEGERS_RUSTC y -> n
RUST_IS_AVAILABLE n -> y
NFT_MASQ n -> y
NFT_REDIR n -> y
+CONFIG_NFT_FIB_INET
-CONFIG_IP_NF_FILTER
CONFIG_NFT_NAT y -> n
SAMPLE

expected="$tmp/expected"
cat >"$expected" <<'EXPECTED'
NFT_MASQ n -> y
NFT_REDIR n -> y
+CONFIG_NFT_FIB_INET
-CONFIG_IP_NF_FILTER
CONFIG_NFT_NAT y -> n
EXPECTED

awk -f "$here/filter-drift.awk" "$tmp/diff" >"$tmp/got"
if ! diff -u "$expected" "$tmp/got"; then
    echo "FAIL: drift filter kept/dropped the wrong lines" >&2
    exit 1
fi

# A diff containing only toolchain probes must filter to nothing.
cat >"$tmp/toolchain-only" <<'TOOL'
CC_VERSION_TEXT "gcc 14" -> "clang 23"
CLANG_VERSION 0 -> 230105
LLVM_VERSION 0 -> 230105
GCC_VERSION 0 -> 140000
RUSTC_HAS_FILE_WITH_NUL y -> n
RUST_HAS_COERCE_POINTEE y -> n
AS_VERSION 0 -> 230105
LD_VERSION 0 -> 230105
PAHOLE_VERSION 0 -> 110001
TOOL
if [ -n "$(awk -f "$here/filter-drift.awk" "$tmp/toolchain-only")" ]; then
    echo "FAIL: toolchain-only drift was not filtered" >&2
    exit 1
fi

echo "PASS: drift filter keeps feature changes and drops toolchain probes"
