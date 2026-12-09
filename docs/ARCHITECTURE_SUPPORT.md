# Station architecture support

## Supported target architectures

The OceanMail Station (the Rust daemon `oceanmail-station` and the evidence
binaries) is supported on:

- **x86_64 (`x86_64-unknown-linux-gnu`)** — development and CI.
- **aarch64 / ARM64 (`aarch64-unknown-linux-gnu`)** — the onboard, per-vessel
  Station target. OceanMail is standardizing onboard ship Stations on ARM-based
  devices, the same hardware class HERMES stations run on (Raspberry Pi and
  similar). This is a first-class target, not a best-effort port.

Both are built and tested on every change by
[`.github/workflows/rust-cross-arch.yml`](../.github/workflows/rust-cross-arch.yml),
which runs the full `cargo build --all-targets` and `cargo test --all-targets`
on GitHub-hosted **native** `ubuntu-24.04` and `ubuntu-24.04-arm` runners (real
ARM hardware, not emulation).

## Portability notes

A source review (2026-12-03) found the Station Rust free of
architecture-specific assumptions:

- No endianness-dependent code: SQLite manages its own on-disk byte order, and
  all wire/evidence interchange is JSON text.
- No `char`-signedness assumptions and no `std::mem::transmute`, `#[repr(C)]`
  FFI structs, or `#[cfg(target_arch)]` branches.
- The only `libc` call is `geteuid()` (`src/auth.rs`), whose return type
  (`uid_t` = `u32`) is identical across Linux targets.
- `rusqlite` with the bundled SQLite feature compiles its C on the target via
  the `cc` crate, so a C compiler for the target is required to build (present
  on the GitHub-hosted runners used above).
- `liblzma` (station #111, xz OCP mail items) builds its bundled liblzma C
  source the same way (`static` feature) and is used only through the crate's
  safe stream API. The xz format is byte-oriented and fixed across targets.
  Same-bytes output across amd64 and arm64 is expected from one pinned liblzma
  version but is not checked by a test; only same-target determinism is.

If a future change adds FFI, raw byte parsing of a binary wire format, or
pointer-width-dependent casts, add an explicit portability note here and ensure
the aarch64 CI job still passes.

## Not yet covered

The boat packages and the two-Station OCP mail test run on native arm64
runners (`station-debs.yml`). Other laboratory images under `lab/` are not
validated for arm64; this document covers the Station Rust components.
