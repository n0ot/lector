# Building

Lector's terminal engine is `libghostty-vt`, the terminal core of Ghostty. An
ordinary Cargo build downloads it, verifies it, builds it, and links it
statically. You do not install Ghostty or Zig yourself, and the finished
`lector` binary needs neither at run time.

- [Build from a fresh clone](#build-from-a-fresh-clone)
- [Supported targets](#supported-targets)
- [What the build downloads](#what-the-build-downloads)
- [Offline and packaged builds](#offline-and-packaged-builds)
- [Static linking](#static-linking)
- [Troubleshooting](#troubleshooting)
- [Upgrading Ghostty or Zig](#upgrading-ghostty-or-zig)
- [CI caches](#ci-caches)

## Build from a fresh clone

You need:

- [rustup](https://rustup.rs/), which selects the tested Rust version from
  `rust-toolchain.toml` on every platform, including Alpine. Rust 1.100 is the
  minimum version declared in the workspace manifests.
- `curl`, `tar`, and either `shasum` or `sha256sum`.
- On Linux, a C compiler (`build-essential` on Debian-family systems or
  `build-base` on Alpine). GNU/Linux hosts use the pinned Zig compiler for
  musl C dependencies; installing a system musl toolchain is unnecessary.
- On macOS, the Xcode command line tools. Zig uses the macOS SDK that
  `xcrun --sdk macosx` reports.

Build and install with ordinary Cargo commands on macOS, Ubuntu and other
glibc distributions, or Alpine:

```sh
cargo build --locked --release
cargo install --locked --path .
```

Cargo selects the native CPU and operating system. The executable links the
system C runtime dynamically, including musl on Alpine. No setup script,
checkout-local configuration, or environment exports are required. Explicit
cross compilation can still use Cargo's `--target` option.

To install the result, see the [README](../../README.md#install).

To debug the terminal engine itself, build it unoptimized:

```sh
LECTOR_GHOSTTY_OPTIMIZE=Debug cargo build --locked
```

Otherwise both debug and release Rust builds share one optimized
(`ReleaseFast`) engine build, so the engine is compiled only once.

## Supported targets

Native supported targets:

- `aarch64-apple-darwin`
- `x86_64-apple-darwin`
- `aarch64-unknown-linux-gnu`
- `x86_64-unknown-linux-gnu`
- `aarch64-unknown-linux-musl` (Alpine)
- `x86_64-unknown-linux-musl` (Alpine)

CI checks native dynamic libc linkage on Ubuntu ARM64 and x86-64 and with
Alpine using the same pinned rustup toolchain. The complete workspace suite runs on both Ubuntu
architectures. External tmux integrations run only inside Docker. Intel
macOS builds after merges to `master` and on manual runs; pull requests do
not wait for its retiring runners.

The optional static Linux targets are `aarch64-unknown-linux-musl` and
`x86_64-unknown-linux-musl`. CI checks their static PIE linkage and LuaJIT
unwind compatibility, and release builds publish static musl archives
alongside the glibc builds (see
[Cutting a release](../../CONTRIBUTING.md#cutting-a-release)).

The build also recognizes Alpine's distribution-specific target aliases.
Other targets fail early with the supported target list.

## What the build downloads

On the first build, Cargo:

1. Downloads the official Zig 0.17.0 for your machine and verifies its
   checksum.
2. Downloads the pinned Ghostty source and its dependency archive, and
   verifies both checksums.
3. Builds the static library with Zig, using only those verified archives.

Later builds check the cached library's checksum and metadata and reuse it
without running Zig.

Everything lands under `target/`:

| Path | Contents |
| --- | --- |
| `target/toolchains/zig/0.17.0` | The Zig toolchain |
| `target/ghostty-source` | Downloaded source archives |
| `target/ghostty-zig-cache/<zig-version>/` | Zig's own compiler caches |
| `target/ghostty-prebuilt/<rust-target>/<Debug\|ReleaseFast>/` | The verified static library |

### Pinned versions

| Input | Pin |
| --- | --- |
| `lector-ghostty` adapter | Version pinned by `Cargo.lock`, from this repository |
| libghostty-vt | `1.0.0`, tag `vt-1.0.0`, commit `0fa3d577a5614150ff8e2c152de5fb9d5c6d2dec` |
| Source archive SHA-256 | `4a6ef758be721923e1969e7b81b443dcc92d8dd3fb5a39600c03a8817a753676` |
| Dependency archive SHA-256 | `4d5ea5e448e4c7ea8fb55ccbaa8668f2a97d44f438cee831e2b7ecd162d85c29` |
| Zig | exactly `0.17.0` |

Archives come from `https://release.files.ghostty.org/libghostty-vt/1.0.0/`.

Lector targets the stable libghostty-vt C ABI, `>=1.0.0, <2.0.0`. That
version is independent of the Ghostty application's version. Builds never
pick up a newer release on their own, and never fall back to a system
library.

### Environment variables

| Variable | Effect |
| --- | --- |
| `LECTOR_GHOSTTY_OPTIMIZE` | `Debug` builds an unoptimized engine. |
| `LECTOR_GHOSTTY_BUILD_ROOT` | Where downloads and builds go. Defaults to the workspace `target`. |
| `LECTOR_TOOLCHAIN_ROOT` | Where Zig is installed. |
| `GHOSTTY_PREBUILT_ROOT` | Where the verified static library is read from. |

### Useful commands

- `cargo ghostty-check` builds and verifies both engine profiles, runs the
  build-information tests, and checks the linked result.
- `scripts/check_build_paths.sh` confirms that, once both profiles exist,
  ordinary Cargo commands reuse them without downloading or rebuilding.
- `scripts/bootstrap_ghostty.sh --optimize ReleaseFast` runs the download and
  build step alone. It uses a matching Zig on `PATH` if there is one.

The bootstrap code ships inside `crates/lector-ghostty/bootstrap`, so the
adapter crate builds without the rest of this repository.

## Offline and packaged builds

An offline build needs the verified library in place before Cargo runs:

1. With network access, run the bootstrap (or a normal build).
2. Keep `target/ghostty-prebuilt`.
3. Build offline.

If your packaging rules do not allow build inputs under `target`, point to a
read-only copy:

```sh
GHOSTTY_PREBUILT_ROOT=/opt/lector/ghostty-prebuilt \
  cargo build --locked --release
```

Each profile directory must contain `static-lib/libghostty-vt.a` and the
`lector-ghostty-build.txt` metadata the bootstrap wrote. The build rejects or
rebuilds a library whose commit, Zig version, target, optimization level, ABI
probe, or checksum does not match. Dropping in a system library is not
supported.

## Static linking

Native builds dynamically link the platform's C runtime. On Linux,
`cargo ghostty-check` verifies an ELF interpreter and a shared libc dependency.
On macOS the binary uses Apple's system libraries. `libghostty-vt` remains
statically bundled on every platform, so it is never a separate installation
requirement.

A dynamically linked Linux binary needs a compatible host libc; building on
a newer glibc distribution can require a newer glibc than older systems
provide. A musl binary is useful when distributing one self-contained Linux
executable across different distributions.

### Optional static Linux builds

On a Linux host using rustup, install the desired standard library and build
through the explicit static helper:

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
scripts/cargo-musl build --locked --release --bin lector
```

The executable is under `target/<target>/release/lector`. The helper selects
static musl, uses the pinned Zig C compiler/linker for cross builds, and
preserves caller Rust flags. The same command works natively on Alpine.
Use `CARGO_BUILD_TARGET` or `--target` for another supported musl architecture.

Verify the optional path with:

```sh
scripts/cargo-musl ghostty-check
scripts/cargo-musl test --locked --test core eh_frames::
```

Static musl cannot load native shared-library modules. Pure Lua modules and
external speech services remain available. User/group and DNS lookup behavior
follows musl. CPU and kernel requirements still apply. macOS does not support
a fully static system C runtime.

For static cross builds, Rust's bundled LLVM unwinder accepts individual
DWARF frame descriptions, while GNU-style C callers such as LuaJIT supply
whole tables. `build_support/eh_frames.c` adapts that boundary only for
explicit static musl builds. JIT compilation and exception unwinding stay
enabled. Native dynamic builds use the system compiler and unwinder.

## Troubleshooting

**The first build fails.** The error names the step that failed: a download,
a checksum, the toolchain, or the Zig build. Fix that and run the same Cargo
command again.

**Checksum failure.** This is fatal on purpose. Delete only the cached
download it names, under `target/toolchains` or `target/ghostty-source`, and
retry on a network you trust. Do not bypass verification.

**Metadata mismatch.** The cached library was built for a different commit,
Zig version, target, or profile. The next build regenerates it.

**macOS: `rust-objcopy` cannot load `libLLVM.dylib`.** Run
`rustup component add llvm-tools` from the checkout and retry. This is a Rust
toolchain issue, unrelated to Ghostty. Do not change library search paths.

**Checking the result.** A release binary should show no `libghostty-vt` in
`otool -L` or `ldd`. `cargo ghostty-check` verifies this for you.

## Upgrading Ghostty or Zig

Treat an upgrade as one reviewed change. Never bump one input on its own.

1. Update the Ghostty commit, archive checksums, and Zig version and
   checksums in `build_support/ghostty.rs` and the bootstrap scripts.
2. Run `cargo ghostty-check` to rebuild both profiles. The C probe must
   compile against the new headers before Rust links.
3. Run formatting, Clippy, the full test suite, the recording and harness
   corpus, the ASAN wrapper tests, and `cargo ghostty-bench`.
4. Review any C API or behavior change, and extend the adapter and fixtures
   to match. Do not add a third-party wrapper or a fallback parser.
5. Update the pins on this page and the checked-in benchmark report in the
   same commit.

## CI caches

CI keeps Cargo output in `target/cargo`, separate from the verified Ghostty
and Zig archives. Cache misses never fail a build, and restored native
artifacts are always re-verified before use.

- **Cargo cache.** Keyed by compiler version, runner OS/architecture, Rust
  target, profile/features, lockfile, Cargo config, and native build inputs
  (Alpine gets its own cache identity). Workspace source edits do not
  invalidate dependency caches; the cache action prunes workspace output
  before saving. If you add a native build helper or change workflow
  profiles/features, update `.github/scripts/cargo_cache_key.py`.
- **Ghostty/Zig cache.** Keyed by runner OS/architecture, target, and
  bootstrap inputs (bootstrap scripts, `build_support/ghostty.rs`, the
  adapter's `build.rs`, and its ABI probe). Rust source edits never
  invalidate it.
- **Docker test cache.** Split into a Ghostty/Zig cache (same inputs as above)
  and a Cargo snapshot cache keyed by container image, platform, compiler,
  lockfile, manifests, build scripts, and Docker helpers. If you add a build
  helper used in Docker tests, register it in
  `.github/scripts/tmux_cache_key.py`.

The `Cache retention` workflow runs after builds, daily, and on manual
dispatch. It deletes caches belonging to closed pull requests and keeps the
two newest Docker compilation snapshots per branch and build identity, while
preserving open PR, Cargo dependency, and Ghostty/Zig caches. It always runs
default-branch code.

Preview proposed deletions without changing GitHub:

```bash
python3 .github/scripts/cache_retention.py --repo OWNER/REPO
```

Pass `--apply` to delete only those cache IDs (closed PR state is re-checked
before deletion).
