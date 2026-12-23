#[allow(dead_code)]
#[path = "../crates/lector-ghostty/build.rs"]
mod ghostty_build_script;

#[allow(dead_code)]
#[path = "../build_support/ghostty.rs"]
mod ghostty;

#[test]
fn ghostty_dependency_and_source_revisions_are_exactly_pinned() {
    assert_eq!(
        ghostty::GHOSTTY_COMMIT,
        "0fa3d577a5614150ff8e2c152de5fb9d5c6d2dec"
    );
    assert_eq!(
        ghostty::GHOSTTY_ARCHIVE_SHA256,
        "4a6ef758be721923e1969e7b81b443dcc92d8dd3fb5a39600c03a8817a753676"
    );
    assert_eq!(ghostty::GHOSTTY_VERSION, "1.0.0");

    let manifest = include_str!("../Cargo.toml");
    assert!(!manifest.contains("ghostty-vt ="));
    let dependency = manifest
        .lines()
        .find(|line| line.starts_with("lector-ghostty = {"))
        .expect("Ghostty workspace dependency");
    assert!(dependency.contains("path = \"crates/lector-ghostty\""));
    assert!(!manifest.contains("optional = true"));
    assert!(!include_str!("../build.rs").contains("CARGO_FEATURE_GHOSTTY_VT"));
    assert!(!manifest.contains("libghostty-vt ="));

    let lockfile = include_str!("../Cargo.lock");
    assert!(lockfile.contains("name = \"lector-ghostty\""));
    assert!(!lockfile.contains("name = \"libghostty-vt\""));
    assert!(!lockfile.contains("name = \"libghostty-vt-sys\""));
}

#[test]
fn tts_host_is_registry_publishable_and_matches_the_pinned_upstream() {
    let root_manifest = include_str!("../Cargo.toml");
    let dependency = root_manifest
        .lines()
        .find(|line| line.starts_with("tts = {"))
        .expect("TTS workspace dependency");
    assert!(dependency.contains("package = \"lector-tts\""));
    assert!(dependency.contains("path = \"crates/lector-tts\""));
    assert!(!root_manifest.contains("lector-tts-backend"));
    assert!(!root_manifest.contains("git = \"https://github.com/ndarilek/tts-rs\""));

    let backend_manifest = include_str!("../crates/lector-tts/Cargo.toml");
    assert!(backend_manifest.contains("name = \"lector-tts\""));
    assert!(backend_manifest.contains("name = \"tts\""));
    assert!(backend_manifest.contains("name = \"lector-tts\"\npath = \"src/main.rs\""));
    assert!(backend_manifest.contains("version = \"0.27.0\""));
    assert!(backend_manifest.contains("revision = \"8fbcb720cb86c5166a9ed46272e3777f742da18e\""));
    assert!(!backend_manifest.contains("publish = false"));

    let tts_build = include_str!("../crates/lector-tts/build.rs");
    assert!(tts_build.contains("2f1e79ea5e13c82b3e5a57c8ae170291da88d9ae"));
    assert!(tts_build.contains("ee9672a4bd84954b2d68801da1c311238389e752f56f0a0076d1c3bfecc737a3"));
    assert!(tts_build.contains("orator_options_sha256"));
    assert!(tts_build.contains(ghostty::REQUIRED_ZIG_VERSION));
    assert!(tts_build.contains("abi/orator_abi_probe.c"));
    assert!(tts_build.contains("ORATOR_PREBUILT_ROOT"));
}

#[test]
fn default_install_selects_only_lector() {
    let manifest = include_str!("../Cargo.toml");
    let binaries: Vec<_> = manifest.split("[[bin]]").skip(1).collect();
    assert_eq!(binaries.len(), 2);
    assert!(manifest.contains("autobins = false"));
    assert!(manifest.contains("default-run = \"lector\""));
    assert!(binaries[0].contains("name = \"lector\"\npath = \"src/main.rs\""));
    assert!(!binaries[0].contains("required-features"));
    assert!(binaries[1].contains("name = \"lector-harness\""));
    assert!(binaries[1].contains("required-features = [\"test-tools\"]"));
    assert!(manifest.contains("[features]\ntest-tools = []"));
    assert!(!manifest.contains("default ="));
    assert!(!manifest.contains("cargo-clippy"));
}

#[test]
fn integration_targets_are_consolidated_without_disabling_test_discovery() {
    let manifest = include_str!("../Cargo.toml");
    let targets = [
        ("app", "tests/app.rs"),
        ("core", "tests/suite_core.rs"),
        ("ghostty_build", "tests/ghostty_build.rs"),
        ("terminal", "tests/suite_terminal.rs"),
        ("presentation", "tests/suite_presentation.rs"),
        ("speech", "tests/suite_speech.rs"),
        ("tmux", "tests/suite_tmux.rs"),
        ("live_pty", "tests/live_pty.rs"),
        ("tmux_adversary_live", "tests/tmux_adversary_live.rs"),
    ];

    assert!(manifest.contains("autotests = false"));
    assert_eq!(manifest.matches("[[test]]").count(), targets.len());
    for (name, path) in targets {
        assert!(
            manifest.contains(&format!("name = \"{name}\"\npath = \"{path}\"")),
            "missing consolidated integration target {name} at {path}"
        );
    }
    assert!(manifest.contains("[profile.test]\ndebug = \"line-tables-only\""));
}

#[test]
fn cargo_build_automatically_bootstraps_and_validates_the_native_cache() {
    let wrapper_build = include_str!("../crates/lector-ghostty/build.rs");
    assert!(wrapper_build.contains("GHOSTTY_PREBUILT_ROOT"));
    assert!(wrapper_build.contains(ghostty::GHOSTTY_COMMIT));
    assert!(wrapper_build.contains(ghostty::REQUIRED_ZIG_VERSION));
    assert!(wrapper_build.contains("join(\"static-lib\")"));
    assert!(wrapper_build.contains("ensure_verified_archive"));
    assert!(wrapper_build.contains("bootstrap/bootstrap_ghostty.sh"));
    assert!(!wrapper_build.contains("git clone"));
    assert!(!wrapper_build.contains("curl"));

    let bootstrap = include_str!("../crates/lector-ghostty/bootstrap/bootstrap_ghostty.sh");
    assert!(bootstrap.contains(ghostty::GHOSTTY_COMMIT));
    assert!(bootstrap.contains(ghostty::GHOSTTY_ARCHIVE_SHA256));
    assert!(bootstrap.contains(ghostty::GHOSTTY_VERSION));
    assert!(bootstrap.contains("--system \"$deps_dir\""));
    assert!(bootstrap.contains("shasum -a 256"));
    assert!(bootstrap.contains("build_info_probe.c"));
    assert!(bootstrap.contains("static_lib_dir=\"$prefix/static-lib\""));
    assert!(bootstrap.contains("reusing verified Ghostty archive"));
    assert!(bootstrap.contains("abi_probe_sha256="));
    assert!(bootstrap.contains("archive_sha256="));

    let adapter_manifest = include_str!("../crates/lector-ghostty/Cargo.toml");
    assert!(!adapter_manifest.contains("publish = false"));
    let packaged_bootstrap =
        include_str!("../crates/lector-ghostty/bootstrap/bootstrap_ghostty.sh");
    assert!(packaged_bootstrap.contains(ghostty::GHOSTTY_COMMIT));
    assert!(packaged_bootstrap.contains(ghostty::GHOSTTY_ARCHIVE_SHA256));
    assert!(packaged_bootstrap.contains(ghostty::GHOSTTY_VERSION));
    assert!(packaged_bootstrap.contains("--system \"$deps_dir\""));
    assert!(packaged_bootstrap.contains("$crate_dir/abi/build_info_probe.c"));
    assert!(packaged_bootstrap.contains("$bootstrap_dir/bootstrap_zig.sh"));
}

#[test]
fn maintainer_aliases_use_the_same_verified_automatic_bootstrap() {
    let cargo_config = include_str!("../.cargo/config.toml");
    assert!(!cargo_config.contains("ghostty-release"));
    assert!(!cargo_config.contains("ghostty-debug"));
    assert!(cargo_config.contains("ghostty-bench"));
    assert!(cargo_config.contains("--package lector-xtask"));
    assert!(!cargo_config.contains("rustc-workspace-wrapper"));
    assert!(!cargo_config.contains("scripts/rustc-static-linux"));

    let cargo_musl = include_str!("../scripts/cargo-musl");
    assert!(cargo_musl.contains("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"));
    assert!(cargo_musl.contains("scripts/rustc-static-linux"));

    let static_wrapper = include_str!("../scripts/rustc-static-linux");
    assert!(static_wrapper.contains("aarch64-unknown-linux-musl"));
    assert!(static_wrapper.contains("target-feature=+crt-static"));
    assert!(static_wrapper.contains("relocation-model=pic"));
    assert!(static_wrapper.contains("zig-lld"));
    assert!(static_wrapper.contains("linker-flavor=ld.lld"));
    assert!(static_wrapper.contains("LECTOR_ZIG_CC_TARGET"));
    assert!(static_wrapper.contains("LECTOR_STATIC"));

    let zig_lld = include_str!("../scripts/zig-lld");
    assert!(zig_lld.contains("ld.lld"));
    assert!(zig_lld.contains("--fix-cortex-a53-843419"));
    assert!(zig_lld.contains("-pie"));
    assert!(zig_lld.contains("rcrt1.o"));
    assert!(zig_lld.contains("crtbeginS.o"));
    assert!(zig_lld.contains("crtendS.o"));

    let static_check = include_str!("../scripts/check-static-pie");
    assert!(static_check.contains("Requesting program interpreter"));
    assert!(static_check.contains("(NEEDED)"));
    assert!(static_check.contains("Type:[[:space:]]+DYN"));

    let xtask = include_str!("../xtask/src/main.rs");
    assert!(xtask.contains("scripts/bootstrap_ghostty.sh"));
    assert!(xtask.contains("\"--release\""));
    assert!(xtask.contains("lector-harness"));
    assert!(xtask.contains("ghostty-bench"));

    let bootstrap = include_str!("../crates/lector-ghostty/bootstrap/bootstrap_zig.sh");
    assert!(bootstrap.contains(ghostty::REQUIRED_ZIG_VERSION));
    assert!(bootstrap.contains("$build_root/toolchains"));
    assert!(bootstrap.contains("shasum -a 256"));
    assert!(bootstrap.contains("ziglang.org/download"));
    for (platform, checksum) in [
        (
            "aarch64-macos",
            "b607e9b9234790a008116ae5bdb71c6243b84b9fb42a53a9e70fde41c06c536a",
        ),
        (
            "x86_64-macos",
            "4f9a1c5269aa17ebda5e6d3c2b89d6cbf36f7d2b22a0306e9ab98f25f95529c6",
        ),
        (
            "aarch64-linux",
            "9e8d11661d4ae3bd57702a3832781e23ad151dde5798e16a5ccd503f65234ff8",
        ),
        (
            "x86_64-linux",
            "1cbe9df9f27e6b78d14ccbca43b6703a404ef79ef1c463de901d7f088d4e2026",
        ),
    ] {
        assert!(bootstrap.contains(platform));
        assert!(bootstrap.contains(checksum));
    }

    let gitignore = include_str!("../.gitignore");
    assert!(gitignore.lines().any(|line| line == "/target"));

    let ci = include_str!("../.github/workflows/ci.yml");
    assert!(!ci.contains("setup-zig"));
    assert!(ci.contains("cargo ghostty-check"));
    assert!(!ci.contains("cargo ghostty-bootstrap"));
    assert!(ci.contains("cargo check --locked"));
    assert!(ci.contains("scripts/cargo-musl build --locked --release"));
    assert!(ci.contains("scripts/check-static-pie"));
    assert!(ci.contains("tests/docker/alpine.Dockerfile"));
    assert!(ci.contains("windows-tts:"));
    assert!(ci.contains("cargo build --locked --release -p lector-tts"));
    let alpine = include_str!("docker/alpine.Dockerfile");
    assert!(alpine.contains("FROM alpine:3.24"));
}

#[test]
fn owned_adapter_keeps_raw_ffi_private_and_auditable() {
    let manifest = include_str!("../crates/lector-ghostty/Cargo.toml");
    assert!(!manifest.contains("libghostty-vt"));
    assert!(!manifest.contains("libghostty-vt-sys"));
    assert!(manifest.contains("test = false"));
    assert!(manifest.contains("doctest = false"));

    let safe_boundary = include_str!("../crates/lector-ghostty/src/lib.rs");
    assert!(safe_boundary.contains("#![deny(unsafe_op_in_unsafe_fn)]"));
    assert!(safe_boundary.contains("mod ffi;"));
    assert!(!safe_boundary.contains("pub mod ffi;"));
    assert!(safe_boundary.contains("// SAFETY:"));

    let raw_ffi = include_str!("../crates/lector-ghostty/src/ffi.rs");
    assert!(raw_ffi.contains("pub(crate) fn ghostty_build_info"));
    assert!(!raw_ffi.contains("pub fn ghostty_build_info"));
    assert!(raw_ffi.contains("IO_ERROR: ResultCode = -5"));
    assert!(raw_ffi.contains("LIMIT_EXCEEDED: ResultCode = -6"));

    assert!(safe_boundary.contains("ffi::IO_ERROR => Err(Error::IoError)"));
    assert!(safe_boundary.contains("ffi::LIMIT_EXCEEDED => Err(Error::LimitExceeded)"));
}

#[test]
fn zig_policy_pins_an_exact_release_and_has_an_actionable_error() {
    assert_eq!(ghostty::REQUIRED_ZIG_VERSION, "0.17.0");
    let bootstrap = include_str!("../crates/lector-ghostty/bootstrap/bootstrap_ghostty.sh");
    assert!(bootstrap.contains("actual_zig=$(\"$zig_bin\" version"));
    assert!(bootstrap.contains("$bootstrap_dir/bootstrap_zig.sh"));
    assert!(bootstrap.contains("actual_zig\" != \"$REQUIRED_ZIG_VERSION"));
}

#[test]
fn target_policy_supports_native_platforms_and_optional_static_musl() {
    assert_eq!(
        ghostty::SUPPORTED_TARGETS,
        [
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "aarch64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-musl",
            "x86_64-unknown-linux-musl",
            "aarch64-alpine-linux-musl",
            "x86_64-alpine-linux-musl",
        ]
    );
    for target in ghostty::SUPPORTED_TARGETS {
        assert!(ghostty::validate_target(target).is_ok());
    }
    let error = ghostty::validate_target("riscv64gc-unknown-linux-musl").unwrap_err();
    assert!(error.contains("does not support target"));
    assert!(error.contains("x86_64-unknown-linux-musl"));
}

#[test]
fn ghostty_is_the_only_production_terminal_engine() {
    let manifest = include_str!("../Cargo.toml");
    assert!(!manifest.lines().any(|line| line.starts_with("vt100 =")));
    assert!(!manifest.lines().any(|line| line.starts_with("vte =")));

    let terminal = include_str!("../src/terminal.rs");
    let view = include_str!("../src/view/mod.rs");
    let view_sources = [
        view,
        include_str!("../src/view/accessibility.rs"),
        include_str!("../src/view/history.rs"),
        include_str!("../src/view/journal.rs"),
        include_str!("../src/view/presentation.rs"),
        include_str!("../src/view/review_cursor.rs"),
        include_str!("../src/view/semantic.rs"),
        include_str!("../src/view/text_cache.rs"),
    ];
    assert!(!terminal.contains("Vt100Engine"));
    assert!(!terminal.contains("vt100::"));
    assert!(!terminal.contains("compare_ghostty_shadow"));
    assert!(
        view_sources
            .iter()
            .all(|source| !source.contains("ghostty_shadow"))
    );
    assert!(view.contains("engine: GhosttyEngine"));
}

#[test]
fn every_workspace_package_declares_its_license() {
    for (name, manifest) in [
        ("lector", include_str!("../Cargo.toml")),
        (
            "lector-ghostty",
            include_str!("../crates/lector-ghostty/Cargo.toml"),
        ),
        (
            "lector-tts",
            include_str!("../crates/lector-tts/Cargo.toml"),
        ),
        ("lector-xtask", include_str!("../xtask/Cargo.toml")),
    ] {
        assert!(
            manifest.lines().any(|line| line == "license = \"MIT\""),
            "{name} must declare its MIT license"
        );
    }
}
