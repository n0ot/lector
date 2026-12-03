# Deferred roadmap triage

[Issue #59](https://github.com/n0ot/lector/issues/59) reviewed the deferred
candidates against `82d7daec4c84f2d72abd056d928ad4b48d2b282d`. The existing
composition and packaging changes cover the concrete cases identified in the
roadmap. The reproduced scheduler allocation overage warrants focused attribution
before using the full benchmark gate for another optimization experiment.

## Composition measurements

The checked-in [benchmark fixture](../../src/bin/lector-harness/ghostty_bench.rs)
composes alternating 24 × 80 scenes with negatively positioned and clipped
panes, plain and styled text, and a full-width linked row. The overlay variant
adds two intersecting layers inserted out of z-order, including a clipped layer
and linked text. Fixtures are modeled with terminal bytes. The timing and
allocation counts cover `PresentedScene::compose`. Scene construction and VT
rendering and replay run outside the measurement. The benchmark checks the
expected cells and verifies the rendered output of every frame.

| Workload | p50 range (µs) | p95 range (µs) | Allocations per frame | Allocated bytes per frame | Verified frames per run |
| --- | ---: | ---: | ---: | ---: | ---: |
| Split panes | 9.208–9.250 | 9.334–9.750 | 50 | 139,624 | 10,000 |
| Split panes with overlays | 9.750–10.083 | 9.875–10.500 | 64 | 140,092 | 10,000 |

The table uses all three measured repetitions after one full warmup. Output
was 30,150,000 bytes for panes and 31,640,000 for overlays in each measured run.
`CellSnapshot` (Lector's `Cell`) measured 72 bytes with 8-byte alignment.
`StyleSnapshot` measured 21 bytes, `Option<String>` 24 bytes, and `RowSnapshot`
16 bytes. These are inline sizes and exclude separately allocated data such as
linked URLs and the row's cell vector.

The full baseline check reported two failures. Both scheduler workloads
(`event-boundary-coalescing` and `backpressure-recovery`) allocated 17,913,552
bytes against a 14,000,000-byte limit, matching [issue #139's clean-base
result](https://github.com/n0ot/lector/issues/139#issuecomment-7365049393).
All raw runs repeated those counts. Both fixtures build blank batches outside
the allocation fence and measure enqueue and drain, so the evidence supports
measuring those operations separately with the existing budget. It gives no
attribution to `blit_surface`, and budget changes need independent evidence.

## Candidate decisions

- **Row sharing and clipped copies are implemented.** The [row-mutation
  experiment](../../benchmarks/results/row-mutation-01a7858/README.md) measured
  roughly 21–22% lower split-scene elapsed time after hoisting row mutation.
  [PR #92](https://github.com/n0ot/lector/pull/92) later added full-width row
  sharing and `clone_from_slice` on visible partial ranges.
  [`compose` and `blit_surface`](../../src/presentation.rs) now share a covering
  first pane and exact-width rows, detach partial targets only for visible
  writes, preserve wrapping when the source spans the viewport, and apply
  overlays in stable z-order. Keep the current implementation.
- **Cell layout and hyperlink storage stay deferred.** Rows already skip
  physical comparisons through `Arc` identity. The compact comparison sidecar
  from [issue #139](https://github.com/n0ot/lector/issues/139) was reverted after
  much slower scrolling and structural edits, with no repeatable qualifying
  gain. This capture measures aggregate composition costs for one limited link
  pattern. A separate storage experiment needs profiling that attributes cost
  to layout or link ownership under representative link density. Change one
  mechanism at a time and preserve `CellSnapshot` serialization, wide and
  continuation cells, style and link identity, clipping, and layer order.
- **Event loop and module splits stay deferred.**
  [`main` and `do_events`](../../src/main.rs) distinguish process setup and
  final cleanup from polling, but `do_events` also owns descriptor guards,
  signal handoff, startup activation and the shutdown fence. Any extraction
  must preserve spawning the PTY child before worker startup, startup-frame
  publication before the hook, reverse guard drop order, cleanup before
  signal re-raise, and bounded PTY/input turns with pending-read carryover.
  [`presentation.rs`](../../src/presentation.rs) has potential seams around
  physical lifecycle and renderer/oracle code, with scene and receipt types
  shared across them. The [Ghostty wrapper](../../crates/lector-ghostty/src/lib.rs)
  already isolates declarations in `ffi.rs`. `StreamObserver` and snapshot
  normalization are possible seams, but stream boundaries, row cache
  publication and thread-bound handle lifetimes still meet in `Terminal`.
  These boundaries identify possible places for a future targeted change.
- **Keep test support local to its semantics.** The saturating `Rc<Cell<u128>>`
  clock in [`tests/app.rs`](../../tests/app.rs) matches the clock in the
  [script harness](../../src/harness.rs) and the advancing clock in
  [tmux prefix tests](../../tests/tmux_prefix.rs). The
  [overlay clock](../../tests/compositor_overlays.rs) remains at zero. App tests
  record speech state and control writes and flushes. Script tests consume
  speech in order, and the overlay builder uses its own dimensions and silent
  driver. Sharing an advancing clock is feasible if a future change needs it.
  App's Lua REPL cases form a plausible module boundary. Keep them in the App
  target unless a focused change warrants moving them and retaining the
  existing fixture semantics.
- **Keep FNV ownership local.** The whole-byte loops in
  [View](../../src/view.rs), [presentation](../../src/presentation.rs),
  [diagnostics](../../src/diagnostics.rs) and the
  [Ghostty wrapper](../../crates/lector-ghostty/src/lib.rs) use the same FNV-1a
  step for row hashes, media identity, or byte diagnostics. The
  [terminfo digest](../../src/pty.rs) inserts field separators and the
  [TTS build stamp](../../crates/lector-tts/build.rs) skips carriage returns.
  If application callers need to converge, a private application-crate helper could preserve
  their exact byte streams. Exporting the loop from Ghostty would make an
  unrelated algorithm part of that independently packaged crate's public API.
  A shared crate or build dependency carries more cost than these short loops.
- **Keep the existing harness packaging.** The
  [manifest](../../Cargo.toml) gates `lector-harness` on `test-tools`. Its
  self-dev-dependency enables the fixture for integration tests using
  `CARGO_BIN_EXE_lector-harness`. [PR #94](https://github.com/n0ot/lector/pull/94)
  removed the fixture binary from normal installs. The ordinary release build
  built `lector`, and the explicit feature build added `lector-harness`.
  Release CI selects `lector` from Cargo's artifacts. `cargo ghostty-bench`
  uses [xtask](../../xtask/src/main.rs) to select the feature and binary, and
  the [Docker runner](../../scripts/test-real-tmux-docker) and ordinary CI use
  nextest to discover the integration targets. A checkout install into a fresh
  temporary root installed only `lector`. A separate crate would require
  replacing or rewiring the fixture path used by those tests. The standalone
  Ghostty bootstrap packaging work in issue #56 solves a different boundary.
- **Keep the current documentation and view names.** The
  [README](../../README.md) already leads with install, run and first keys, then
  links to topic guides. The [documentation index](../README.md) and the
  [architecture source map](architecture.md#source-map) already distinguish
  users, protocol authors and contributors after [PR #77](https://github.com/n0ot/lector/pull/77) and
  [PR #84](https://github.com/n0ot/lector/pull/84). `view.rs` owns terminal and accessibility model state, while
  `views/` owns controllers, concrete surfaces and the stack. The attempted
  lookup refactor in [issue #12](https://github.com/n0ot/lector/issues/12)
  made a hidden placeholder visible during portal lookup and was abandoned.
  The current paths communicate the distinction. A move would need a concrete
  navigation or ownership improvement.
- **Keep the parked items parked.** The composition fence does not measure clock
  width, clock dispatch, or map costs. `View::install_presented_frame` validates
  the history basis, may reuse committed history, and filters fields against
  the accessibility epoch and application policy floor. The live frame and
  installed fields therefore require distinct treatment. Uniform module style
  and workflow or script naming have no demonstrated payoff here. Base64
  production consolidation landed in [PR #10](https://github.com/n0ot/lector/pull/10).
  Keep the benchmark's fixture encoder independently owned.

## Reproduction

Apple M1 Pro, 32 GiB, macOS 27.2.1 (26B131), `aarch64-apple-darwin`,
`rustc 1.100.1 (20ddd0171 2026-11-25)` with LLVM 23.1.5, and the verified
Ghostty 1.0.0 ReleaseFast prebuilt artifact. Run sequentially with a quiet
build host. Set `GHOSTTY_PREBUILT_ROOT` to an absolute verified prebuilt root,
such as the main checkout's `target/ghostty-prebuilt`, and use the named source
revision above.

```sh
export LECTOR_GHOSTTY_OPTIMIZE=ReleaseFast
cargo build -r --locked
cargo build -r --locked --features test-tools --bin lector-harness
out=$(mktemp -d)
bench=target/release/lector-harness
for run in warmup run1 run2 run3; do
    "$bench" ghostty-bench --output "$out/$run.json"
done
"$bench" ghostty-bench --self-test --output "$out/self-test.json"
"$bench" ghostty-bench --check-baseline benchmarks/ghostty-release-baseline-macos-aarch64.json \
    --output "$out/gate.json"
```

Inspect `compositor_workloads` for `split-scene-panes` and
`split-scene-overlays`. Divide each run's allocation totals by `iterations` to
get per-frame values. The self-test and all four raw captures completed, and
the baseline invocation exited 1 with the scheduler failures above.

For the layout probe, save this temporary source as
`examples/triage_cell_layout.rs`, run
`cargo run -r --locked --example triage_cell_layout`, and remove the example.

```rust
use lector::terminal::{Cell, Row, Style};
use std::mem::{align_of, size_of};

fn main() {
    println!("Cell {} bytes, alignment {}", size_of::<Cell>(), align_of::<Cell>());
    println!("StyleSnapshot {} bytes", size_of::<Style>());
    println!("Row {} bytes", size_of::<Row>());
    println!("Option<String> {} bytes", size_of::<Option<String>>());
}
```

The release build succeeded with the verified artifact. The ordinary host suite
passed 1,645 tests with 31 skipped, including the expected native speech and
external tmux skips. The checkout install confirmed `bin/lector` was the only
installed executable.

```sh
cargo nextest run -r --locked --workspace --all-targets --all-features
install_root=$(mktemp -d)
cargo install --locked --offline --no-track --path . --root "$install_root"
find "$install_root/bin" -type f -exec basename {} \;
```
