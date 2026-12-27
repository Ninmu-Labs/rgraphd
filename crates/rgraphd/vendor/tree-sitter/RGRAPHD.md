# tree-sitter 0.25.10, patched for rgraphd

The crate from crates.io, with changes for indexing speed. The parser itself is unchanged and
produces the same trees.

- `src/rgraphd.c` (new) wraps `src/lib.c`: a per-thread allocator, reference counts without atomic
  instructions, and a `length_add` that avoids a store-forwarding stall.
- `binding_rust/build.rs` compiles `src/rgraphd.c` instead of `src/lib.c`.
- `binding_rust/lib.rs` frees strings with the matching function, has no `set_allocator`, and only
  `Language` is `Send` and `Sync`: parsers and trees must stay on the thread that made them.
- `Cargo.lock` and `Cargo.toml.orig` are left out; `LICENSE` is added from the upstream repository.

To update: copy the new release here and apply these changes again. `Cargo.toml` at the top of this
repository points here with `[patch.crates-io]`.
