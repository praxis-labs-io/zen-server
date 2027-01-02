# Shipped notices

`just notices` combines these texts with every registry package in `Cargo.lock`, including target-specific and build dependencies. It reads full LICENSE/COPYING/NOTICE files from Cargo's downloaded sources and fails if none exist. It needs Cargo, jq, and Unix tools. The result is embedded in `hc --licenses` and shipped in release archives.

Non-Cargo inputs are checked in so regeneration doesn't depend on a license server:

- `ghostty.txt`: Ghostty's MIT license. libghostty-vt is built from [zen-ghostty at a70c9571ce745eaa10d4b1f81b8daa6cd5059d03](https://github.com/praxis-labs-io/zen-ghostty/tree/a70c9571ce745eaa10d4b1f81b8daa6cd5059d03), the `vendor/ghostty` submodule: a fork of [Ghostty](https://github.com/ghostty-org/ghostty) 1.4.0 (commit `83fb95624b04`) with changes under the same license.
- `simdutf.txt`, `highway.txt`, `wuffs.txt`: the libraries built into libghostty-vt, at the versions pinned by Ghostty.
- `zig.txt`: Zig 0.17.0 compiler_rt.
- `uucode*.txt`: [uucode at ea62149739404a73c202b48a33bf6dd2af4bd9b0](https://github.com/jacobsandlund/uucode/tree/ea62149739404a73c202b48a33bf6dd2af4bd9b0), its `LICENSE.md` and both files in `licenses/`. Include the Hoehrmann decoder notice conservatively alongside the Unicode tables; both are part of the imported module.
- `musl.txt`: [musl v1.2.5 COPYRIGHT](https://github.com/ifduyue/musl/blob/v1.2.5/COPYRIGHT). Rust 1.95.0's `src/ci/docker/scripts/musl.sh` and `musl-toolchain.sh` select 1.2.5 with security patches for the release Linux targets. The patches do not replace its license.
- `rust.txt`: Rust 1.95.0's installed `share/doc/rust/COPYRIGHT-library.html`, converted to plain text, followed by `library/compiler-builtins/LICENSE.txt` from the same toolchain's rust-src. These cover the standard library and compiler runtime, which Cargo.lock does not list.

Windows archives also carry Microsoft's ConPTY LICENSE and NOTICE from `distribution/windows/`, checked against the pinned package by `scripts/fetch-conpty.ps1`.

Core ships no GUI bundle, icons, fonts, artwork, or sounds. Ghostty's GUI assets and other GUI dependencies (including fonts) are not part of libghostty-vt's build. QuickJS, taffy, Lucide, Feather, and LobeHub are not used by core.

When changing Ghostty, Rust, Zig, or release targets, review this list and refresh the affected texts before running `just notices`. Cargo dependency additions without notices fail the license test, as do changed or missing checked-in non-Cargo texts. This is a coverage check, not automatic discovery of newly linked native libraries.
