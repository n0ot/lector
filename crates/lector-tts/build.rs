//! Build script for `lector-tts`:
//!
//! 1. Keeps the checked-in Android bridge dex in step with its Java source.
//! 2. On desktop targets (`macos`, `linux`, `windows`), bootstraps and verifies
//!    the pinned static Orator C-ABI library (`liborator.a` / `orator.lib`).

use std::{
    env,
    fmt::Write as _,
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const SOURCE: &str = "android/Bridge.java";
const DEX: &str = "android/bridge.dex";
const STAMP: &str = "android/bridge.dex.stamp";

/// `InMemoryDexClassLoader`, which loads the bridge, arrived in API 26.
const MIN_API: &str = "26";

/// Nothing in _Bridge.java_ needs newer, and 8 keeps `d8`'s output stable across JDKs.
const JAVA_RELEASE: &str = "8";

const ORATOR_COMMIT: &str = "2f1e79ea5e13c82b3e5a57c8ae170291da88d9ae";
const ORATOR_ARCHIVE_URL: &str =
    "https://github.com/n0ot/orator/archive/2f1e79ea5e13c82b3e5a57c8ae170291da88d9ae.tar.gz";
const ORATOR_ARCHIVE_SHA256: &str =
    "ee9672a4bd84954b2d68801da1c311238389e752f56f0a0076d1c3bfecc737a3";
const REQUIRED_ZIG_VERSION: &str = "0.17.0";
const ORATOR_ABI_PROBE: &str = "abi/orator_abi_probe.c";

const ORATOR_OPTIONS_ZIG: &str = "\
pub const unicode_names: bool = true;
pub const learned_spelling: bool = true;
pub const productive_word_rules: bool = true;
pub const WeakWords = enum { none, timing, reduced, budget, contextual };
pub const klatt_weak_words: WeakWords = .none;
pub const klatt_compact_comma: bool = false;
pub const klatt_comma_rime: bool = false;
pub const klatt_comma_cadence: bool = false;
pub const klatt_comma_register: bool = false;
pub const klatt_and_coda_join: bool = false;
pub const klatt_context_codas: bool = false;
";

fn main() {
    check_android_dex();
    build_orator();
}

fn check_android_dex() {
    println!("cargo::rerun-if-changed={SOURCE}");
    println!("cargo::rerun-if-changed={DEX}");
    println!("cargo::rerun-if-changed={STAMP}");
    println!("cargo::rerun-if-changed=build.rs");

    let source = fs::read(SOURCE).unwrap_or_else(|e| panic!("Failed to read {SOURCE}: {e}"));
    let stamp = fnv1a_hash(&source);
    if fs::read_to_string(STAMP).is_ok_and(|s| s.trim() == stamp) && Path::new(DEX).exists() {
        return;
    }

    // Only reached after an edit, so the toolchain requirements land on whoever made it.
    println!("cargo::warning={SOURCE} changed; rebuilding {DEX}");
    build_dex();
    fs::write(STAMP, format!("{stamp}\n"))
        .unwrap_or_else(|e| panic!("Failed to write {STAMP}: {e}"));
}

/// FNV-1a: detecting an edit needs no cryptographic hash, and this keeps the check lightweight.
/// Skips carriage returns so checkouts with CRLF conversion hash the same as LF checkouts.
fn fnv1a_hash(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        if *b == b'\r' {
            continue;
        }
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut s = String::new();
    write!(s, "{h:016x}").expect("Writing to a String cannot fail");
    s
}

fn build_dex() {
    let sdk = env::var_os("ANDROID_HOME").or_else(|| env::var_os("ANDROID_SDK_ROOT"));
    let Some(sdk) = sdk.map(PathBuf::from) else {
        panic!(
            "{SOURCE} changed, so {DEX} must be rebuilt, but neither ANDROID_HOME nor ANDROID_SDK_ROOT is set"
        )
    };
    let platforms = sdk.join("platforms");
    let Some(platform) = newest(&platforms, |name| {
        version_key(name.strip_prefix("android-")?)
    }) else {
        panic!("No SDK platform found under {}", platforms.display())
    };
    let android_jar = platform.join("android.jar");
    let build_tools = sdk.join("build-tools");
    let Some(d8) = newest(&build_tools, version_key) else {
        panic!("No build-tools found under {}", build_tools.display())
    };
    // d8 ships as a batch script on Windows, and CreateProcess won't infer the .bat extension.
    let d8 = d8.join(if cfg!(windows) { "d8.bat" } else { "d8" });

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo always sets OUT_DIR"));
    let classes = out.join("bridge-classes");
    let dex = out.join("bridge-dex");
    for dir in [&classes, &dex] {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir)
            .unwrap_or_else(|e| panic!("Failed to create {}: {e}", dir.display()));
    }

    run(Command::new(java_tool("javac"))
        .arg("-nowarn")
        .args(["--release", JAVA_RELEASE])
        .arg("-classpath")
        .arg(&android_jar)
        .arg("-d")
        .arg(&classes)
        .arg(SOURCE));
    run(Command::new(&d8)
        .arg("--release")
        .args(["--min-api", MIN_API])
        .arg("--lib")
        .arg(&android_jar)
        .arg("--output")
        .arg(&dex)
        .arg(classes.join("rs/tts/Bridge.class")));

    fs::copy(dex.join("classes.dex"), DEX)
        .unwrap_or_else(|e| panic!("Failed to install {DEX}: {e}"));
}

/// Resolves a JDK tool, preferring `JAVA_HOME` over whatever is on `PATH`.
fn java_tool(name: &str) -> PathBuf {
    env::var_os("JAVA_HOME").map_or_else(
        || PathBuf::from(name),
        |home| PathBuf::from(home).join("bin").join(name),
    )
}

/// Returns the entry of `dir` whose name sorts highest under `key`, ignoring names `key` rejects.
fn newest(dir: &Path, key: impl Fn(&str) -> Option<u64>) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let ranked = key(entry.file_name().to_str()?)?;
            Some((ranked, entry.path()))
        })
        .max_by_key(|(ranked, _)| *ranked)
        .map(|(_, path)| path)
}

/// Packs a dotted version into a sortable integer, e.g. `34.0.0` and `34` both to `34_000_000`.
/// `None` for anything non-numeric, which skips prereleases and extension levels.
fn version_key(name: &str) -> Option<u64> {
    let mut parts = name.split('.');
    let mut key = 0;
    for _ in 0..3 {
        let part = match parts.next() {
            Some(part) => part.parse::<u64>().ok()?,
            None => 0,
        };
        key = key * 1000 + part;
    }
    Some(key)
}

fn build_orator() {
    println!("cargo::rerun-if-env-changed=ORATOR_PREBUILT_ROOT");
    println!("cargo::rerun-if-env-changed=LECTOR_ORATOR_BUILD_ROOT");
    println!("cargo::rerun-if-env-changed=LECTOR_TOOLCHAIN_ROOT");
    println!("cargo::rerun-if-env-changed=LECTOR_ORATOR_OPTIMIZE");
    println!("cargo::rerun-if-env-changed=DOCS_RS");
    println!("cargo::rerun-if-env-changed=OPT_LEVEL");
    println!("cargo::rerun-if-env-changed=TARGET");
    println!("cargo::rerun-if-changed={ORATOR_ABI_PROBE}");

    // docs.rs cannot fetch or build the pinned native archive, and rustdoc
    // only needs the Rust declarations rather than a linked executable.
    if env::var_os("DOCS_RS").is_some() {
        return;
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if !matches!(target_os.as_str(), "macos" | "linux" | "windows") {
        return;
    }

    let target = env::var("TARGET").expect("Cargo must set TARGET for build scripts");
    let zig_target =
        orator_zig_target(&target).unwrap_or_else(|| panic!("unsupported Orator target: {target}"));
    let optimize = orator_optimize_mode();

    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let build_root = orator_build_root(&crate_root);
    let prebuilt_root = env::var_os("ORATOR_PREBUILT_ROOT")
        .map_or_else(|| build_root.join("orator-prebuilt"), PathBuf::from);
    let toolchain_root = env::var_os("LECTOR_TOOLCHAIN_ROOT")
        .map_or_else(|| build_root.join("toolchains"), PathBuf::from);

    let prefix = prebuilt_root.join(&target).join(optimize);
    let static_lib_dir = prefix.join("static-lib");
    let archive_name = orator_archive_name(&target);
    let archive_path = static_lib_dir.join(archive_name);
    let metadata_path = prefix.join("lector-orator-build.txt");

    let abi_probe_source = crate_root.join(ORATOR_ABI_PROBE);
    let abi_probe_sha = sha256_file(&abi_probe_source);
    let options_sha = sha256_bytes(ORATOR_OPTIONS_ZIG.as_bytes());

    let _lock = DirLock::acquire(
        &build_root.join("bootstrap-locks").join("orator"),
        "Orator bootstrap",
    );

    if !orator_cache_is_valid(
        &metadata_path,
        &archive_path,
        &target,
        optimize,
        &abi_probe_sha,
        &options_sha,
    ) {
        let zig_bin = ensure_zig(&toolchain_root);
        let source_dir = ensure_orator_source(&build_root);
        compile_orator_static(
            &zig_bin,
            &source_dir,
            &build_root,
            &prefix,
            &archive_path,
            &abi_probe_source,
            &target,
            zig_target,
            optimize,
        );
        let archive_sha = sha256_file(&archive_path);
        let metadata = format!(
            "orator_commit={ORATOR_COMMIT}\n\
             orator_archive_sha256={ORATOR_ARCHIVE_SHA256}\n\
             orator_options_sha256={options_sha}\n\
             zig_version={REQUIRED_ZIG_VERSION}\n\
             target={target}\n\
             optimize={optimize}\n\
             abi_header_check=passed\n\
             abi_probe_sha256={abi_probe_sha}\n\
             archive_sha256={archive_sha}\n"
        );
        let metadata_tmp = prefix.join(format!("lector-orator-build.txt.tmp.{}", process::id()));
        fs::write(&metadata_tmp, metadata).unwrap_or_else(|e| {
            panic!(
                "Failed to write Orator metadata {}: {e}",
                metadata_tmp.display()
            )
        });
        fs::rename(&metadata_tmp, &metadata_path).unwrap_or_else(|e| {
            panic!(
                "Failed to install Orator metadata {}: {e}",
                metadata_path.display()
            )
        });
    }

    assert!(
        archive_path.is_file(),
        "Orator bootstrap did not produce the static archive at {}",
        archive_path.display()
    );
    println!("cargo::rerun-if-changed={}", metadata_path.display());
    println!("cargo::rerun-if-changed={}", archive_path.display());
    println!(
        "cargo::rustc-link-search=native={}",
        static_lib_dir.display()
    );
    println!("cargo::rustc-link-lib=static=orator");
    if target.ends_with("-linux-gnu") {
        println!("cargo::rustc-link-lib=m");
    }
}

fn orator_zig_target(target: &str) -> Option<&'static str> {
    match target {
        "aarch64-apple-darwin" => Some("aarch64-macos-none"),
        "x86_64-apple-darwin" => Some("x86_64-macos-none"),
        "aarch64-unknown-linux-gnu" => Some("aarch64-linux-gnu"),
        "x86_64-unknown-linux-gnu" => Some("x86_64-linux-gnu"),
        "aarch64-unknown-linux-musl" | "aarch64-alpine-linux-musl" => Some("aarch64-linux-musl"),
        "x86_64-unknown-linux-musl" | "x86_64-alpine-linux-musl" => Some("x86_64-linux-musl"),
        "x86_64-pc-windows-msvc" => Some("x86_64-windows-msvc"),
        "aarch64-pc-windows-msvc" => Some("aarch64-windows-msvc"),
        "x86_64-pc-windows-gnu" => Some("x86_64-windows-gnu"),
        "aarch64-pc-windows-gnu" => Some("aarch64-windows-gnu"),
        _ => None,
    }
}

fn orator_archive_name(target: &str) -> &'static str {
    if target.contains("windows-msvc") {
        "orator.lib"
    } else {
        "liborator.a"
    }
}

fn orator_optimize_mode() -> &'static str {
    if let Ok(value) = env::var("LECTOR_ORATOR_OPTIMIZE") {
        return match value.as_str() {
            "Debug" => "Debug",
            "ReleaseSafe" => "ReleaseSafe",
            "ReleaseFast" => "ReleaseFast",
            "ReleaseSmall" => "ReleaseSmall",
            other => panic!(
                "LECTOR_ORATOR_OPTIMIZE must be Debug, ReleaseSafe, ReleaseFast, or ReleaseSmall (got {other:?})"
            ),
        };
    }
    match env::var("OPT_LEVEL").as_deref() {
        Ok("s" | "z") => "ReleaseSmall",
        _ => "ReleaseFast",
    }
}

fn orator_build_root(crate_root: &Path) -> PathBuf {
    if let Some(path) = env::var_os("LECTOR_ORATOR_BUILD_ROOT") {
        return PathBuf::from(path);
    }
    let workspace_root = crate_root.join("../..");
    if workspace_root
        .join("scripts/bootstrap_ghostty.sh")
        .is_file()
    {
        workspace_root.join("target")
    } else {
        PathBuf::from(env::var_os("OUT_DIR").expect("Cargo always sets OUT_DIR")).join("bootstrap")
    }
}

fn orator_cache_is_valid(
    metadata_path: &Path,
    archive_path: &Path,
    target: &str,
    optimize: &str,
    abi_probe_sha: &str,
    options_sha: &str,
) -> bool {
    if !archive_path.is_file() || !metadata_path.is_file() {
        return false;
    }
    let Ok(metadata) = fs::read_to_string(metadata_path) else {
        return false;
    };
    let expected = [
        ("orator_commit", ORATOR_COMMIT),
        ("orator_archive_sha256", ORATOR_ARCHIVE_SHA256),
        ("orator_options_sha256", options_sha),
        ("zig_version", REQUIRED_ZIG_VERSION),
        ("target", target),
        ("optimize", optimize),
        ("abi_header_check", "passed"),
        ("abi_probe_sha256", abi_probe_sha),
    ];
    for (key, value) in expected {
        let line = format!("{key}={value}");
        if !metadata.lines().any(|candidate| candidate == line) {
            return false;
        }
    }
    let Some(recorded_sha) = metadata
        .lines()
        .find_map(|line| line.strip_prefix("archive_sha256="))
    else {
        return false;
    };
    !recorded_sha.is_empty() && sha256_file(archive_path) == recorded_sha
}

fn host_zig_spec() -> (&'static str, &'static str, &'static str) {
    match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => (
            "aarch64-macos",
            "tar.xz",
            "b607e9b9234790a008116ae5bdb71c6243b84b9fb42a53a9e70fde41c06c536a",
        ),
        ("macos", "x86_64") => (
            "x86_64-macos",
            "tar.xz",
            "4f9a1c5269aa17ebda5e6d3c2b89d6cbf36f7d2b22a0306e9ab98f25f95529c6",
        ),
        ("linux", "aarch64") => (
            "aarch64-linux",
            "tar.xz",
            "9e8d11661d4ae3bd57702a3832781e23ad151dde5798e16a5ccd503f65234ff8",
        ),
        ("linux", "x86_64") => (
            "x86_64-linux",
            "tar.xz",
            "1cbe9df9f27e6b78d14ccbca43b6703a404ef79ef1c463de901d7f088d4e2026",
        ),
        ("windows", "x86_64") => (
            "x86_64-windows",
            "zip",
            "b5663f69581dcf391293fbf16c06cb80d81d806545ce618b4d0bab7f0eb8c428",
        ),
        ("windows", "aarch64") => (
            "aarch64-windows",
            "zip",
            "0a59d91fa1cb40cf068e9b0954434ce973500c7a2ea749f1e01af62cdab52d26",
        ),
        (os, arch) => panic!("no pinned Zig {REQUIRED_ZIG_VERSION} binary for {os} {arch}"),
    }
}

fn zig_reports_version(zig: &Path) -> Option<String> {
    let output = Command::new(zig)
        .arg("version")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn ensure_zig(toolchain_root: &Path) -> PathBuf {
    let path_zig = PathBuf::from(if cfg!(windows) { "zig.exe" } else { "zig" });
    if zig_reports_version(&path_zig).as_deref() == Some(REQUIRED_ZIG_VERSION) {
        return path_zig;
    }

    let (platform, ext, expected_sha) = host_zig_spec();
    let lock_dir = toolchain_root
        .join("bootstrap-locks")
        .join(format!("zig-{REQUIRED_ZIG_VERSION}"));
    let _lock = DirLock::acquire(&lock_dir, "Zig 0.17.0 bootstrap");

    let install_dir = toolchain_root.join("zig").join(REQUIRED_ZIG_VERSION);
    let zig_bin = install_dir.join(if cfg!(windows) { "zig.exe" } else { "zig" });
    let marker = install_dir.join(".lector-zig-toolchain");

    if zig_bin.is_file()
        && marker.is_file()
        && zig_reports_version(&zig_bin).as_deref() == Some(REQUIRED_ZIG_VERSION)
        && fs::read_to_string(&marker).is_ok_and(|text| {
            text.lines()
                .any(|line| line == format!("version={REQUIRED_ZIG_VERSION}"))
                && text
                    .lines()
                    .any(|line| line == format!("platform={platform}"))
                && text
                    .lines()
                    .any(|line| line == format!("archive_sha256={expected_sha}"))
        })
    {
        return zig_bin;
    }

    assert!(
        !install_dir.exists(),
        "invalid cached Zig toolchain at {}; remove that version directory and retry",
        install_dir.display()
    );

    let download_dir = toolchain_root.join("downloads");
    fs::create_dir_all(&download_dir)
        .unwrap_or_else(|e| panic!("Failed to create {}: {e}", download_dir.display()));
    if let Some(parent) = install_dir.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|e| panic!("Failed to create {}: {e}", parent.display()));
    }

    let archive_name = format!("zig-{platform}-{REQUIRED_ZIG_VERSION}.{ext}");
    let archive = download_dir.join(&archive_name);
    let url = format!("https://ziglang.org/download/{REQUIRED_ZIG_VERSION}/{archive_name}");
    if !archive.is_file() {
        download_file(&url, &archive);
    }

    let actual_sha = sha256_file(&archive);
    assert_eq!(
        actual_sha, expected_sha,
        "Zig archive checksum mismatch: expected {expected_sha}, got {actual_sha}"
    );

    let extract_dir = toolchain_root.join(format!("extract-zig-{}", process::id()));
    let _ = fs::remove_dir_all(&extract_dir);
    fs::create_dir_all(&extract_dir)
        .unwrap_or_else(|e| panic!("Failed to create {}: {e}", extract_dir.display()));
    extract_archive(&archive, ext, &extract_dir);

    let extracted_zig = extract_dir.join(if cfg!(windows) { "zig.exe" } else { "zig" });
    let actual_version = zig_reports_version(&extracted_zig).unwrap_or_default();
    assert_eq!(
        actual_version, REQUIRED_ZIG_VERSION,
        "downloaded Zig reports {actual_version:?}, expected {REQUIRED_ZIG_VERSION:?}"
    );

    fs::write(
        extract_dir.join(".lector-zig-toolchain"),
        format!(
            "version={REQUIRED_ZIG_VERSION}\nplatform={platform}\narchive_sha256={expected_sha}\n"
        ),
    )
    .expect("write Zig toolchain marker");

    fs::rename(&extract_dir, &install_dir).unwrap_or_else(|e| {
        let _ = fs::remove_dir_all(&extract_dir);
        panic!(
            "Failed to install Zig toolchain into {}: {e}",
            install_dir.display()
        )
    });
    zig_bin
}

fn ensure_orator_source(build_root: &Path) -> PathBuf {
    let source_parent = build_root.join("orator-source");
    let source_dir = source_parent.join(ORATOR_COMMIT);
    let marker = source_dir.join(".lector-orator-source");
    let archive = source_parent.join(format!("orator-{ORATOR_COMMIT}.tar.gz"));

    fs::create_dir_all(&source_parent)
        .unwrap_or_else(|e| panic!("Failed to create {}: {e}", source_parent.display()));

    if !archive.is_file() {
        download_file(ORATOR_ARCHIVE_URL, &archive);
    }
    let actual_sha = sha256_file(&archive);
    assert_eq!(
        actual_sha, ORATOR_ARCHIVE_SHA256,
        "Orator archive checksum mismatch: expected {ORATOR_ARCHIVE_SHA256}, got {actual_sha}"
    );

    if !marker.is_file() {
        let extract_dir = source_parent.join(format!("extract-{}", process::id()));
        let _ = fs::remove_dir_all(&extract_dir);
        fs::create_dir_all(&extract_dir)
            .unwrap_or_else(|e| panic!("Failed to create {}: {e}", extract_dir.display()));
        extract_archive(&archive, "tar.gz", &extract_dir);
        fs::write(
            extract_dir.join(".lector-orator-source"),
            format!("{ORATOR_COMMIT}\n"),
        )
        .expect("write Orator source marker");
        if source_dir.exists() {
            let _ = fs::remove_dir_all(&extract_dir);
            panic!(
                "unverified Orator source directory already exists: {}",
                source_dir.display()
            );
        }
        fs::rename(&extract_dir, &source_dir).unwrap_or_else(|e| {
            let _ = fs::remove_dir_all(&extract_dir);
            panic!(
                "Failed to install Orator source into {}: {e}",
                source_dir.display()
            )
        });
    }

    let recorded = fs::read_to_string(&marker)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", marker.display()));
    assert_eq!(
        recorded.trim(),
        ORATOR_COMMIT,
        "Orator source marker does not match the pinned commit"
    );
    source_dir
}

#[allow(clippy::too_many_arguments)]
fn compile_orator_static(
    zig_bin: &Path,
    source_dir: &Path,
    build_root: &Path,
    prefix: &Path,
    archive_path: &Path,
    abi_probe_source: &Path,
    target: &str,
    zig_target: &str,
    optimize: &str,
) {
    let zig_cache_root = build_root
        .join("orator-zig-cache")
        .join(REQUIRED_ZIG_VERSION);
    let local_cache_dir = zig_cache_root.join(target).join(optimize);
    let global_cache_dir = zig_cache_root.join("global");
    let static_lib_dir = archive_path.parent().expect("static-lib parent");

    for dir in [&local_cache_dir, &global_cache_dir, static_lib_dir] {
        fs::create_dir_all(dir)
            .unwrap_or_else(|e| panic!("Failed to create {}: {e}", dir.display()));
    }

    let options_path = local_cache_dir.join("orator_options.zig");
    fs::write(&options_path, ORATOR_OPTIONS_ZIG).unwrap_or_else(|e| {
        panic!(
            "Failed to write Orator options {}: {e}",
            options_path.display()
        )
    });

    let tmp_archive = static_lib_dir.join(format!(
        "{}.tmp.{}",
        orator_archive_name(target),
        process::id()
    ));
    let _ = fs::remove_file(&tmp_archive);

    let mut build_cmd = Command::new(zig_bin);
    build_cmd
        .current_dir(source_dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env("ZIG_GLOBAL_CACHE_DIR", &global_cache_dir)
        .env("ZIG_LOCAL_CACHE_DIR", &local_cache_dir)
        .arg("build-lib")
        .arg(format!("-O{optimize}"))
        .arg("-fstrip")
        .arg("-target")
        .arg(zig_target);
    if !target.contains("windows") {
        build_cmd.arg("-fPIC");
    }
    build_cmd
        .arg(format!("-femit-bin={}", tmp_archive.display()))
        .args([
            "--dep",
            "orator_cedar_bin",
            "--dep",
            "compact_ovox",
            "--dep",
            "orator_options",
        ])
        .arg(format!(
            "-Morator={}",
            source_dir.join("src/root.zig").display()
        ))
        .arg(format!(
            "-Morator_cedar_bin={}",
            source_dir.join("voices/cedar/orator_cedar.bin").display()
        ))
        .arg(format!(
            "-Mcompact_ovox={}",
            source_dir.join("voices/cedar/compact.ovox").display()
        ))
        .arg(format!("-Morator_options={}", options_path.display()));
    run(&mut build_cmd);

    fs::rename(&tmp_archive, archive_path).unwrap_or_else(|e| {
        let _ = fs::remove_file(&tmp_archive);
        panic!(
            "Failed to install Orator static archive {}: {e}",
            archive_path.display()
        )
    });

    let abi_probe_obj = prefix.join("lector-orator-abi-probe.o");
    run(Command::new(zig_bin)
        .env("ZIG_GLOBAL_CACHE_DIR", &global_cache_dir)
        .env("ZIG_LOCAL_CACHE_DIR", &local_cache_dir)
        .arg("cc")
        .arg("-target")
        .arg(zig_target)
        .arg("-std=c11")
        .arg("-I")
        .arg(source_dir.join("include"))
        .arg("-c")
        .arg(abi_probe_source)
        .arg("-o")
        .arg(&abi_probe_obj));
}

fn download_file(url: &str, dest: &Path) {
    let part = dest.with_extension(format!("part.{}", process::id()));
    let _ = fs::remove_file(&part);
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    run(Command::new(curl)
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "--fail",
            "--location",
            "--output",
        ])
        .arg(&part)
        .arg(url));
    fs::rename(&part, dest).unwrap_or_else(|e| {
        let _ = fs::remove_file(&part);
        panic!("Failed to install download {}: {e}", dest.display())
    });
}

fn extract_archive(archive: &Path, ext: &str, dest: &Path) {
    let tar = if cfg!(windows) {
        env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32").join("tar.exe"))
            .filter(|path| path.is_file())
            .unwrap_or_else(|| PathBuf::from("tar.exe"))
    } else {
        PathBuf::from("tar")
    };
    let mut cmd = Command::new(tar);
    match ext {
        "tar.gz" => {
            cmd.arg("-xzf");
        }
        "tar.xz" => {
            cmd.arg("-xJf");
        }
        "zip" => {
            cmd.arg("-xf");
        }
        other => panic!("unsupported archive extension: {other}"),
    }
    cmd.arg(archive)
        .arg("--strip-components=1")
        .arg("-C")
        .arg(dest);
    run(&mut cmd);
}

struct DirLock {
    dir: PathBuf,
    pid_text: String,
}

impl DirLock {
    fn acquire(lock_dir: &Path, description: &str) -> Self {
        if let Some(parent) = lock_dir.parent() {
            fs::create_dir_all(parent)
                .unwrap_or_else(|e| panic!("Failed to create {}: {e}", parent.display()));
        }
        let deadline = Instant::now() + Duration::from_secs(3600);
        let pid_text = process::id().to_string();
        loop {
            match fs::create_dir(lock_dir) {
                Ok(()) => {
                    let owner_file = lock_dir.join("owner-pid");
                    if let Err(e) = fs::write(&owner_file, format!("{pid_text}\n")) {
                        let _ = fs::remove_dir(lock_dir);
                        panic!("Failed to write lock owner {}: {e}", owner_file.display());
                    }
                    return Self {
                        dir: lock_dir.to_path_buf(),
                        pid_text,
                    };
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if let Ok(owner) = fs::read_to_string(lock_dir.join("owner-pid"))
                        && let Ok(owner_pid) = owner.trim().parse::<u32>()
                        && !pid_is_alive(owner_pid)
                    {
                        let stale = lock_dir.with_extension(format!("stale.{}", process::id()));
                        if fs::rename(lock_dir, &stale).is_ok() {
                            let _ = fs::remove_dir_all(&stale);
                            continue;
                        }
                    }
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for {description} lock: {}",
                        lock_dir.display()
                    );
                    thread::sleep(Duration::from_secs(1));
                }
                Err(err) => {
                    panic!(
                        "Failed to acquire {description} lock {}: {err}",
                        lock_dir.display()
                    );
                }
            }
        }
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        let owner_file = self.dir.join("owner-pid");
        if fs::read_to_string(&owner_file).is_ok_and(|text| text.trim() == self.pid_text) {
            let _ = fs::remove_file(&owner_file);
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(unix))]
fn pid_is_alive(_pid: u32) -> bool {
    true
}

/// FIPS 180-4 SHA-256 hex digest of `bytes`, avoiding external build dependencies.
fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        write!(hex, "{byte:02x}").expect("write hex");
    }
    hex
}

/// FIPS 180-4 SHA-256 hex digest of `path`, avoiding external build dependencies.
fn sha256_file(path: &Path) -> String {
    let mut file =
        fs::File::open(path).unwrap_or_else(|e| panic!("Failed to open {}: {e}", path.display()));
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", path.display()));
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        write!(hex, "{byte:02x}").expect("write hex");
    }
    hex
}

struct Sha256 {
    state: [u32; 8],
    len_bits: u64,
    block: [u8; 64],
    block_len: usize,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            len_bits: 0,
            block: [0; 64],
            block_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len_bits = self.len_bits.wrapping_add((data.len() as u64) * 8);
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let block = self.block;
                self.compress(&block);
                self.block_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let len_bits = self.len_bits;
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let block = self.block;
            self.compress(&block);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&len_bits.to_be_bytes());
        let block = self.block;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *chunk = word.to_be_bytes();
        }
        out
    }

    #[allow(clippy::many_single_char_names)]
    fn compress(&mut self, block: &[u8; 64]) {
        let mut schedule = [0u32; 64];
        for (slot, chunk) in schedule[..16].iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = schedule[i - 15].rotate_right(7)
                ^ schedule[i - 15].rotate_right(18)
                ^ (schedule[i - 15] >> 3);
            let s1 = schedule[i - 2].rotate_right(17)
                ^ schedule[i - 2].rotate_right(19)
                ^ (schedule[i - 2] >> 10);
            schedule[i] = schedule[i - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (round_k, word) in Self::K.into_iter().zip(schedule) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(round_k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
}

fn run(command: &mut Command) {
    let program = command.get_program().to_owned();
    let status = command
        .status()
        .unwrap_or_else(|e| panic!("Failed to run {}: {e}", Path::new(&program).display()));
    assert!(
        status.success(),
        "{} failed with {status}",
        Path::new(&program).display()
    );
}
