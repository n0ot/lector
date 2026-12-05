use lector::speech::{
    Driver, Speech, SpeechCues, SpeechServerSpec, UtteranceBoundary,
    protocol::{PROTOCOL_MAX_MINOR, UtteranceId},
    supervisor::{Supervisor, SupervisorEvent},
    worker::BoundedAsyncDriver,
};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use serde_json::Value;
use std::{
    fs,
    os::fd::BorrowedFd,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(name: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let sequence = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lector-speech-supervisor-{name}-{}-{unique}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create speech supervisor test directory");
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct StubSpec {
    state: PathBuf,
    log: PathBuf,
    spec: SpeechServerSpec,
}

fn stub_spec(
    directory: &TestDirectory,
    prefix: &str,
    identity: &str,
    fail_start_generations: Option<&str>,
    crash_speak_generations: Option<&str>,
) -> StubSpec {
    let state = directory.path(&format!("{prefix}-state"));
    let log = directory.path(&format!("{prefix}-rpc.jsonl"));
    let mut args = vec![
        "speech".to_owned(),
        "--lifecycle-state".to_owned(),
        state.display().to_string(),
        "--rpc-log".to_owned(),
        log.display().to_string(),
        "--identity".to_owned(),
        identity.to_owned(),
    ];
    if let Some(generations) = fail_start_generations {
        args.extend([
            "--fail-start-generations".to_owned(),
            generations.to_owned(),
        ]);
    }
    if let Some(generations) = crash_speak_generations {
        args.extend([
            "--crash-speak-generations".to_owned(),
            generations.to_owned(),
        ]);
    }
    StubSpec {
        state,
        log,
        spec: SpeechServerSpec::Process {
            program: env!("CARGO_BIN_EXE_lector-harness").to_owned(),
            args,
        },
    }
}

fn generation(path: &Path) -> u64 {
    fs::read_to_string(path)
        .expect("read lifecycle state")
        .trim()
        .parse()
        .expect("parse lifecycle generation")
}

fn records(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .expect("read RPC log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse RPC log record"))
        .collect()
}

fn speech_records(path: &Path) -> Vec<Value> {
    records(path)
        .into_iter()
        .filter(|record| matches!(record["method"].as_str(), Some("speak" | "speech.speak")))
        .collect()
}

fn numeric_param_is(record: &Value, name: &str, expected: f64) -> bool {
    record["params"][name]
        .as_f64()
        .is_some_and(|actual| (actual - expected).abs() < 1.0e-6)
}

#[test]
fn real_process_startup_retries_once_after_the_first_generation_fails() {
    let directory = TestDirectory::new("startup-retry");
    let stub = stub_spec(&directory, "server", "retry", Some("1"), None);
    let mut supervisor = Supervisor::new(stub.spec);

    supervisor.set_rate(75.0).unwrap();
    assert_eq!(
        supervisor.set_pitch_option(0.75).unwrap(),
        lector::speech::SetOptionOutcome::Accepted
    );
    assert_eq!(
        supervisor.set_volume_option(0.5).unwrap(),
        lector::speech::SetOptionOutcome::Accepted
    );
    supervisor.start().expect("second generation starts");

    assert_eq!(generation(&stub.state), 2);
    let records = records(&stub.log);
    assert!(records.iter().any(|record| {
        record["generation"] == 2
            && record["method"] == "initialize"
            && record["identity"] == "retry"
            && record["params"]["protocol"]["minimumMinor"] == 2
            && record["params"]["protocol"]["maximumMinor"] == PROTOCOL_MAX_MINOR
    }));
    assert!(records.iter().any(|record| {
        record["generation"] == 2
            && record["method"] == "speech.setPitch"
            && numeric_param_is(record, "pitch", 0.75)
    }));
    assert!(records.iter().any(|record| {
        record["generation"] == 2
            && record["method"] == "speech.setVolume"
            && numeric_param_is(record, "volume", 0.5)
    }));
    assert!(records.iter().any(|record| {
        record["generation"] == 2
            && matches!(
                record["method"].as_str(),
                Some("set_rate" | "speech.setRate")
            )
            && record["params"]["rate"].as_f64() == Some(75.0)
    }));
}

#[test]
fn real_process_startup_fails_after_exactly_two_attempts() {
    let directory = TestDirectory::new("startup-fails-twice");
    let stub = stub_spec(&directory, "server", "never-ready", Some("1,2"), None);
    let mut supervisor = Supervisor::new(stub.spec);

    let error = supervisor.start().expect_err("both starts must fail");
    assert!(format!("{error:#}").contains("startup failed twice"));
    assert_eq!(generation(&stub.state), 2);

    supervisor
        .start()
        .expect_err("a terminal startup error must remain terminal");
    assert_eq!(generation(&stub.state), 2, "must not attempt a third start");
}

#[test]
fn real_process_crash_restarts_without_replaying_uncertain_speech() {
    let directory = TestDirectory::new("runtime-restart");
    let stub = stub_spec(&directory, "server", "restart", None, Some("1"));
    let mut supervisor = Supervisor::new(stub.spec);
    let handle = supervisor.handle();
    supervisor.set_rate(70.0).unwrap();
    supervisor.set_pitch_option(0.8).unwrap();
    supervisor.set_volume_option(0.6).unwrap();
    supervisor.start().unwrap();

    supervisor
        .speak("possibly delivered", false)
        .expect_err("first server dies before acknowledging speech");
    assert_eq!(generation(&stub.state), 2, "the server is restarted once");
    supervisor.speak("definitely later", true).unwrap();

    let speech = speech_records(&stub.log);
    assert_eq!(speech.len(), 2);
    assert_eq!(speech[0]["generation"], 1);
    assert_eq!(speech[0]["params"]["text"], "possibly delivered");
    assert_eq!(speech[1]["generation"], 2);
    assert_eq!(speech[1]["params"]["text"], "definitely later");
    assert!(speech.iter().all(|record| {
        record["generation"] != 2 || record["params"]["text"] != "possibly delivered"
    }));
    assert!(records(&stub.log).iter().any(|record| {
        record["generation"] == 2
            && matches!(
                record["method"].as_str(),
                Some("set_rate" | "speech.setRate")
            )
            && record["params"]["rate"].as_f64() == Some(70.0)
    }));
    assert!(records(&stub.log).iter().any(|record| {
        record["generation"] == 2
            && record["method"] == "speech.setPitch"
            && numeric_param_is(record, "pitch", 0.8)
    }));
    assert!(records(&stub.log).iter().any(|record| {
        record["generation"] == 2
            && record["method"] == "speech.setVolume"
            && numeric_param_is(record, "volume", 0.6)
    }));
    assert!(handle.take_events().is_empty());
}

#[test]
fn second_real_process_crash_inside_thirty_seconds_is_fatal() {
    let directory = TestDirectory::new("second-runtime-crash");
    let stub = stub_spec(&directory, "server", "crash-twice", None, Some("1,2"));
    let mut supervisor = Supervisor::new(stub.spec);
    let handle = supervisor.handle();
    supervisor.start().unwrap();

    supervisor.speak("first crash", false).unwrap_err();
    supervisor.speak("second crash", false).unwrap_err();

    assert_eq!(
        generation(&stub.state),
        2,
        "fatal path must not spawn again"
    );
    assert!(matches!(
        handle.take_events().as_slice(),
        [SupervisorEvent::Fatal(message)] if message.contains("within 30 seconds")
    ));
}

#[test]
fn failed_real_process_restart_is_fatal() {
    let directory = TestDirectory::new("restart-fails");
    let stub = stub_spec(
        &directory,
        "server",
        "restart-failure",
        Some("2"),
        Some("1"),
    );
    let mut supervisor = Supervisor::new(stub.spec);
    let handle = supervisor.handle();
    supervisor.start().unwrap();

    supervisor
        .speak("crash before failed restart", false)
        .unwrap_err();

    assert_eq!(generation(&stub.state), 2);
    assert!(matches!(
        handle.take_events().as_slice(),
        [SupervisorEvent::Fatal(message)] if message.contains("restarting the speech server failed")
    ));
}

#[test]
fn real_process_reconfiguration_is_transactional_and_preserves_exact_args() {
    let directory = TestDirectory::new("reconfigure");
    let old = stub_spec(&directory, "old", "old server", None, None);
    let mut supervisor = Supervisor::new(old.spec);
    let handle = supervisor.handle();
    supervisor.set_rate(60.0).unwrap();
    supervisor.start().unwrap();

    let rejected = SpeechServerSpec::Process {
        program: directory
            .path("missing speech server")
            .display()
            .to_string(),
        args: vec!["never-run".to_owned()],
    };
    supervisor
        .configure_server(rejected)
        .expect_err("missing replacement is rejected");
    assert!(matches!(
        handle.take_events().as_slice(),
        [SupervisorEvent::ReconfigureFailed(message)] if message.contains("replace speech server")
    ));
    supervisor.speak("old remains active", false).unwrap();
    assert!(speech_records(&old.log).iter().any(|record| {
        record["identity"] == "old server" && record["params"]["text"] == "old remains active"
    }));

    let exact_identity = "two words, '$not-expanded', and \\backslashes";
    let replacement = stub_spec(&directory, "new", exact_identity, None, None);
    let accepted = replacement.spec.clone();
    supervisor.configure_server(accepted.clone()).unwrap();
    assert_eq!(
        handle.take_events(),
        [SupervisorEvent::Reconfigured(accepted)]
    );
    supervisor.speak("new is active", true).unwrap();

    let replacement_records = records(&replacement.log);
    assert!(replacement_records.iter().all(|record| {
        record["identity"].as_str() == Some(exact_identity) && record["generation"] == 1
    }));
    assert!(replacement_records.iter().any(|record| {
        matches!(
            record["method"].as_str(),
            Some("set_rate" | "speech.setRate")
        ) && record["params"]["rate"].as_f64() == Some(60.0)
    }));
    assert!(
        speech_records(&replacement.log)
            .iter()
            .any(|record| record["params"]["text"] == "new is active")
    );
    assert!(
        !speech_records(&old.log)
            .iter()
            .any(|record| record["params"]["text"] == "new is active")
    );
}

fn supervisor_stub_with_flags(
    directory: &TestDirectory,
    prefix: &str,
    extra_args: &[&str],
) -> (StubSpec, PathBuf) {
    let state = directory.path(&format!("{prefix}-state"));
    let log = directory.path(&format!("{prefix}-rpc.jsonl"));
    let pid_file = directory.path(&format!("{prefix}.pid"));
    let mut args = vec![
        "speech".to_owned(),
        "--lifecycle-state".to_owned(),
        state.display().to_string(),
        "--rpc-log".to_owned(),
        log.display().to_string(),
        "--pid-file".to_owned(),
        pid_file.display().to_string(),
        "--identity".to_owned(),
        prefix.to_owned(),
    ];
    args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    (
        StubSpec {
            state,
            log,
            spec: SpeechServerSpec::Process {
                program: env!("CARGO_BIN_EXE_lector-harness").to_owned(),
                args,
            },
        },
        pid_file,
    )
}

fn read_pid(path: &Path) -> i32 {
    fs::read_to_string(path)
        .expect("read pid file")
        .trim()
        .parse()
        .expect("parse pid")
}

fn assert_reaped(pid: i32) {
    let status = nix::sys::wait::waitpid(
        nix::unistd::Pid::from_raw(pid),
        Some(nix::sys::wait::WaitPidFlag::WNOHANG),
    );
    assert_eq!(
        status,
        Err(nix::errno::Errno::ECHILD),
        "failed host process {pid} must be reaped"
    );
}

#[test]
fn malformed_rpc_responses_trigger_supervisor_recovery_without_leaving_wedged_host() {
    let directory = TestDirectory::new("invalid-response-recovery");

    for method in [
        "speech.speak",
        "speech.stop",
        "speech.pause",
        "speech.resume",
        "speech.playStatusCue",
        "speech.listVoices",
        "speech.getVoice",
        "speech.setVoice",
    ] {
        let prefix = method.replace('.', "-");
        let (stub, pid_file) = supervisor_stub_with_flags(
            &directory,
            &prefix,
            &[
                "--sound-cues",
                "--resumable-pause",
                "--hold-active",
                "--invalid-response",
                method,
            ],
        );
        let mut supervisor = Supervisor::new(stub.spec);
        let handle = supervisor.handle();
        supervisor.start().expect("start generation 1");
        assert_eq!(generation(&stub.state), 1);
        let gen1_pid = read_pid(&pid_file);

        match method {
            "speech.speak" => {
                supervisor
                    .speak("uncertain", false)
                    .expect_err("malformed speak response triggers failure");
            }
            "speech.stop" => {
                supervisor.speak("active", false).unwrap();
                supervisor
                    .stop()
                    .expect_err("malformed stop response triggers failure");
            }
            "speech.pause" => {
                supervisor.speak("active", false).unwrap();
                supervisor
                    .pause()
                    .expect_err("malformed pause response triggers failure");
            }
            "speech.resume" => {
                supervisor.speak("active", false).unwrap();
                supervisor.pause().unwrap();
                supervisor
                    .resume()
                    .expect_err("malformed resume response triggers failure");
            }
            "speech.playStatusCue" => {
                supervisor
                    .play_status_cue()
                    .expect_err("malformed playStatusCue response triggers failure");
            }
            "speech.listVoices" => {
                std::thread::sleep(std::time::Duration::from_millis(275));
                supervisor
                    .poll()
                    .expect_err("malformed listVoices response triggers failure");
            }
            "speech.getVoice" => {
                std::thread::sleep(std::time::Duration::from_millis(275));
                supervisor.poll().expect("listVoices succeeds");
                supervisor
                    .poll()
                    .expect_err("malformed getVoice response triggers failure");
            }
            "speech.setVoice" => {
                supervisor
                    .set_voice_option("stub-b")
                    .expect_err("malformed setVoice response triggers failure");
            }
            other => unreachable!("unexpected method {other}"),
        }

        assert_eq!(
            generation(&stub.state),
            2,
            "{method} invalid response must immediately restart to generation 2"
        );
        assert_reaped(gen1_pid);
        let gen2_pid = read_pid(&pid_file);
        assert_ne!(gen2_pid, gen1_pid);
        assert!(
            handle.take_events().is_empty(),
            "single recovery must not be fatal"
        );

        supervisor.speak("recovered", true).unwrap_or_else(|error| {
            panic!("generation 2 must be healthy after {method}: {error:#}")
        });
        if method == "speech.playStatusCue" {
            supervisor
                .play_status_cue()
                .expect("generation 2 playStatusCue succeeds");
        } else if method == "speech.setVoice" {
            assert_eq!(
                supervisor
                    .set_voice_option("stub-b")
                    .expect("generation 2 setVoice succeeds"),
                lector::speech::SetOptionOutcome::Accepted
            );
        }
    }
}

#[test]
fn well_formed_rpc_errors_do_not_trigger_supervisor_recovery() {
    let directory = TestDirectory::new("nonfatal-rpc-errors");

    for method in [
        "speech.playStatusCue",
        "speech.speak",
        "speech.stop",
        "speech.pause",
        "speech.resume",
        "speech.setVoice",
    ] {
        let prefix = format!("rpc-err-{}", method.replace('.', "-"));
        let (stub, pid_file) = supervisor_stub_with_flags(
            &directory,
            &prefix,
            &[
                "--sound-cues",
                "--resumable-pause",
                "--hold-active",
                "--rpc-error",
                method,
            ],
        );
        let mut supervisor = Supervisor::new(stub.spec);
        let handle = supervisor.handle();
        supervisor.start().unwrap();
        let gen1_pid = read_pid(&pid_file);

        match method {
            "speech.playStatusCue" => {
                supervisor
                    .play_status_cue()
                    .expect("RPC error on playStatusCue is non-fatal");
            }
            "speech.speak" => {
                supervisor
                    .speak("rejected", false)
                    .expect_err("RPC error surfaces to caller");
            }
            "speech.stop" => {
                supervisor.speak("active", false).unwrap();
                supervisor.stop().expect_err("RPC error surfaces to caller");
            }
            "speech.pause" => {
                supervisor.speak("active", false).unwrap();
                supervisor
                    .pause()
                    .expect_err("RPC error surfaces to caller");
            }
            "speech.resume" => {
                supervisor.speak("active", false).unwrap();
                supervisor.pause().unwrap();
                supervisor
                    .resume()
                    .expect_err("RPC error surfaces to caller");
            }
            "speech.setVoice" => {
                supervisor
                    .set_voice_option("stub-b")
                    .expect_err("RPC error surfaces to caller");
            }
            other => unreachable!("unexpected method {other}"),
        }

        assert_eq!(
            generation(&stub.state),
            1,
            "{method} RPC error must not restart the speech host"
        );
        assert_eq!(read_pid(&pid_file), gen1_pid);
        assert!(handle.take_events().is_empty());
        assert_eq!(supervisor.get_rate(), 50.0);
    }
}

#[test]
fn real_process_worker_idles_at_zero_hz_and_wakes_on_pipe_deadlines_and_eof() {
    struct CountingSupervisor {
        inner: Supervisor,
        polls: Arc<AtomicUsize>,
        idle_checks: Arc<AtomicUsize>,
        last_revision: Arc<AtomicU64>,
    }

    impl Driver for CountingSupervisor {
        fn speak(&mut self, text: &str, interrupt: bool) -> anyhow::Result<()> {
            self.inner.speak(text, interrupt)
        }

        fn speak_utterance(
            &mut self,
            id: &UtteranceId,
            text: &str,
            interrupt: bool,
        ) -> anyhow::Result<()> {
            self.inner.speak_utterance(id, text, interrupt)
        }

        fn speak_utterance_with_boundary(
            &mut self,
            id: &UtteranceId,
            text: &str,
            interrupt: bool,
            boundary: UtteranceBoundary,
        ) -> anyhow::Result<()> {
            self.inner
                .speak_utterance_with_boundary(id, text, interrupt, boundary)
        }

        fn speak_utterance_with_cues(
            &mut self,
            id: &UtteranceId,
            text: &str,
            interrupt: bool,
            boundary: UtteranceBoundary,
            cues: SpeechCues,
        ) -> anyhow::Result<()> {
            self.inner
                .speak_utterance_with_cues(id, text, interrupt, boundary, cues)
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            self.inner.stop()
        }

        fn poll(&mut self) -> anyhow::Result<()> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            self.inner.poll()
        }

        fn event_source(&self) -> Option<(u64, BorrowedFd<'_>)> {
            self.inner.event_source()
        }

        fn has_pending_events(&self) -> bool {
            self.inner.has_pending_events()
        }

        fn next_poll_deadline(&self) -> Option<Instant> {
            self.idle_checks.fetch_add(1, Ordering::SeqCst);
            self.inner.next_poll_deadline()
        }

        fn supports_ordered_utterances(&self) -> bool {
            self.inner.supports_ordered_utterances()
        }

        fn get_rate(&self) -> f32 {
            self.inner.get_rate()
        }

        fn set_rate(&mut self, rate: f32) -> anyhow::Result<()> {
            self.inner.set_rate(rate)
        }

        fn option_state(&self) -> lector::speech::OptionState {
            self.inner.option_state()
        }

        fn option_state_snapshot(&self) -> Arc<lector::speech::OptionState> {
            self.inner.option_state_snapshot()
        }

        fn option_state_revision(&self) -> Option<u64> {
            let revision = self.inner.option_state_revision();
            if let Some(rev) = revision {
                self.last_revision.store(rev, Ordering::Release);
            }
            revision
        }

        fn start(&mut self) -> anyhow::Result<()> {
            self.inner.start()
        }

        fn shutdown(&mut self) {
            self.inner.shutdown();
        }
    }

    let directory = TestDirectory::new("event-driven-worker");
    let (stub, pid_file) = supervisor_stub_with_flags(
        &directory,
        "server",
        &["--hold-active", "--complete-after-ms", "60"],
    );
    let supervisor = Supervisor::new(stub.spec);
    let handle = supervisor.handle();
    let polls = Arc::new(AtomicUsize::new(0));
    let idle_checks = Arc::new(AtomicUsize::new(0));
    let last_revision = Arc::new(AtomicU64::new(0));
    let shutdown_handle = handle.clone();
    let driver = BoundedAsyncDriver::new_with_shutdown(
        CountingSupervisor {
            inner: supervisor,
            polls: Arc::clone(&polls),
            idle_checks: Arc::clone(&idle_checks),
            last_revision: Arc::clone(&last_revision),
        },
        move || shutdown_handle.terminate(),
    )
    .expect("start bounded speech worker");
    let mut speech = Speech::new(Box::new(driver));
    speech.start().expect("start stub speech host");

    let wait_for_idle_settle = |polls: &AtomicUsize, idle_checks: &AtomicUsize| -> (usize, usize) {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let first = (
                polls.load(Ordering::SeqCst),
                idle_checks.load(Ordering::SeqCst),
            );
            std::thread::sleep(Duration::from_millis(30));
            let second = (
                polls.load(Ordering::SeqCst),
                idle_checks.load(Ordering::SeqCst),
            );
            if first == second && second.1 > 0 {
                return second;
            }
            assert!(
                Instant::now() < deadline,
                "worker did not settle to 0 Hz (first={first:?}, second={second:?})"
            );
        }
    };

    let has_get_voice = |gen_id: u64| {
        records(&stub.log)
            .iter()
            .any(|record| record["generation"] == gen_id && record["method"] == "speech.getVoice")
    };

    let wait_discovery = Instant::now() + Duration::from_secs(2);
    while speech.voices().is_none() || speech.voice().is_none() || !has_get_voice(1) {
        assert!(
            Instant::now() < wait_discovery,
            "voice discovery did not complete on schedule"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let gen1_revision = last_revision.load(Ordering::Acquire);
    let gen1_pid = read_pid(&pid_file);

    // Wait for any single edge-triggered post-`getVoice` drain to settle, then
    // confirm 0 Hz (neither `poll()` nor idle loop wakeups) over a 150 ms idle window.
    let settled = wait_for_idle_settle(&polls, &idle_checks);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        (
            polls.load(Ordering::SeqCst),
            idle_checks.load(Ordering::SeqCst),
        ),
        settled,
        "idle ProcDriver-backed worker must perform zero periodic polls or idle wakeups"
    );

    // Multi-paragraph utterance exercises pipe completion + ParagraphDelay deadline.
    let submitted_at = Instant::now();
    speech
        .speak("First paragraph.\n\nSecond paragraph.", false)
        .expect("submit multi-paragraph utterance");
    let mut ended_count = 0usize;
    let wait_paragraphs = Instant::now() + Duration::from_secs(2);
    while ended_count < 2 {
        assert!(
            Instant::now() < wait_paragraphs,
            "multi-paragraph speech did not finish in time (ended_count={ended_count})"
        );
        for event in handle.take_reader_events() {
            if event.kind == lector::speech::ReaderSpeechEventKind::Ended {
                ended_count += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // 60ms first utterance + 100ms paragraph pause + 60ms second utterance.
    assert!(submitted_at.elapsed() >= Duration::from_millis(140));
    let spoken = speech_records(&stub.log);
    assert_eq!(spoken.len(), 2);
    assert_eq!(spoken[0]["params"]["text"], "First paragraph.");
    assert_eq!(spoken[1]["params"]["text"], "Second paragraph.");

    let after_paragraphs = wait_for_idle_settle(&polls, &idle_checks);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        (
            polls.load(Ordering::SeqCst),
            idle_checks.load(Ordering::SeqCst),
        ),
        after_paragraphs
    );

    // Kill generation 1 while worker is completely idle -> immediate EOF -> restart to gen 2.
    // Wait for `handle.reader_support().generation >= 2` before reading the fixture's
    // state/pid files so we never race with the child truncating and rewriting them.
    kill(Pid::from_raw(gen1_pid), Signal::SIGKILL).expect("kill generation 1");
    let wait_restart = Instant::now() + Duration::from_secs(2);
    while handle.reader_support().generation < 2 {
        assert!(
            Instant::now() < wait_restart,
            "idle EOF did not trigger supervisor restart"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(generation(&stub.state), 2);
    let gen2_pid = read_pid(&pid_file);
    assert_ne!(gen2_pid, gen1_pid);

    // Wait for gen 2's refreshed option snapshot (`clear_active` + `getVoice`), not gen 1's cache,
    // then confirm 0 Hz idle again.
    let wait_gen2_discovery = Instant::now() + Duration::from_secs(2);
    while last_revision.load(Ordering::Acquire) < gen1_revision + 2
        || speech.voices().is_none()
        || speech.voice().is_none()
        || !has_get_voice(2)
    {
        assert!(Instant::now() < wait_gen2_discovery);
        std::thread::sleep(Duration::from_millis(5));
    }
    let gen2_idle = wait_for_idle_settle(&polls, &idle_checks);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        (
            polls.load(Ordering::SeqCst),
            idle_checks.load(Ordering::SeqCst),
        ),
        gen2_idle
    );

    speech
        .speak("After restart", true)
        .expect("speak on restarted generation 2");
    let wait_gen2_end = Instant::now() + Duration::from_secs(2);
    loop {
        if handle
            .take_reader_events()
            .iter()
            .any(|event| event.kind == lector::speech::ReaderSpeechEventKind::Ended)
        {
            break;
        }
        assert!(Instant::now() < wait_gen2_end);
        std::thread::sleep(Duration::from_millis(5));
    }

    // Second kill within 30s -> fatal EOF without busy-spinning.
    kill(Pid::from_raw(gen2_pid), Signal::SIGKILL).expect("kill generation 2");
    let wait_fatal = Instant::now() + Duration::from_secs(2);
    loop {
        let events = handle.take_events();
        if !events.is_empty() {
            assert!(matches!(
                events.as_slice(),
                [SupervisorEvent::Fatal(message)] if message.contains("within 30 seconds")
            ));
            break;
        }
        assert!(Instant::now() < wait_fatal);
        std::thread::sleep(Duration::from_millis(5));
    }
    let fatal_idle = wait_for_idle_settle(&polls, &idle_checks);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        (
            polls.load(Ordering::SeqCst),
            idle_checks.load(Ordering::SeqCst),
        ),
        fatal_idle
    );

    let shutdown_started = Instant::now();
    speech.shutdown();
    assert!(shutdown_started.elapsed() < Duration::from_secs(1));
}

#[cfg(target_os = "macos")]
mod native_speech {
    use super::*;

    #[test]
    #[ignore = "requires native audio; run scripts/test-native-speech"]
    fn native_speech_parent_watchdog_rejects_a_mismatched_parent_promptly() {
        let started = Instant::now();
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_lector"))
            .args(["tts", "--parent-pid", &u32::MAX.to_string()])
            .env("LECTOR_SPEECH_TEST_MUTE", "1")
            .spawn()
            .expect("spawn native speech helper with mismatched parent");
        let deadline = started + Duration::from_secs(2);
        loop {
            if let Some(status) = child.try_wait().expect("query native speech helper") {
                assert!(!status.success());
                assert!(started.elapsed() < Duration::from_secs(2));
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("native speech parent watchdog did not exit within two seconds");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
