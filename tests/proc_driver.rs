use lector::{
    proc_server_common::MAX_RPC_FRAME_BYTES,
    speech::{
        manager::Host,
        proc_driver::{Error as ProcError, ProcDriver, RpcTimeouts},
        protocol::UtteranceId,
    },
};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[test]
fn proc_driver_smoke() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let mut driver =
        ProcDriver::new_with_args(&server_path, ["speech"]).expect("spawn proc stub server");
    assert!((driver.get_rate() - 50.0).abs() < f32::EPSILON);
    driver.speak("hello", true).expect("speak");
    driver.set_rate(65.0).expect("set_rate");
    assert!((driver.get_rate() - 65.0).abs() < f32::EPSILON);
    driver.stop().expect("stop");
}

#[test]
fn proc_driver_negotiates_the_current_protocol() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let mut driver =
        ProcDriver::new_with_args(&server_path, ["speech"]).expect("spawn proc stub server");
    assert!(!driver.is_legacy_protocol());
    assert_eq!(Host::backend_info(&driver).unwrap().id, "stub");
    assert!(Host::capabilities(&driver).voices.list);
    assert!(Host::capabilities(&driver).voices.current);
    assert!(Host::capabilities(&driver).voices.select);
    assert!(Host::capabilities(&driver).settings.pitch.can_write());
    assert!(Host::capabilities(&driver).settings.volume.can_write());

    assert_eq!(Host::get_rate(&mut driver).unwrap(), 50.0);
    assert_eq!(Host::set_rate(&mut driver, 65.0).unwrap(), 65.0);
    assert_eq!(Host::get_rate(&mut driver).unwrap(), 65.0);
    assert_eq!(Host::get_pitch(&mut driver).unwrap(), 1.0);
    assert_eq!(Host::set_pitch(&mut driver, 0.75).unwrap(), 0.75);
    assert_eq!(Host::get_pitch(&mut driver).unwrap(), 0.75);
    assert_eq!(Host::get_volume(&mut driver).unwrap(), 1.0);
    assert_eq!(Host::set_volume(&mut driver, 0.5).unwrap(), 0.5);
    assert_eq!(Host::get_volume(&mut driver).unwrap(), 0.5);

    let voices = Host::list_voices(&mut driver).expect("list voices");
    assert_eq!(
        voices
            .iter()
            .map(|voice| voice.id.as_str())
            .collect::<Vec<_>>(),
        ["stub-a", "stub-b"]
    );
    assert_eq!(
        Host::current_voice(&mut driver)
            .expect("get current voice")
            .voice
            .unwrap()
            .id,
        "stub-a"
    );
    assert_eq!(
        Host::set_voice(&mut driver, "stub-b")
            .expect("select voice")
            .voice
            .unwrap()
            .id,
        "stub-b"
    );
    assert_eq!(
        Host::current_voice(&mut driver)
            .expect("get selected voice")
            .voice
            .unwrap()
            .id,
        "stub-b"
    );
}

#[test]
fn proc_driver_accepts_a_method_not_found_initialize_as_legacy() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let mut driver = ProcDriver::new_with_args(&server_path, ["speech", "--legacy"])
        .expect("spawn legacy proc stub server");
    assert!(driver.is_legacy_protocol());
    driver.speak("legacy speech", false).expect("legacy speak");
    driver.set_rate(70.0).expect("legacy set_rate");
    assert!((driver.get_rate() - 70.0).abs() < f32::EPSILON);
}

#[test]
fn rpc_discover_is_available_before_initialize() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lector-harness"))
        .arg("speech")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn proc stub server");
    writeln!(
        child.stdin.as_mut().unwrap(),
        r#"{{"jsonrpc":"2.0","id":1,"method":"rpc.discover"}}"#
    )
    .unwrap();
    let mut response = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut response)
        .unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["result"]["openrpc"], "1.4.0");
    assert!(response["result"]["methods"].is_array());
    for method in [
        "speech.getRate",
        "speech.getPitch",
        "speech.setPitch",
        "speech.getVolume",
        "speech.setVolume",
        "speech.listVoices",
        "speech.getVoice",
        "speech.setVoice",
    ] {
        assert!(
            response["result"]["methods"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["name"] == method)
        );
    }
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

#[test]
fn proc_driver_initialize_has_an_absolute_deadline() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let started = Instant::now();
    let error = ProcDriver::new_with_args_and_timeouts(
        &server_path,
        ["speech", "--adversary", "stall-on-initialize"],
        short_timeouts(),
    )
    .err()
    .expect("stalled initialize must fail");
    assert!(matches!(error, ProcError::Timeout { .. }));
    assert!(error.is_transport_failure());
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn initialization_publishes_a_termination_handle_before_waiting() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let (handle_tx, handle_rx) = mpsc::sync_channel(1);
    let started = Instant::now();
    let constructor = thread::spawn(move || {
        ProcDriver::new_with_args_and_registration(
            &server_path,
            ["speech", "--adversary", "stall-on-initialize"],
            RpcTimeouts {
                initialize: Duration::from_secs(5),
                call: Duration::from_millis(150),
            },
            move |handle| assert!(handle_tx.send(handle).is_ok(), "publish termination handle"),
        )
    });

    let handle = handle_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("termination handle must precede initialize completion");
    handle
        .terminate_and_reap()
        .expect("terminate initializing server");
    let error = constructor
        .join()
        .expect("constructor thread")
        .err()
        .expect("terminated initialize must fail");
    assert!(error.is_transport_failure());
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn proc_driver_rpc_has_an_absolute_deadline() {
    let mut driver = adversarial_driver("stall-after-initialize");
    let started = Instant::now();
    let error = driver.speak("hang", false).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ProcError>(),
        Some(ProcError::Timeout { .. })
    ));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn proc_driver_reports_eof_as_a_transport_failure() {
    let mut driver = adversarial_driver("eof-after-initialize");
    let error = driver.speak("eof", false).unwrap_err();
    let error = error.downcast_ref::<ProcError>().expect("proc error");
    assert!(matches!(error, ProcError::Closed));
    assert!(error.is_transport_failure());
}

#[test]
fn proc_driver_rejects_malformed_responses() {
    let mut driver = adversarial_driver("malformed-after-initialize");
    let error = driver.speak("malformed", false).unwrap_err();
    let error = error.downcast_ref::<ProcError>().expect("proc error");
    assert!(matches!(error, ProcError::Parse(_)));
    assert!(error.is_transport_failure());
}

#[test]
fn proc_driver_rejects_responses_for_another_request() {
    let mut driver = adversarial_driver("wrong-id-after-initialize");
    let error = driver.speak("wrong id", false).unwrap_err();
    let error = error.downcast_ref::<ProcError>().expect("proc error");
    assert!(matches!(error, ProcError::InvalidResponse(_)));
    assert!(error.is_transport_failure());
}

#[test]
fn proc_driver_interleaves_extensible_notifications_with_a_response() {
    let mut driver = adversarial_driver("event-before-response");
    driver.speak("hello", false).unwrap();

    let events = Host::take_events(&mut driver).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].utterance_id.as_str(), "direct-1");
    assert_eq!(events[0].event.kind, "started");
    assert_eq!(
        events[0].event.extensions.get("futureMember"),
        Some(&serde_json::json!(7))
    );
}

#[test]
fn proc_driver_bounds_response_frames() {
    // Generating and transferring a full MiB in an unoptimized test build is
    // intentionally allowed more time than the tiny hang tests. This test is
    // about the frame bound, not the ordinary call deadline.
    let mut driver = ProcDriver::new_with_args_and_timeouts(
        &PathBuf::from(env!("CARGO_BIN_EXE_lector-harness")),
        ["speech", "--adversary", "oversized-after-initialize"],
        RpcTimeouts {
            initialize: Duration::from_secs(2),
            call: Duration::from_secs(2),
        },
    )
    .expect("spawn oversized-response adversary");
    let error = driver.speak("oversized", false).unwrap_err();
    let error = error.downcast_ref::<ProcError>().expect("proc error");
    assert!(matches!(
        error,
        ProcError::ResponseFrameTooLarge { limit } if *limit == MAX_RPC_FRAME_BYTES
    ));
    assert!(error.is_transport_failure());
}

fn short_timeouts() -> RpcTimeouts {
    RpcTimeouts {
        initialize: Duration::from_millis(150),
        call: Duration::from_millis(150),
    }
}

fn adversarial_driver(mode: &str) -> ProcDriver {
    ProcDriver::new_with_args_and_timeouts(
        &PathBuf::from(env!("CARGO_BIN_EXE_lector-harness")),
        ["speech", "--adversary", mode],
        RpcTimeouts {
            initialize: Duration::from_secs(2),
            call: Duration::from_millis(150),
        },
    )
    .expect("spawn adversarial proc stub server")
}

#[test]
fn proc_driver_handles_requests_larger_than_the_server_read_chunk() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let mut driver =
        ProcDriver::new_with_args(&server_path, ["speech"]).expect("spawn proc stub server");

    driver
        .speak(&"x".repeat(8 * 1024), false)
        .expect("large speech request must not strand bytes behind a poll edge");
    driver.stop().expect("server remains responsive");
}

#[test]
fn proc_driver_reports_spawn_failures_with_the_requested_path() {
    let missing = PathBuf::from("/definitely/missing/lector-proc-driver");
    let Err(error) = ProcDriver::new(&missing) else {
        panic!("missing executable unexpectedly spawned");
    };

    let message = error.to_string();
    assert!(message.contains("spawn proc driver"));
    assert!(message.contains(missing.to_str().unwrap()));
}

#[test]
fn proc_driver_rejects_invalid_normalized_rate_without_changing_it() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let mut driver =
        ProcDriver::new_with_args(&server_path, ["speech"]).expect("spawn proc stub server");

    for rate in [-0.01, 100.01, f32::NAN] {
        let error = driver.set_rate(rate).unwrap_err();
        assert!(error.to_string().contains("between 0 and 100"));
    }
    assert!((driver.get_rate() - 50.0).abs() < f32::EPSILON);
}

#[test]
fn proc_driver_rejects_an_out_of_range_rate_from_the_host() {
    let mut driver = adversarial_driver("out-of-range-rate-result");

    let error = Host::get_rate(&mut driver).unwrap_err();
    let error = error.downcast_ref::<ProcError>().expect("proc error");
    assert!(matches!(error, ProcError::InvalidResponse(_)));
    assert!(error.is_transport_failure());
}

#[test]
fn proc_server_can_record_the_rpc_requests_used_for_real_speech() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let log_path = std::env::temp_dir().join(format!(
        "lector-speech-rpc-{}-{unique}.jsonl",
        std::process::id()
    ));
    let mut child = Command::new(env!("CARGO_BIN_EXE_lector-harness"))
        .arg("speech")
        .env("LECTOR_SPEECH_RPC_LOG", &log_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn proc stub server");
    writeln!(
        child.stdin.as_mut().unwrap(),
        r#"{{"jsonrpc":"2.0","id":7,"method":"speak","params":{{"text":"tmux","interrupt":true}}}}"#
    )
    .unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("wait for proc stub server");
    assert!(output.status.success());

    let record: Value = serde_json::from_str(&fs::read_to_string(&log_path).unwrap()).unwrap();
    assert_eq!(record["id"], 7);
    assert_eq!(record["method"], "speak");
    assert_eq!(record["params"]["text"], "tmux");
    assert_eq!(record["params"]["interrupt"], true);
    assert!(record["time_unix_us"].as_u64().is_some());

    fs::remove_file(log_path).unwrap();
}

fn read_pid_file(path: &std::path::Path) -> i32 {
    fs::read_to_string(path)
        .expect("read pid file")
        .trim()
        .parse()
        .expect("parse pid file")
}

fn assert_child_reaped(pid: i32) {
    let status = nix::sys::wait::waitpid(
        nix::unistd::Pid::from_raw(pid),
        Some(nix::sys::wait::WaitPidFlag::WNOHANG),
    );
    assert_eq!(
        status,
        Err(nix::errno::Errno::ECHILD),
        "child process {pid} must already be reaped"
    );
}

fn assert_child_alive(pid: i32) {
    let status = nix::sys::wait::waitpid(
        nix::unistd::Pid::from_raw(pid),
        Some(nix::sys::wait::WaitPidFlag::WNOHANG),
    );
    assert_eq!(
        status,
        Ok(nix::sys::wait::WaitStatus::StillAlive),
        "child process {pid} must remain alive"
    );
}

struct InvalidResponseCase {
    method: &'static str,
    payload: &'static str,
    legacy: bool,
    invoke: fn(&mut ProcDriver, &UtteranceId) -> anyhow::Result<()>,
}

#[test]
fn proc_driver_poisons_transport_and_reaps_child_on_invalid_response_for_every_rpc() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let directory = tempfile::tempdir().expect("create proc driver test directory");
    let utterance = UtteranceId::new("u-1");

    let cases = [
        InvalidResponseCase {
            method: "speech.speak",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, id| Host::speak(driver, id, "sample", false),
        },
        InvalidResponseCase {
            method: "speech.speak",
            payload: r#"{"accepted":false}"#,
            legacy: false,
            invoke: |driver, id| Host::speak(driver, id, "sample", false),
        },
        InvalidResponseCase {
            method: "speak",
            payload: r#"{"unexpected":true}"#,
            legacy: true,
            invoke: |driver, id| Host::speak(driver, id, "sample", false),
        },
        InvalidResponseCase {
            method: "speech.stop",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, id| Host::stop(driver, id),
        },
        InvalidResponseCase {
            method: "stop",
            payload: r#"{"unexpected":true}"#,
            legacy: true,
            invoke: |driver, id| Host::stop(driver, id),
        },
        InvalidResponseCase {
            method: "speech.pause",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, id| Host::pause(driver, id).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.resume",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, id| Host::resume(driver, id),
        },
        InvalidResponseCase {
            method: "speech.resume",
            payload: r#"{"accepted":false}"#,
            legacy: false,
            invoke: |driver, id| Host::resume(driver, id),
        },
        InvalidResponseCase {
            method: "speech.playStatusCue",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::play_status_cue(driver).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.playStatusCue",
            payload: r#"{"played":"yes"}"#,
            legacy: false,
            invoke: |driver, _| Host::play_status_cue(driver).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.getRate",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::get_rate(driver).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.setRate",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::set_rate(driver, 60.0).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.getPitch",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::get_pitch(driver).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.setPitch",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::set_pitch(driver, 1.1).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.getVolume",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::get_volume(driver).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.setVolume",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::set_volume(driver, 0.8).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.listVoices",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::list_voices(driver).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.getVoice",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::current_voice(driver).map(|_| ()),
        },
        InvalidResponseCase {
            method: "speech.setVoice",
            payload: r#""invalid""#,
            legacy: false,
            invoke: |driver, _| Host::set_voice(driver, "stub-b").map(|_| ()),
        },
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let pid_file = directory.path().join(format!("child-{index}.pid"));
        let mut args = vec![
            "speech".to_owned(),
            "--pid-file".to_owned(),
            pid_file.display().to_string(),
            "--sound-cues".to_owned(),
            "--resumable-pause".to_owned(),
            "--invalid-response".to_owned(),
            case.method.to_owned(),
            "--invalid-response-payload".to_owned(),
            case.payload.to_owned(),
        ];
        if case.legacy {
            args.push("--legacy".to_owned());
        }
        let mut driver = ProcDriver::new_with_args(&server_path, args)
            .unwrap_or_else(|error| panic!("spawn stub for {}: {error}", case.method));
        let pid = read_pid_file(&pid_file);

        let error = (case.invoke)(&mut driver, &utterance)
            .expect_err(&format!("{} with {} must fail", case.method, case.payload));
        let proc_error = error
            .downcast_ref::<ProcError>()
            .unwrap_or_else(|| panic!("{} returned non-ProcError: {error:#}", case.method));
        assert!(
            matches!(proc_error, ProcError::InvalidResponse(_)),
            "{} returned {proc_error:?} instead of InvalidResponse",
            case.method
        );
        assert!(proc_error.is_transport_failure());
        assert_child_reaped(pid);

        let followup = Host::speak(&mut driver, &utterance, "after", false)
            .expect_err("poisoned driver must reject subsequent calls");
        let followup_proc = followup
            .downcast_ref::<ProcError>()
            .expect("followup proc error");
        assert!(
            matches!(followup_proc, ProcError::Unavailable),
            "followup after {} returned {followup_proc:?} instead of Unavailable",
            case.method
        );
    }
}

#[test]
fn proc_driver_keeps_transport_alive_on_well_formed_rpc_errors() {
    let server_path = PathBuf::from(env!("CARGO_BIN_EXE_lector-harness"));
    let directory = tempfile::tempdir().expect("create proc driver rpc error directory");
    let utterance = UtteranceId::new("u-rpc-err");

    for (index, method) in [
        "speech.playStatusCue",
        "speech.speak",
        "speech.stop",
        "speech.pause",
        "speech.resume",
        "speech.listVoices",
        "speech.getVoice",
        "speech.setVoice",
    ]
    .into_iter()
    .enumerate()
    {
        let pid_file = directory.path().join(format!("rpc-err-{index}.pid"));
        let mut driver = ProcDriver::new_with_args(
            &server_path,
            [
                "speech",
                "--pid-file",
                &pid_file.display().to_string(),
                "--sound-cues",
                "--resumable-pause",
                "--rpc-error",
                method,
            ],
        )
        .unwrap_or_else(|error| panic!("spawn stub for {method}: {error}"));
        let pid = read_pid_file(&pid_file);

        let result: anyhow::Result<()> = match method {
            "speech.playStatusCue" => {
                let played = Host::play_status_cue(&mut driver)
                    .expect("RPC error on playStatusCue returns Ok(false)");
                assert!(!played);
                Ok(())
            }
            "speech.speak" => Host::speak(&mut driver, &utterance, "sample", false),
            "speech.stop" => Host::stop(&mut driver, &utterance),
            "speech.pause" => Host::pause(&mut driver, &utterance).map(|_| ()),
            "speech.resume" => Host::resume(&mut driver, &utterance),
            "speech.listVoices" => Host::list_voices(&mut driver).map(|_| ()),
            "speech.getVoice" => Host::current_voice(&mut driver).map(|_| ()),
            "speech.setVoice" => Host::set_voice(&mut driver, "stub-b").map(|_| ()),
            other => unreachable!("unexpected method {other}"),
        };

        if method != "speech.playStatusCue" {
            let error = result.expect_err(&format!("{method} must surface RPC error"));
            let proc_error = error
                .downcast_ref::<ProcError>()
                .unwrap_or_else(|| panic!("{method} returned non-ProcError: {error:#}"));
            assert!(
                matches!(proc_error, ProcError::Rpc { code: -32602, .. }),
                "{method} returned {proc_error:?} instead of Rpc"
            );
            assert!(!proc_error.is_transport_failure());
        }

        assert_child_alive(pid);
        assert_eq!(
            Host::get_rate(&mut driver).expect("host remains usable after non-fatal RPC error"),
            50.0
        );
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn orator_host_advertises_capabilities_voices_and_settings_without_audio() {
    let mut host = NativeTestHost::spawn(Command::new(env!("CARGO_BIN_EXE_lector")).args([
        "tts",
        "--backend",
        "orator",
    ]));
    let initialized = host.rpc(
        1,
        "initialize",
        serde_json::json!({
            "protocol": {"major": 2, "minimumMinor": 0, "maximumMinor": 8},
            "client": {"name": "lector-test", "version": "1"},
            "clientCapabilities": {"speechEvents": true, "progressModes": ["utf8ByteOffset"]}
        }),
    );
    let result = &initialized["result"];
    assert_eq!(result["backend"]["id"], "orator");
    assert_eq!(result["backend"]["name"], "Orator");
    assert_eq!(result["capabilities"]["soundCues"], true);
    assert_eq!(result["capabilities"]["controls"]["stop"], "confirmed");
    assert_eq!(
        result["capabilities"]["controls"]["pauseResume"],
        "restartFromWord"
    );
    assert_eq!(result["capabilities"]["settings"]["rate"], "readWrite");
    assert_eq!(result["capabilities"]["settings"]["pitch"], "readWrite");
    assert_eq!(result["capabilities"]["settings"]["volume"], "readWrite");
    assert_eq!(
        result["capabilities"]["progress"]["modes"][0]["kind"],
        "utf8ByteOffset"
    );

    let voices = host.rpc(2, "speech.listVoices", serde_json::json!({}));
    let voice_list = voices["result"]["voices"].as_array().expect("voice list");
    assert!(!voice_list.is_empty());
    assert_eq!(voice_list[0]["id"], "cedar");

    let current = host.rpc(3, "speech.getVoice", serde_json::json!({}));
    assert_eq!(current["result"]["voice"]["id"], "cedar");

    let selected = host.rpc(
        4,
        "speech.setVoice",
        serde_json::json!({"voiceId": "cedar"}),
    );
    assert_eq!(selected["result"]["voice"]["id"], "cedar");

    let rate = host.rpc(5, "speech.setRate", serde_json::json!({"rate": 60.0}));
    let got_rate = rate["result"]["rate"].as_f64().expect("rate");
    assert!((got_rate - 60.0).abs() < 0.01);

    let pitch = host.rpc(6, "speech.setPitch", serde_json::json!({"pitch": 1.25}));
    assert!((pitch["result"]["pitch"].as_f64().expect("pitch") - 1.25).abs() < 0.01);

    let volume = host.rpc(7, "speech.setVolume", serde_json::json!({"volume": 0.5}));
    assert!((volume["result"]["volume"].as_f64().expect("volume") - 0.5).abs() < 0.01);

    host.finish();
}

#[cfg(target_os = "macos")]
mod native_speech {
    use super::*;

    #[test]
    #[ignore = "requires native audio; run scripts/test-native-speech"]
    fn directional_cue_reuses_prepared_readback_and_stops() {
        let directory = tempfile::tempdir().expect("speech test directory");
        let event_log = directory.path().join("events.jsonl");
        let mut host = NativeTestHost::spawn(
            Command::new(env!("CARGO_BIN_EXE_lector"))
                .arg("tts")
                .env("LECTOR_SPEECH_TEST_MUTE", "1")
                .env("LECTOR_SPEECH_EVENT_LOG", &event_log),
        );
        let initialized = host.rpc(
            1,
            "initialize",
            serde_json::json!({
                "protocol": {"major": 2, "minimumMinor": 4, "maximumMinor": 4},
                "client": {"name": "lector-test", "version": "1"},
                "clientCapabilities": {"speechEvents": true, "progressModes": ["utf8ByteOffset"]}
            }),
        );
        assert_eq!(initialized["result"]["capabilities"]["soundCues"], true);

        let standalone = host.rpc(
            8,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "standalone-first",
                "text": "",
                "cues": [{"cue": "right", "offset": 0}]
            }),
        );
        assert_eq!(standalone["result"]["accepted"], true);
        host.wait_for_completion("standalone-first");

        for (request, utterance) in [(2, "first"), (4, "again"), (6, "handoff")] {
            let accepted = host.rpc(
                request,
                "speech.speak",
                serde_json::json!({
                    "utteranceId": utterance,
                    "text": "One sample sentence ends here.",
                    "cues": [{"cue": "right", "offset": 0}]
                }),
            );
            assert_eq!(accepted["result"]["accepted"], true);
            host.frames
                .as_mut()
                .unwrap()
                .wait_for(NATIVE_TEST_DEADLINE, "first directional word", |frame| {
                    frame["params"]["utteranceId"] == utterance
                        && frame["params"]["event"]["type"] == "progress"
                        && frame["params"]["event"]["position"]["offset"] == 0
                })
                .unwrap();
            let deadline = Instant::now() + NATIVE_TEST_DEADLINE;
            loop {
                let events = fs::read_to_string(&event_log).unwrap();
                let count = events
                    .lines()
                    .filter(|line| {
                        serde_json::from_str::<Value>(line)
                            .is_ok_and(|entry| entry["event"] == "directional-cue-playing")
                    })
                    .count() as u64;
                if count == request / 2 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "cue playback clock did not advance"
                );
                thread::sleep(Duration::from_millis(10));
            }
            let stopped = host.rpc(
                request + 1,
                "speech.stop",
                serde_json::json!({"utteranceId": utterance}),
            );
            assert_eq!(stopped["result"]["accepted"], true);
            let ended = host
                .frames
                .as_mut()
                .unwrap()
                .wait_for(NATIVE_TEST_DEADLINE, "directional cancellation", |frame| {
                    frame["params"]["utteranceId"] == utterance
                        && frame["params"]["event"]["type"] == "ended"
                })
                .unwrap();
            assert_eq!(ended["params"]["event"]["reason"], "cancelled");
            if request == 2 {
                let deadline = Instant::now() + NATIVE_TEST_DEADLINE;
                while !fs::read_to_string(&event_log)
                    .unwrap()
                    .contains("directional-cue-cache-ready")
                {
                    assert!(Instant::now() < deadline, "short readback did not prepare");
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let events = fs::read_to_string(&event_log).unwrap();
        assert_eq!(events.matches("directional-cue-cache-hit").count(), 2);
        let standalone = host.rpc(
            9,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "standalone-last",
                "text": "",
                "cues": [{"cue": "right", "offset": 0}]
            }),
        );
        assert_eq!(standalone["result"]["accepted"], true);
        host.wait_for_completion("standalone-last");
        host.finish();
    }

    #[test]
    #[ignore = "requires native audio; run scripts/test-native-speech"]
    fn independent_status_tone_is_accepted_during_speech() {
        let mut host = NativeTestHost::spawn(
            Command::new(env!("CARGO_BIN_EXE_lector"))
                .arg("tts")
                .env("LECTOR_SPEECH_TEST_MUTE", "1"),
        );
        let initialized = host.rpc(
            1,
            "initialize",
            serde_json::json!({
                "protocol": {"major": 2, "minimumMinor": 8, "maximumMinor": 8},
                "client": {"name": "lector-test", "version": "1"},
                "clientCapabilities": {"speechEvents": true}
            }),
        );
        assert_eq!(initialized["result"]["capabilities"]["soundCues"], true);
        let accepted = host.rpc(
            2,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "reading", "text": "one two three four five six seven eight nine ten"
            }),
        );
        assert_eq!(accepted["result"]["accepted"], true);
        assert_eq!(
            host.rpc(3, "speech.playStatusCue", serde_json::json!({}))["result"]["played"],
            true
        );
        host.wait_for_completion("reading");
        host.finish();
    }

    #[test]
    #[ignore = "requires native audio; run scripts/test-native-speech"]
    fn orator_plays_with_cues_reports_word_progress_and_stops() {
        let mut host = NativeTestHost::spawn(
            Command::new(env!("CARGO_BIN_EXE_lector"))
                .args(["tts", "--backend", "orator"])
                .env("LECTOR_SPEECH_TEST_MUTE", "1"),
        );
        let initialized = host.rpc(
            1,
            "initialize",
            serde_json::json!({
                "protocol": {"major": 2, "minimumMinor": 8, "maximumMinor": 8},
                "client": {"name": "lector-test", "version": "1"},
                "clientCapabilities": {"speechEvents": true, "progressModes": ["utf8ByteOffset"]}
            }),
        );
        assert_eq!(initialized["result"]["backend"]["id"], "orator");
        assert_eq!(initialized["result"]["capabilities"]["soundCues"], true);

        let standalone = host.rpc(
            2,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "orator-standalone",
                "text": "",
                "cues": [{"cue": "right", "offset": 0}]
            }),
        );
        assert_eq!(standalone["result"]["accepted"], true);
        host.wait_for_completion("orator-standalone");

        let spoken = host.rpc(
            3,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "orator-link",
                "text": "Alpha beta gamma delta epsilon.",
                "cues": [{"cue": "link", "offset": 6}]
            }),
        );
        assert_eq!(spoken["result"]["accepted"], true);
        host.frames
            .as_mut()
            .unwrap()
            .wait_for(NATIVE_TEST_DEADLINE, "orator word progress", |frame| {
                frame["params"]["utteranceId"] == "orator-link"
                    && frame["params"]["event"]["type"] == "progress"
            })
            .unwrap();
        assert_eq!(
            host.rpc(4, "speech.playStatusCue", serde_json::json!({}))["result"]["played"],
            true
        );
        let stopped = host.rpc(
            5,
            "speech.stop",
            serde_json::json!({"utteranceId": "orator-link"}),
        );
        assert_eq!(stopped["result"]["accepted"], true);
        let ended = host
            .frames
            .as_mut()
            .unwrap()
            .wait_for(NATIVE_TEST_DEADLINE, "orator cancellation", |frame| {
                frame["params"]["utteranceId"] == "orator-link"
                    && frame["params"]["event"]["type"] == "ended"
            })
            .unwrap();
        assert_eq!(ended["params"]["event"]["reason"], "cancelled");
        host.finish();
    }

    #[test]
    #[ignore = "requires native audio; run scripts/test-native-speech"]
    fn program_status_overlay_plays_with_the_announcement() {
        let directory = tempfile::tempdir().expect("speech test directory");
        let event_log = directory.path().join("events.jsonl");
        let mut host = NativeTestHost::spawn(
            Command::new(env!("CARGO_BIN_EXE_lector"))
                .arg("tts")
                .env("LECTOR_SPEECH_TEST_MUTE", "1")
                .env("LECTOR_SPEECH_EVENT_LOG", &event_log),
        );
        let initialized = host.rpc(
            1,
            "initialize",
            serde_json::json!({
                "protocol": {"major": 2, "minimumMinor": 7, "maximumMinor": 7},
                "client": {"name": "lector-test", "version": "1"},
                "clientCapabilities": {"speechEvents": true, "progressModes": ["utf8ByteOffset"]}
            }),
        );
        assert_eq!(initialized["result"]["capabilities"]["soundCues"], true);
        let accepted = host.rpc(
            2,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "status",
                "text": "Fixture needs attention",
                "cues": [{"cue": "programStatus", "offset": 0}]
            }),
        );
        assert_eq!(accepted["result"]["accepted"], true);
        host.wait_for_completion("status");
        let events = fs::read_to_string(&event_log).unwrap();
        assert_eq!(events.matches("program-status-cue-begin").count(), 1);
        assert_eq!(events.matches("program-status-cue-playing").count(), 1);
        host.finish();
    }

    #[test]
    #[ignore = "requires native audio; run scripts/test-native-speech"]
    fn synchronized_sound_cues_complete_and_stop_with_speech() {
        let directory = tempfile::tempdir().expect("speech test directory");
        let event_log = directory.path().join("events.jsonl");
        let mut host = NativeTestHost::spawn(
            Command::new(env!("CARGO_BIN_EXE_lector"))
                .arg("tts")
                .env("LECTOR_SPEECH_TEST_MUTE", "1")
                .env("LECTOR_SPEECH_EVENT_LOG", &event_log),
        );
        let initialized = host.rpc(
            1,
            "initialize",
            serde_json::json!({
                "protocol": {"major": 2, "minimumMinor": 6, "maximumMinor": 6},
                "client": {"name": "lector-test", "version": "1"},
                "clientCapabilities": {"speechEvents": true, "progressModes": ["utf8ByteOffset"]}
            }),
        );
        assert_eq!(initialized["result"]["capabilities"]["soundCues"], true);

        let accepted = host.rpc(
            2,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "linked",
                "text": "One sample sentence ends here.",
                "cues": [{"cue": "link", "offset": 4}]
            }),
        );
        assert_eq!(accepted["result"]["accepted"], true);
        host.frames
            .as_mut()
            .unwrap()
            .wait_for(NATIVE_TEST_DEADLINE, "linked word playback", |frame| {
                frame["params"]["utteranceId"] == "linked"
                    && frame["params"]["event"]["type"] == "progress"
                    && frame["params"]["event"]["position"]["offset"] == 4
            })
            .unwrap();
        let stopped = host.rpc(
            3,
            "speech.stop",
            serde_json::json!({"utteranceId": "linked"}),
        );
        assert_eq!(stopped["result"]["accepted"], true);
        let ended = host
            .frames
            .as_mut()
            .unwrap()
            .wait_for(NATIVE_TEST_DEADLINE, "linked cancellation", |frame| {
                frame["params"]["utteranceId"] == "linked"
                    && frame["params"]["event"]["type"] == "ended"
            })
            .unwrap();
        assert_eq!(ended["params"]["event"]["reason"], "cancelled");

        assert!(
            fs::read_to_string(&event_log)
                .unwrap()
                .contains("link-cue-begin")
        );
        let log_after_link = fs::read_to_string(&event_log).unwrap();
        let accepted = host.rpc(
            4, "speech.speak",
            serde_json::json!({"utteranceId": "boundary", "text": "", "cues": [{"cue": "right", "offset": 0}]}),
        );
        assert_eq!(accepted["result"]["accepted"], true);
        host.wait_for_completion("boundary");
        let accepted = host.rpc(
            5,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "blank-boundary",
                "text": "",
                "cues": [{"cue": "right", "offset": 0}, {"cue": "blank", "offset": 0}]
            }),
        );
        assert_eq!(accepted["result"]["accepted"], true);
        host.wait_for_completion("blank-boundary");
        // The standalone pairs must not produce another speech callback.
        assert_eq!(fs::read_to_string(&event_log).unwrap(), log_after_link);
        let accepted = host.rpc(
            6,
            "speech.speak",
            serde_json::json!({
                "utteranceId":"exit", "text":"Next sample.", "cues":[{"cue":"linkExit","offset":0}]
            }),
        );
        assert_eq!(accepted["result"]["accepted"], true);
        host.wait_for_completion("exit");
        assert_eq!(
            fs::read_to_string(&event_log)
                .unwrap()
                .matches("link-cue-begin")
                .count(),
            2
        );
        let accepted = host.rpc(
            7,
            "speech.speak",
            serde_json::json!({
                "utteranceId": "two-links",
                "text": "Read these words and then those words.",
                "cues": [{"cue":"link","offset":5}, {"cue":"link","offset":26}]
            }),
        );
        assert_eq!(accepted["result"]["accepted"], true);
        host.wait_for_completion("two-links");
        // Only the live path logs these cue onsets. A rendered utterance
        // would finish without either event.
        assert_eq!(
            fs::read_to_string(&event_log)
                .unwrap()
                .matches("link-cue-begin")
                .count(),
            4
        );
        host.finish();
    }

    #[test]
    #[ignore = "requires native audio; run scripts/test-native-speech"]
    fn lector_tts_host_advances_past_its_first_utterance() {
        let directory = tempfile::tempdir().expect("speech test directory");
        let event_log = directory.path().join("events.jsonl");
        let mut host = NativeTestHost::spawn(
            Command::new(env!("CARGO_BIN_EXE_lector"))
                .arg("tts")
                .env("LECTOR_SPEECH_TEST_MUTE", "1")
                .env("LECTOR_SPEECH_EVENT_LOG", &event_log),
        );

        {
            let sample_text = "A sample sentence for the speech lifecycle test.";
            let before_initialize = host.rpc(
                1,
                "speech.speak",
                serde_json::json!({"utteranceId": "before", "text": "sample greeting"}),
            );
            assert_eq!(before_initialize["error"]["code"], -32600);
            assert!(
                before_initialize["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("not initialized"))
            );

            let initialized = host.rpc(
                2,
                "initialize",
                serde_json::json!({
                    "protocol": {"major": 2, "minimumMinor": 0, "maximumMinor": 0},
                    "client": {"name": "lector-test", "version": "1"},
                    "clientCapabilities": {
                        "speechEvents": true,
                        "progressModes": ["marker", "utf8ByteOffset"]
                    }
                }),
            );
            assert_eq!(
                initialized["result"]["protocol"],
                serde_json::json!({"major": 2, "minor": 0})
            );

            let first = host.rpc(
                3,
                "speech.speak",
                serde_json::json!({"utteranceId": "first", "text": "sample greeting"}),
            );
            assert!(first.get("error").is_none(), "native TTS error: {first}");
            wait_for_speech_events(&event_log, 1);
            host.wait_for_completion("first");
            let second = host.rpc(
                4,
                "speech.speak",
                serde_json::json!({"utteranceId": "second", "text": sample_text}),
            );
            assert!(second.get("error").is_none(), "native TTS error: {second}");
            thread::sleep(Duration::from_millis(100));
            let stopped = host.rpc(
                5,
                "speech.stop",
                serde_json::json!({"utteranceId": "second"}),
            );
            assert!(
                stopped.get("error").is_none(),
                "native TTS error: {stopped}"
            );
            let third = host.rpc(
                6,
                "speech.speak",
                serde_json::json!({"utteranceId": "third", "text": sample_text}),
            );
            assert!(third.get("error").is_none(), "native TTS error: {third}");
            wait_for_speech_events(&event_log, 2);
            host.wait_for_completion("third");
        }

        host.finish();
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
const NATIVE_TEST_DEADLINE: Duration = Duration::from_secs(15);

/// Frame reception is asynchronous so an unresponsive project-built host cannot
/// block the test in read_line. Unrelated notifications remain available to the
/// next expectation, including events received while waiting for an RPC reply.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct NativeTestFrames {
    receiver: mpsc::Receiver<Result<Value, String>>,
    pending: std::collections::VecDeque<Value>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl NativeTestFrames {
    fn wait_for(
        &mut self,
        timeout: Duration,
        description: &str,
        matches: impl Fn(&Value) -> bool,
    ) -> Result<Value, String> {
        if let Some(index) = self.pending.iter().position(&matches) {
            return Ok(self.pending.remove(index).expect("matching pending frame"));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("timed out waiting for {description}"));
            }
            let frame = self
                .receiver
                .recv_timeout(remaining)
                .map_err(|error| format!("waiting for {description}: {error}"))??;
            if matches(&frame) {
                return Ok(frame);
            }
            if self.pending.len() == 128 {
                return Err(format!(
                    "too many unrelated frames while waiting for {description}"
                ));
            }
            self.pending.push_back(frame);
        }
    }

    #[cfg(target_os = "macos")]
    fn completion(&mut self, id: &str, timeout: Duration) -> Result<(), String> {
        let event = self.wait_for(
            timeout,
            &format!("natural completion of utterance {id}"),
            |frame| {
                frame["method"] == "speech.event"
                    && frame["params"]["utteranceId"] == id
                    && frame["params"]["event"]["type"] == "ended"
            },
        )?;
        if event["params"]["event"]["reason"] != "completed" {
            return Err(format!(
                "utterance {id} did not complete naturally: {}",
                event["params"]["event"]
            ));
        }
        Ok(())
    }
}

/// Own the host, its pipes and its reader together. Assertion unwinding closes
/// stdin and terminates/reaps the child instead of leaving a native synthesizer
/// behind to interfere with the next test.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct NativeTestHost {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    frames: Option<NativeTestFrames>,
    reader: Option<thread::JoinHandle<()>>,
    reader_done: mpsc::Receiver<()>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl NativeTestHost {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn native test host");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("native test stdout");
        let (sender, receiver) = mpsc::sync_channel(16);
        let (done, reader_done) = mpsc::channel();
        let reader = thread::spawn(move || {
            use std::io::Read;
            let mut stdout = BufReader::new(stdout);
            loop {
                let mut bytes = Vec::new();
                let frame = match stdout
                    .by_ref()
                    .take((MAX_RPC_FRAME_BYTES + 1) as u64)
                    .read_until(b'\n', &mut bytes)
                {
                    Ok(0) => Err("native test host closed stdout".to_owned()),
                    Ok(_) if bytes.len() > MAX_RPC_FRAME_BYTES => {
                        Err("native test frame exceeds size bound".to_owned())
                    }
                    Ok(_) => serde_json::from_slice(&bytes)
                        .map_err(|error| format!("invalid native test frame: {error}")),
                    Err(error) => Err(format!("read native test frame: {error}")),
                };
                let failed = frame.is_err();
                if sender.send(frame).is_err() || failed {
                    break;
                }
            }
            let _ = done.send(());
        });
        Self {
            child,
            stdin,
            frames: Some(NativeTestFrames {
                receiver,
                pending: Default::default(),
            }),
            reader: Some(reader),
            reader_done,
        }
    }

    fn rpc(&mut self, id: u64, method: &str, params: Value) -> Value {
        let stdin = self.stdin.as_mut().expect("native test stdin");
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .expect("write native TTS request");
        stdin.flush().expect("flush native TTS request");
        self.frames
            .as_mut()
            .unwrap()
            .wait_for(
                NATIVE_TEST_DEADLINE,
                &format!("RPC {method} response {id}"),
                |frame| frame["id"] == id,
            )
            .unwrap_or_else(|error| panic!("{error}"))
    }

    #[cfg(target_os = "macos")]
    fn wait_for_completion(&mut self, id: &str) {
        self.frames
            .as_mut()
            .unwrap()
            .completion(id, NATIVE_TEST_DEADLINE)
            .unwrap_or_else(|error| panic!("{error}"));
    }

    fn finish(&mut self) {
        self.stdin.take();
        let status = self
            .wait_for_exit(NATIVE_TEST_DEADLINE)
            .expect("native test host did not exit after EOF");
        assert!(status.success(), "native test host exit: {status}");
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => return None,
            }
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl Drop for NativeTestHost {
    fn drop(&mut self) {
        self.stdin.take();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            if self.wait_for_exit(Duration::from_secs(2)).is_none() {
                eprintln!(
                    "native test host {} did not exit after kill",
                    self.child.id()
                );
            }
        }
        // Disconnect a reader blocked on the bounded channel before joining.
        self.frames.take();
        if self
            .reader_done
            .recv_timeout(Duration::from_secs(2))
            .is_ok()
            && let Some(reader) = self.reader.take()
        {
            let _ = reader.join();
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn native_test_frame_waits_preserve_events_and_require_natural_completion() {
    let (sender, receiver) = mpsc::channel();
    let complete = serde_json::json!({"method":"speech.event","params":{"utteranceId":"sample","event":{"type":"ended","reason":"completed"}}});
    sender.send(Ok(complete)).unwrap();
    sender
        .send(Ok(serde_json::json!({"id":1,"result":{}})))
        .unwrap();
    let mut frames = NativeTestFrames {
        receiver,
        pending: Default::default(),
    };
    assert!(
        frames
            .wait_for(Duration::from_millis(100), "reply", |frame| frame["id"]
                == 1)
            .is_ok()
    );
    assert!(
        frames
            .completion("sample", Duration::from_millis(100))
            .is_ok()
    );
    sender.send(Ok(serde_json::json!({"method":"speech.event","params":{"utteranceId":"sample","event":{"type":"ended","reason":"cancelled"}}}))).unwrap();
    assert!(
        frames
            .completion("sample", Duration::from_millis(100))
            .unwrap_err()
            .contains("did not complete naturally")
    );
    assert!(
        frames
            .completion("missing", Duration::from_millis(1))
            .is_err()
    );
    drop(sender);
    assert!(
        frames
            .wait_for(Duration::from_millis(100), "closed stream", |_| true)
            .is_err()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn native_test_host_cleanup_reaps_an_unresponsive_project_fixture() {
    let mut host = NativeTestHost::spawn(
        Command::new(env!("CARGO_BIN_EXE_lector-harness"))
            .arg("speech")
            .args(["--adversary", "stall-on-initialize"]),
    );
    let pid = host.child.id();
    // The fixture deliberately does not reply. Exercise the same bounded wait
    // without native speech or any external host application.
    writeln!(
        host.stdin.as_mut().unwrap(),
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}}"
    )
    .unwrap();
    assert!(
        host.frames
            .as_mut()
            .unwrap()
            .wait_for(Duration::from_millis(100), "stalled fixture", |_| true)
            .is_err()
    );
    drop(host);
    let result = nix::sys::wait::waitpid(
        nix::unistd::Pid::from_raw(pid as i32),
        Some(nix::sys::wait::WaitPidFlag::WNOHANG),
    );
    assert_eq!(
        result,
        Err(nix::errno::Errno::ECHILD),
        "fixture must already be reaped"
    );
}

#[cfg(target_os = "macos")]
fn wait_for_speech_events(path: &std::path::Path, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let count = fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|line| {
                serde_json::from_str::<Value>(line).is_ok_and(|record| record["event"] == "begin")
            })
            .count();
        if count >= expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "native TTS emitted {count} of {expected} expected utterance starts"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
