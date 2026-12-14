# Keep only real feature drift from `scripts/diffconfig`.
#
# olddefconfig derives a number of symbols purely from whichever compiler and
# tooling happens to be on PATH (clang/LLVM/gcc versions, rustc probes, pahole,
# assembler/linker versions). Those say nothing about the guest feature set and
# make CI runners differ from the pinned Mac-built Image. Strip only those.
#
# Everything else -- including CONFIG_RUST itself, any target/feature symbol, and
# added/removed symbols -- passes through and fails the build.
{
    line = $0
    s = line
    sub(/^[ \t]+/, "", s)
    sub(/^[+-]/, "", s)
    sub(/^#?[ \t]*CONFIG_/, "", s)
    # diffconfig emits "SYM old -> new", "SYM=value" or similar.
    sub(/[ =:].*/, "", s)

    if (s ~ /^(CC|CLANG|GCC|LLVM|RUSTC|RUST|AS|LD|TOOLCHAIN)_/) next
    if (s == "PAHOLE_VERSION") next
    if (s ~ /_RUSTC$/) next
    print line
}
