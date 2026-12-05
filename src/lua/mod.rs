use self::ext::LuaResultExt;
use crate::screen_reader::ScreenReader;
use anyhow::{Context as AnyhowContext, anyhow};
use mlua::{Error, Function, Lua, LuaOptions, Result, StdLib, Table, Value};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    rc::Rc,
};

mod access;
use access::ReaderAccess;
pub(crate) use access::enter;

pub(crate) mod automation;
mod ext;
mod inspect;
mod meta;
mod options;

pub fn setup<F>(
    init_lua_file: PathBuf,
    load_init_file: bool,
    screen_reader: &mut ScreenReader,
    after: F,
) -> Result<()>
where
    F: FnOnce(&mut ScreenReader) -> anyhow::Result<()>,
{
    let config_file = if load_init_file && !init_lua_file.as_os_str().is_empty() {
        Some(std::path::absolute(&init_lua_file).map_err(Error::external)?)
    } else {
        None
    };
    let config_dir = config_file
        .as_deref()
        .map(effective_config_dir)
        .transpose()?
        .flatten();
    screen_reader.set_config_file(config_file.clone());
    screen_reader.set_config_dir(config_dir);
    let previous_time_format = screen_reader.time_format().as_str().to_owned();
    let lua = install_configuration_context(screen_reader)?;

    let configuration_result = if let Some(init_lua_file) = config_file.as_ref()
        && init_lua_file.is_file()
    {
        enter(&lua, screen_reader, || {
            load_file(&lua, init_lua_file).and_then(|function| function.call::<()>(()))
        })
    } else {
        Ok(())
    };
    screen_reader.finish_lua_configuration();
    if let Err(error) = configuration_result {
        screen_reader
            .set_time_format(&previous_time_format)
            .expect("the previously active time format remains valid");
        return Err(error);
    }

    let result = after(screen_reader);
    match result {
        Ok(()) => {
            screen_reader
                .hook_on_shutdown("exit")
                .map_err(Error::external)?;
            Ok(())
        }
        Err(err) => {
            let detail = format!("{err:#}");
            let _ = screen_reader.hook_on_error(&detail, "runtime");
            let _ = screen_reader.hook_on_shutdown("error");
            Err(Error::external(anyhow!(detail)))
        }
    }
}

fn install_configuration_context(screen_reader: &mut ScreenReader) -> Result<Rc<Lua>> {
    let lua = Rc::new(Lua::new_with(
        StdLib::ALL_SAFE | StdLib::JIT,
        LuaOptions::default(),
    )?);
    screen_reader.set_lua_context(Rc::clone(&lua));
    let access = ReaderAccess::install(&lua, true);
    install_api_static(&lua, access.clone())?;
    install_config_module_searcher(&lua, access.clone())?;
    meta::setup_static(&lua, access.clone())?;
    Ok(lua)
}

/// Load the selected init.lua and every required module into a fresh Lua VM,
/// then publish the complete generation only after evaluation succeeds.
pub(crate) fn reload_configuration(screen_reader: &mut ScreenReader) -> anyhow::Result<PathBuf> {
    let config_file = screen_reader
        .config_file()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow!("configuration reload is disabled by --no-config"))?;
    if !config_file.is_file() {
        return Err(anyhow!(
            "configuration file does not exist: {}",
            config_file.display()
        ));
    }

    let (mut candidate, configured_speech_options) = screen_reader.lua_reload_candidate();
    let lua = install_configuration_context(&mut candidate)
        .context("create replacement Lua configuration context")?;
    enter(&lua, &mut candidate, || {
        load_file(&lua, &config_file).and_then(|function| function.call::<()>(()))
    })
    .with_context(|| format!("load {}", config_file.display()))?;
    candidate.finish_lua_configuration();

    if candidate.speech_server_spec() != screen_reader.startup_lua_speech_server_spec() {
        return Err(anyhow!(
            "lector.o.speech.server is startup-only and changed; restart Lector to apply it"
        ));
    }
    let configured_speech_options = configured_speech_options.borrow().clone();
    screen_reader
        .commit_lua_reload(candidate, &configured_speech_options)
        .context("commit replacement Lua configuration")?;
    Ok(config_file)
}

pub fn setup_repl(lua: &Lua) -> Result<()> {
    let access = ReaderAccess::install(lua, false);
    install_api_static(lua, access.clone())?;
    install_config_module_searcher(lua, access.clone())?;
    meta::setup_static(lua, access)?;
    inspect::install(lua)?;
    Ok(())
}

fn effective_config_dir(init_lua_file: &Path) -> Result<Option<PathBuf>> {
    if init_lua_file.as_os_str().is_empty() {
        return Ok(None);
    }
    let parent = init_lua_file.parent().unwrap_or_else(|| Path::new(""));
    std::path::absolute(parent)
        .map(Some)
        .map_err(Error::external)
}

/// Add a config-rooted loader after Lua's preload loader and before its
/// ordinary filesystem loaders. `require("a.b")` therefore checks
/// `<config_dir>/a/b.lua` and `<config_dir>/a/b/init.lua` without changing the
/// process working directory or interpolating the config path into
/// `package.path`.
fn install_config_module_searcher(lua: &Lua, access: ReaderAccess) -> Result<()> {
    let searcher = lua.create_function(move |lua, module_name: String| {
        let config_dir = access.with(|sr| Ok(sr.config_dir().map(Path::to_path_buf)))?;
        let Some(config_dir) = config_dir else {
            return config_searcher_miss(lua, "no Lector configuration directory");
        };
        let Some(relative) = config_module_relative_path(&module_name) else {
            return config_searcher_miss(lua, "invalid Lector config module name");
        };

        let mut module_file = relative.clone();
        module_file.set_extension("lua");
        let candidates = [
            config_dir.join(module_file),
            config_dir.join(relative).join("init.lua"),
        ];
        for candidate in &candidates {
            if candidate.is_file() {
                return load_file(lua, candidate).map(Value::Function);
            }
        }
        let detail = candidates
            .iter()
            .map(|candidate| format!("no file '{}'", candidate.display()))
            .collect::<Vec<_>>()
            .join("\n\t");
        config_searcher_miss(lua, &detail)
    })?;

    let package: Table = lua.globals().get("package")?;
    let searchers = match package.get::<Value>("searchers")? {
        Value::Table(searchers) => searchers,
        _ => package.get::<Table>("loaders")?,
    };
    for index in (2..=searchers.raw_len()).rev() {
        let existing: Value = searchers.raw_get(index)?;
        searchers.raw_set(index + 1, existing)?;
    }
    searchers.raw_set(2, searcher)
}

fn config_module_relative_path(module_name: &str) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for segment in module_name.split('.') {
        if segment.is_empty()
            || segment.contains('\0')
            || segment
                .chars()
                .any(|character| matches!(character, '/' | '\\'))
        {
            return None;
        }
        relative.push(segment);
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

fn config_searcher_miss(lua: &Lua, detail: &str) -> Result<Value> {
    Ok(Value::String(lua.create_string(format!("\n\t{detail}"))?))
}

fn load_file(lua: &Lua, path: &PathBuf) -> Result<Function> {
    let path_string = path
        .to_str()
        .ok_or_else(|| anyhow!("convert path to string"))
        .to_lua_result()?
        .to_string();
    let mut f = File::open(path)
        .map_err(anyhow::Error::from)
        .context(format!("open {}", path_string))
        .to_lua_result()?;
    let mut s = String::new();
    f.read_to_string(&mut s)
        .map_err(anyhow::Error::from)
        .context(format!("read {}", path_string))
        .to_lua_result()?;

    lua.load(&s).set_name(&path_string).into_function()
}

fn install_api_static(lua: &Lua, access: ReaderAccess) -> Result<()> {
    let tbl_lector = lua.create_table()?;
    let tbl_api = lua.create_table()?;
    let speak_fn = lua.create_function({
        let access = access.clone();
        move |_, (text, interrupt): (String, bool)| {
            access.with_mut(|sr| {
                if sr.lua_configuration_reload_staging() {
                    return Err(Error::external(anyhow!(
                        "lector.api.speak is unavailable while reloading configuration; use lector.hooks.on_reload"
                    )));
                }
                sr.speak(&text, interrupt)
                    .map(|id| id.map(|id| id.as_str().to_owned()))
                    .to_lua_result()
            })
        }
    })?;
    let set_speech_fn = lua.create_function(move |_, value: Value| {
        let spec = meta::speech_server_spec_from_lua(value).map_err(Error::external)?;
        access.with_mut(|sr| {
            if sr.lua_configuration_reload_staging() {
                return Err(Error::external(anyhow!(
                    "lector.api.set_speech is unavailable while reloading configuration; use lector.hooks.on_reload"
                )));
            }
            sr.request_speech_reconfiguration(spec);
            Ok(())
        })
    })?;
    tbl_api.set("speak", speak_fn)?;
    tbl_api.set("set_speech", set_speech_fn)?;
    tbl_lector.set("api", tbl_api)?;
    lua.globals().set("lector", tbl_lector)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{reload_configuration, setup, setup_repl};
    use crate::{
        keymap::{Binding, InputMode},
        screen_reader::ScreenReader,
        speech::{
            self, CapabilityStatus, OptionState, SetOptionOutcome, SpeechServerSpec,
            protocol::VoiceInfo, symbols::Level,
        },
        table::{Column, TableModel, TableState},
        view::View,
    };
    use mlua::Lua;
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
        fs,
        rc::Rc,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct RecordingDriver(Rc<RefCell<Vec<String>>>);

    impl speech::Driver for RecordingDriver {
        fn speak(&mut self, text: &str, _interrupt: bool) -> anyhow::Result<()> {
            self.0.borrow_mut().push(text.to_string());
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn get_rate(&self) -> f32 {
            50.0
        }

        fn set_rate(&mut self, _rate: f32) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct SpeechOptionsDriver {
        state: OptionState,
        rates: Rc<RefCell<Vec<f32>>>,
        pitches: Rc<RefCell<Vec<f32>>>,
        volumes: Rc<RefCell<Vec<f32>>>,
        voices: Rc<RefCell<Vec<String>>>,
    }

    impl speech::Driver for SpeechOptionsDriver {
        fn speak(&mut self, _text: &str, _interrupt: bool) -> anyhow::Result<()> {
            Ok(())
        }

        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn get_rate(&self) -> f32 {
            self.state.rate.unwrap_or(50.0)
        }

        fn set_rate(&mut self, rate: f32) -> anyhow::Result<()> {
            self.rates.borrow_mut().push(rate);
            Ok(())
        }

        fn option_state(&self) -> OptionState {
            self.state.clone()
        }

        fn set_rate_option(&mut self, rate: f32) -> anyhow::Result<SetOptionOutcome> {
            if self.state.rate_status == CapabilityStatus::Unsupported {
                return Ok(SetOptionOutcome::Unsupported);
            }
            self.rates.borrow_mut().push(rate);
            Ok(SetOptionOutcome::Accepted)
        }

        fn set_pitch_option(&mut self, pitch: f32) -> anyhow::Result<SetOptionOutcome> {
            if self.state.pitch_status == CapabilityStatus::Unsupported {
                return Ok(SetOptionOutcome::Unsupported);
            }
            self.pitches.borrow_mut().push(pitch);
            Ok(SetOptionOutcome::Accepted)
        }

        fn set_volume_option(&mut self, volume: f32) -> anyhow::Result<SetOptionOutcome> {
            if self.state.volume_status == CapabilityStatus::Unsupported {
                return Ok(SetOptionOutcome::Unsupported);
            }
            self.volumes.borrow_mut().push(volume);
            Ok(SetOptionOutcome::Accepted)
        }

        fn set_voice_option(&mut self, voice_id: &str) -> anyhow::Result<SetOptionOutcome> {
            if self.state.voice_selection_status == CapabilityStatus::Unsupported {
                return Ok(SetOptionOutcome::Unsupported);
            }
            self.voices.borrow_mut().push(voice_id.to_owned());
            Ok(SetOptionOutcome::Accepted)
        }
    }

    pub(super) fn screen_reader() -> ScreenReader {
        let output = Rc::new(RefCell::new(Vec::new()));
        let speech = speech::Speech::new(Box::new(RecordingDriver(output)));
        ScreenReader::new(speech)
    }

    fn temporary_lua_file(name: &str, source: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("lector-{name}-{unique}.lua"));
        fs::write(&path, source).unwrap();
        path
    }

    fn voice(id: &str, name: &str) -> VoiceInfo {
        VoiceInfo {
            id: id.to_owned(),
            name: name.to_owned(),
            language: "en-US".to_owned(),
            gender: Some("neutral".to_owned()),
            extensions: BTreeMap::new(),
        }
    }

    #[test]
    fn startup_speech_configuration_preserves_exact_arguments() {
        let mut screen_reader = screen_reader();
        let path = temporary_lua_file(
            "speech-config",
            r#"
                assert(lector.o.speech.server == "native")
                lector.o.speech.server = {
                    program = "/path with spaces/speech-server",
                    args = {"one argument", "'literal quotes'", "$(not a shell)"},
                }
                local configured = lector.o.speech.server
                assert(configured.program == "/path with spaces/speech-server")
                assert(#configured.args == 3)
                assert(configured.args[1] == "one argument")
                assert(configured.args[2] == "'literal quotes'")
                assert(configured.args[3] == "$(not a shell)")
            "#,
        );

        setup(path.clone(), true, &mut screen_reader, |sr| {
            assert_eq!(
                sr.speech_server_spec(),
                &SpeechServerSpec::Process {
                    program: "/path with spaces/speech-server".to_string(),
                    args: vec![
                        "one argument".to_string(),
                        "'literal quotes'".to_string(),
                        "$(not a shell)".to_string(),
                    ],
                }
            );
            assert_eq!(sr.take_speech_reconfiguration(), None);
            Ok(())
        })
        .unwrap();

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn disabled_configuration_keeps_startup_defaults() {
        let mut screen_reader = screen_reader();
        let path = temporary_lua_file(
            "disabled-config",
            r#"lector.o.speech.server = { program = "/must-not-run" }"#,
        );

        setup(path.clone(), false, &mut screen_reader, |sr| {
            assert_eq!(sr.speech_server_spec(), &SpeechServerSpec::Native);
            assert!(!sr.has_on_startup_hook());
            Ok(())
        })
        .unwrap();

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn spoken_time_format_is_validated_when_configuration_is_loaded() {
        let mut screen_reader = screen_reader();
        let path = temporary_lua_file(
            "time-format",
            r#"
                assert(lector.o.time_format == "%-I:%M %p")
                lector.o.time_format = "%H:%M"
                assert(lector.o.time_format == "%H:%M")
            "#,
        );
        setup(path.clone(), true, &mut screen_reader, |_| Ok(())).unwrap();
        assert_eq!(screen_reader.time_format().as_str(), "%H:%M");

        fs::write(&path, r#"lector.o.time_format = "%""#).unwrap();
        let error = reload_configuration(&mut screen_reader).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("set option: time_format"), "{message}");
        assert!(message.contains("invalid Jiff strftime"), "{message}");
        assert_eq!(
            screen_reader.time_format().as_str(),
            "%H:%M",
            "failed reload must preserve the previous valid format"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejected_spoken_time_formats_do_not_change_the_startup_default() {
        for (name, format, expected) in [
            ("empty-time-format", "", "must not be empty"),
            ("control-time-format", "%H%n%M", "control characters"),
        ] {
            let mut screen_reader = screen_reader();
            let path = temporary_lua_file(name, &format!("lector.o.time_format = {:?}", format));
            let error = setup(path.clone(), true, &mut screen_reader, |_| Ok(())).unwrap_err();
            let message = error.to_string();
            assert!(message.contains("set option: time_format"), "{message}");
            assert!(message.contains(expected), "{message}");
            assert_eq!(screen_reader.time_format().as_str(), "%-I:%M %p");
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn failed_initial_configuration_rolls_back_a_valid_spoken_time_assignment() {
        let mut screen_reader = screen_reader();
        let path = temporary_lua_file(
            "time-format-startup-rollback",
            r#"
                lector.o.time_format = "%H:%M"
                error("reject this configuration generation")
            "#,
        );
        let error = setup(path.clone(), true, &mut screen_reader, |_| Ok(())).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("reject this configuration generation")
        );
        assert_eq!(screen_reader.time_format().as_str(), "%-I:%M %p");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn config_directory_is_exposed_and_supplies_relative_modules() {
        let directory = tempfile::tempdir().unwrap();
        let config_dir = std::path::absolute(directory.path()).unwrap();
        let init = config_dir.join("init.lua");
        fs::write(config_dir.join("pager.lua"), "return { enabled = true }").unwrap();
        fs::create_dir_all(config_dir.join("tools/pager")).unwrap();
        fs::write(
            config_dir.join("tools/pager/init.lua"),
            "return { nested = true }",
        )
        .unwrap();
        fs::write(
            &init,
            format!(
                r#"
                    assert(lector.config_dir == {:?})
                    local pager = require("pager")
                    assert(require("pager") == pager)
                    local nested = require("tools.pager")
                    local writable = pcall(function()
                        lector.config_dir = "different"
                    end)
                    assert(writable == false)
                    lector.o.help_mode = pager.enabled and nested.nested
                "#,
                config_dir.to_string_lossy().as_ref(),
            ),
        )
        .unwrap();

        let mut screen_reader = screen_reader();
        setup(init, true, &mut screen_reader, |sr| {
            assert_eq!(sr.config_dir(), Some(config_dir.as_path()));
            assert!(sr.help_mode());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn reload_rebuilds_bindings_and_required_modules_in_a_fresh_vm() {
        let directory = tempfile::tempdir().unwrap();
        let init = directory.path().join("init.lua");
        let module = directory.path().join("binding.lua");
        fs::write(
            &init,
            r#"
                local binding = require("binding")
                lector.bindings["M-v"] = {
                    binding.help,
                    function() lector.o.help_mode = binding.help == "first" end,
                }
            "#,
        )
        .unwrap();
        fs::write(&module, "return { help = 'first' }").unwrap();

        let mut screen_reader = screen_reader();
        setup(init.clone(), true, &mut screen_reader, |_| Ok(())).unwrap();
        assert_eq!(
            screen_reader
                .key_bindings()
                .binding_for_mode(InputMode::Normal, "M-v")
                .unwrap()
                .help_text(),
            "first"
        );

        fs::write(&module, "return { help = 'second' }").unwrap();
        fs::write(
            &init,
            r#"
                local binding = require("binding")
                lector.bindings["M-b"] = {
                    binding.help,
                    function() lector.o.help_mode = true end,
                }
            "#,
        )
        .unwrap();

        reload_configuration(&mut screen_reader).unwrap();
        assert!(
            screen_reader
                .key_bindings()
                .binding_for_mode(InputMode::Normal, "M-v")
                .is_none()
        );
        let binding = screen_reader
            .key_bindings()
            .binding_for_mode(InputMode::Normal, "M-b")
            .unwrap();
        assert_eq!(binding.help_text(), "second");
        let Binding::Lua(binding) = binding else {
            panic!("expected replacement Lua binding");
        };
        let invocation = binding.start().unwrap();
        super::enter(&invocation.lua, &mut screen_reader, || {
            invocation.thread.resume::<()>(())
        })
        .unwrap();
        assert!(screen_reader.help_mode());
    }

    #[test]
    fn failed_reload_preserves_the_complete_previous_generation() {
        let directory = tempfile::tempdir().unwrap();
        let init = directory.path().join("init.lua");
        fs::write(
            &init,
            r#"
                lector.bindings["M-v"] = {"old binding", function() end}
                lector.hooks.on_reload = function() end
            "#,
        )
        .unwrap();

        let mut screen_reader = screen_reader();
        setup(init.clone(), true, &mut screen_reader, |_| Ok(())).unwrap();
        fs::write(
            &init,
            r#"
                lector.o.auto_read = false
                lector.bindings["M-v"] = {"partial replacement", function() end}
                lector.hooks.on_reload = nil
                error("candidate rejected")
            "#,
        )
        .unwrap();

        let error = reload_configuration(&mut screen_reader).unwrap_err();
        assert!(format!("{error:#}").contains("candidate rejected"));
        assert!(screen_reader.auto_read_enabled());
        assert_eq!(
            screen_reader
                .key_bindings()
                .binding_for_mode(InputMode::Normal, "M-v")
                .unwrap()
                .help_text(),
            "old binding"
        );
        screen_reader.hook_on_reload("unchanged").unwrap();
    }

    #[test]
    fn reload_rejects_a_changed_startup_only_speech_server() {
        let directory = tempfile::tempdir().unwrap();
        let init = directory.path().join("init.lua");
        fs::write(
            &init,
            r#"lector.bindings["M-v"] = {"old binding", function() end}"#,
        )
        .unwrap();

        let mut screen_reader = screen_reader();
        setup(init.clone(), true, &mut screen_reader, |_| Ok(())).unwrap();
        fs::write(
            &init,
            r#"
                lector.bindings["M-v"] = {"replacement", function() end}
                lector.o.speech.server = {program = "/different"}
            "#,
        )
        .unwrap();

        let error = reload_configuration(&mut screen_reader).unwrap_err();
        assert!(format!("{error:#}").contains("startup-only"));
        assert_eq!(
            screen_reader
                .key_bindings()
                .binding_for_mode(InputMode::Normal, "M-v")
                .unwrap()
                .help_text(),
            "old binding"
        );
    }

    #[test]
    fn reload_stages_speech_options_before_applying_them_to_the_live_host() {
        let rates = Rc::new(RefCell::new(Vec::new()));
        let driver = SpeechOptionsDriver {
            state: OptionState {
                rate: Some(50.0),
                rate_status: CapabilityStatus::Supported,
                ..OptionState::default()
            },
            rates: Rc::clone(&rates),
            pitches: Rc::new(RefCell::new(Vec::new())),
            volumes: Rc::new(RefCell::new(Vec::new())),
            voices: Rc::new(RefCell::new(Vec::new())),
        };
        let mut screen_reader = ScreenReader::new(speech::Speech::new(Box::new(driver)));
        let path = temporary_lua_file("reload-speech-option", "");
        setup(path.clone(), true, &mut screen_reader, |_| Ok(())).unwrap();

        fs::write(
            &path,
            r#"
                lector.o.speech.rate = 75
                error("do not commit")
            "#,
        )
        .unwrap();
        assert!(reload_configuration(&mut screen_reader).is_err());
        assert!(rates.borrow().is_empty());

        fs::write(&path, "lector.o.speech.rate = 65").unwrap();
        reload_configuration(&mut screen_reader).unwrap();
        assert_eq!(rates.borrow().as_slice(), [65.0]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn repl_requires_explicit_nonblocking_speech_reconfiguration() {
        let mut screen_reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut screen_reader, || {
            lua.load(
                r#"
                local assigned, message = pcall(function()
                    lector.o.speech.server = {program = "/ignored"}
                end)
                assert(assigned == false)
                assert(string.find(tostring(message), "startup%-only") ~= nil)
                assert(lector.o.speech.server == "native")

                lector.api.set_speech({program = "/first", args = {"first arg"}})
                lector.api.set_speech({program = "/second", args = {"second arg"}})
                -- A request is transactional: the getter reports the active
                -- server until the core commits a successful replacement.
                assert(lector.o.speech.server == "native")
            "#,
            )
            .exec()
        })
        .unwrap();

        let requested = screen_reader.take_speech_reconfiguration().unwrap();
        assert_eq!(
            requested,
            SpeechServerSpec::Process {
                program: "/second".to_string(),
                args: vec!["second arg".to_string()],
            }
        );
        screen_reader.commit_speech_reconfiguration(requested);
        super::enter(&lua, &mut screen_reader, || {
            lua.load(
                r#"
                local active = lector.o.speech.server
                assert(active.program == "/second")
                assert(#active.args == 1 and active.args[1] == "second arg")
            "#,
            )
            .exec()
        })
        .unwrap();
    }

    #[test]
    fn speech_namespace_exposes_negotiated_settings_current_voice_and_voice_list() {
        let rates = Rc::new(RefCell::new(Vec::new()));
        let pitches = Rc::new(RefCell::new(Vec::new()));
        let volumes = Rc::new(RefCell::new(Vec::new()));
        let selected = Rc::new(RefCell::new(Vec::new()));
        let current = voice("voice-a", "Voice A");
        let driver = SpeechOptionsDriver {
            state: OptionState {
                sound_cues: true,
                rate: Some(65.0),
                rate_status: CapabilityStatus::Supported,
                pitch: Some(0.75),
                pitch_status: CapabilityStatus::Supported,
                volume: Some(0.5),
                volume_status: CapabilityStatus::Supported,
                voice: Some(current.clone()),
                voice_status: CapabilityStatus::Supported,
                voice_selection_status: CapabilityStatus::Supported,
                voice_list_pending: false,
                voices: Some(vec![current, voice("voice-b", "Voice B")].into()),
            },
            rates: Rc::clone(&rates),
            pitches: Rc::clone(&pitches),
            volumes: Rc::clone(&volumes),
            voices: Rc::clone(&selected),
        };
        let speech = speech::Speech::new(Box::new(driver));
        let mut screen_reader = ScreenReader::new(speech);
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut screen_reader, || {
            lua.load(
                r#"
                assert(lector.o.tones == true)
                lector.o.tones = false
                assert(lector.o.tones == false)
                lector.o.tones = true
                assert(lector.o.tones == true)
                assert(lector.o.speech.rate == 65)
                assert(lector.o.speech.pitch == 0.75)
                assert(lector.o.speech.volume == 0.5)
                assert(lector.o.speech.voice == "voice-a")
                local voices = lector.o.speech.voices
                assert(#voices == 2)
                assert(voices[1].id == "voice-a")
                assert(voices[1].name == "Voice A")
                assert(voices[1].language == "en-US")
                assert(voices[1].gender == "neutral")
                assert(voices[2].id == "voice-b")
                lector.o.speech.rate = 70
                lector.o.speech.pitch = 0.8
                lector.o.speech.volume = 0.6
                lector.o.speech.voice = "voice-b"
                local ok, message = pcall(function()
                    lector.o.speech.voice = "missing-voice"
                end)
                assert(ok == false)
                assert(string.find(tostring(message), "voice ID is not available", 1, true))
                for _, invalid_rate in ipairs({-0.01, 100.01}) do
                    local rate_ok, rate_error = pcall(function()
                        lector.o.speech.rate = invalid_rate
                    end)
                    assert(rate_ok == false)
                    assert(string.find(tostring(rate_error), "between 0 and 100", 1, true))
                end
            "#,
            )
            .exec()
        })
        .unwrap();

        assert_eq!(rates.borrow().as_slice(), [70.0]);
        assert_eq!(pitches.borrow().as_slice(), [0.8]);
        assert_eq!(volumes.borrow().as_slice(), [0.6]);
        assert_eq!(selected.borrow().as_slice(), ["voice-b"]);
    }

    #[test]
    fn speech_namespace_configures_paragraph_pause_in_integer_milliseconds() {
        let mut screen_reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut screen_reader, || {
            lua.load(
                r#"
                assert(lector.o.speech.paragraph_pause_ms == 100)
                lector.o.speech.paragraph_pause_ms = 0
                assert(lector.o.speech.paragraph_pause_ms == 0)
                lector.o.speech.paragraph_pause_ms = 37
                assert(lector.o.speech.paragraph_pause_ms == 37)

                for _, invalid in ipairs({-1, 1.5, "100"}) do
                    local ok, message = pcall(function()
                        lector.o.speech.paragraph_pause_ms = invalid
                    end)
                    assert(ok == false)
                    assert(string.find(tostring(message), "non-negative integer", 1, true))
                    assert(lector.o.speech.paragraph_pause_ms == 37)
                end
            "#,
            )
            .exec()
        })
        .unwrap();

        assert_eq!(screen_reader.speech().paragraph_pause_ms(), 37);
    }

    #[test]
    fn legacy_escape_timeout_is_bounded_and_round_trips() {
        let mut screen_reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut screen_reader, || {
            lua.load(
                r#"
                assert(lector.o.legacy_escape_timeout_ms == 30)
                lector.o.legacy_escape_timeout_ms = 0
                assert(lector.o.legacy_escape_timeout_ms == 0)
                lector.o.legacy_escape_timeout_ms = 1000
                assert(lector.o.legacy_escape_timeout_ms == 1000)
                assert(pcall(function() lector.o.legacy_escape_timeout_ms = -1 end) == false)
                assert(pcall(function() lector.o.legacy_escape_timeout_ms = 1001 end) == false)
                assert(pcall(function() lector.o.legacy_escape_timeout_ms = 1.5 end) == false)
            "#,
            )
            .exec()
        })
        .unwrap();
        assert_eq!(screen_reader.legacy_escape_timeout_ms(), 1000);
    }

    #[test]
    fn invalid_config_option_stops_the_chunk_without_rolling_back_prior_assignments() {
        let driver = SpeechOptionsDriver {
            state: OptionState {
                rate_status: CapabilityStatus::Unsupported,
                voice_status: CapabilityStatus::Unsupported,
                voice_selection_status: CapabilityStatus::Unsupported,
                ..OptionState::default()
            },
            rates: Rc::new(RefCell::new(Vec::new())),
            pitches: Rc::new(RefCell::new(Vec::new())),
            volumes: Rc::new(RefCell::new(Vec::new())),
            voices: Rc::new(RefCell::new(Vec::new())),
        };
        let speech = speech::Speech::new(Box::new(driver));
        let mut screen_reader = ScreenReader::new(speech);
        let path = temporary_lua_file(
            "invalid-option",
            r#"
                lector.o.auto_read = false
                lector.o.speech.voice = "unavailable"
                lector.o.help_mode = true
            "#,
        );
        let after_called = Cell::new(false);

        let error = setup(path.clone(), true, &mut screen_reader, |_| {
            after_called.set(true);
            Ok(())
        })
        .expect_err("invalid option must fail configuration");

        assert!(error.to_string().contains("speech.voice is unavailable"));
        assert!(!screen_reader.auto_read_enabled());
        assert!(!screen_reader.help_mode());
        assert!(!after_called.get());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn unsupported_speech_options_are_nil_and_assignments_raise_errors() {
        let driver = SpeechOptionsDriver {
            state: OptionState {
                rate_status: CapabilityStatus::Unsupported,
                pitch_status: CapabilityStatus::Unsupported,
                volume_status: CapabilityStatus::Unsupported,
                voice_status: CapabilityStatus::Unsupported,
                voice_selection_status: CapabilityStatus::Unsupported,
                ..OptionState::default()
            },
            rates: Rc::new(RefCell::new(Vec::new())),
            pitches: Rc::new(RefCell::new(Vec::new())),
            volumes: Rc::new(RefCell::new(Vec::new())),
            voices: Rc::new(RefCell::new(Vec::new())),
        };
        let speech = speech::Speech::new(Box::new(driver));
        let mut screen_reader = ScreenReader::new(speech);
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut screen_reader, || {
            lua.load(
                r#"
                assert(lector.o.speech.rate == nil)
                assert(lector.o.speech.pitch == nil)
                assert(lector.o.speech.volume == nil)
                assert(lector.o.speech.voice == nil)
                assert(lector.o.speech.voices == nil)
                local rate_ok, rate_error = pcall(function()
                    lector.o.speech.rate = 50
                end)
                assert(rate_ok == false)
                assert(string.find(tostring(rate_error), "speech.rate is unavailable", 1, true))
                local pitch_ok, pitch_error = pcall(function()
                    lector.o.speech.pitch = 1.0
                end)
                assert(pitch_ok == false)
                assert(string.find(tostring(pitch_error), "speech.pitch is unavailable", 1, true))
                local volume_ok, volume_error = pcall(function()
                    lector.o.speech.volume = 1.0
                end)
                assert(volume_ok == false)
                assert(string.find(tostring(volume_error), "speech.volume is unavailable", 1, true))
                local voice_ok, voice_error = pcall(function()
                    lector.o.speech.voice = "unavailable"
                end)
                assert(voice_ok == false)
                assert(string.find(tostring(voice_error), "speech.voice is unavailable", 1, true))
            "#,
            )
            .exec()
        })
        .unwrap();
    }

    #[test]
    fn lua_speak_returns_opaque_string_ids_and_nil_for_suppressed_text() {
        let mut screen_reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut screen_reader, || {
            lua.load(
                r#"
                local first = lector.api.speak("first", false)
                local second = lector.api.speak("second", false)
                assert(type(first) == "string")
                assert(type(second) == "string")
                assert(first ~= second)
                assert(lector.api.speak("", false) == nil)
            "#,
            )
            .exec()
        })
        .unwrap();
    }

    #[test]
    fn speech_server_specs_are_strictly_validated_before_queueing() {
        let mut screen_reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut screen_reader, || {
            lua.load(
                r#"
                local invalid = {
                    "not-native",
                    {},
                    {program = ""},
                    {program = 42},
                    {program = "/server", unknown = true},
                    {program = "/server", args = "--not-an-array"},
                    {program = "/server", args = {[2] = "gap"}},
                    {program = "/server", args = {"valid", 42}},
                    {program = "/server", args = {named = "value"}},
                    {program = "bad\0program"},
                    {program = "/server", args = {"bad\0arg"}},
                }
                for _, spec in ipairs(invalid) do
                    assert(pcall(lector.api.set_speech, spec) == false)
                end
            "#,
            )
            .exec()
        })
        .unwrap();

        assert_eq!(screen_reader.take_speech_reconfiguration(), None);
    }

    #[test]
    fn configuration_and_hooks_round_trip_through_the_lua_api() {
        let output = Rc::new(RefCell::new(Vec::new()));
        let speech = speech::Speech::new(Box::new(RecordingDriver(Rc::clone(&output))));
        let mut screen_reader = ScreenReader::new(speech);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("lector-lua-{unique}.lua"));
        fs::write(
            &path,
            r#"
                assert(lector.o.suppress_key_echo == false)
                assert(lector.o.report_indentation == true)
                lector.o.tones = true
                assert(lector.o.tones == false)
                lector.o.tones = false
                assert(lector.o.tones == false)
                assert(not pcall(function() lector.o.tones = 'off' end))
                assert(lector.o.tmux_bells == "audible")
                assert(lector.o.clipboard.default_register == '"')
                assert(lector.o.clipboard.system_provider == "native")
                lector.o.auto_read = false
                lector.o.suppress_key_echo = true
                lector.o.report_indentation = false
                lector.o.legacy_escape_timeout_ms = 12
                lector.o.tmux_bells = "spoken"
                lector.o.clipboard.default_register = "+"
                lector.o.clipboard.system_provider = "osc52"
                lector.o.symbol_level = "all"
                lector.symbols = { ["?"] = {"query", "all", "never", false} }
                lector.bindings["M-z"] = "lector.cancel_speaking"
                lector.bindings["M-v"] = {
                    "custom binding",
                    function() lector.o.review_follows_screen_cursor = false end,
                }
                lector.hooks.on_startup = function(_) lector.o.help_mode = true end
                lector.hooks.on_shutdown = function(_) lector.o.auto_read = true end
                lector.hooks.on_screen_update = function(_) lector.o.auto_read = false end
                lector.hooks.on_live_read = function(text, _) return text .. " hooked" end
                lector.hooks.on_review_cursor_move = function(_) lector.o.highlight_tracking = true end
                lector.hooks.on_mode_change = function(_, _) lector.o.stop_speech_on_focus_loss = false end
                lector.hooks.on_table_mode_enter = function(_) lector.o.help_mode = true end
                lector.hooks.on_table_mode_exit = function() lector.o.help_mode = false end
                lector.hooks.on_clipboard_change = function(_, _) lector.o.auto_read = true end
                lector.hooks.on_speech_start = function(_, _) lector.o.help_mode = false end
                lector.hooks.on_speech_end = function(_, _) lector.o.auto_read = false end
                lector.hooks.on_key_unhandled = function(key, mode)
                    return key == "q" and mode == "table"
                end
                lector.clipboard.internal.text = "older"
                lector.clipboard.internal.text = "newer"
                assert(lector.clipboard.internal.text == "newer")
                local entries = lector.clipboard.internal.entries
                assert(#entries == 2 and entries[1] == "newer" and entries[2] == "older")
                assert(lector.clipboard.internal.index == 1)
                lector.clipboard.internal.index = 2
                assert(lector.clipboard.internal.text == "older")
                lector.clipboard.system.text = "remote"
                local readable = pcall(function() return lector.clipboard.system.text end)
                assert(readable == false)
                lector.clipboard.system.text = nil
                lector.o.auto_read = false
            "#,
        )
        .unwrap();

        setup(path.clone(), true, &mut screen_reader, |sr| {
            assert!(sr.has_on_startup_hook());
            assert!(
                !sr.help_mode(),
                "on_startup must wait for the application's ready boundary"
            );
            sr.hook_on_startup(path.to_str().unwrap())?;
            assert!(sr.help_mode());
            assert!(!sr.auto_read_enabled());
            assert!(sr.suppress_key_echo());
            assert!(!sr.indentation_reporting_enabled());
            assert_eq!(sr.legacy_escape_timeout_ms(), 12);
            assert_eq!(sr.tmux_bell_mode().to_string(), "spoken");
            assert_eq!(sr.clipboard_default_register().to_string(), "+");
            assert_eq!(sr.system_clipboard_provider().to_string(), "osc52");
            assert_eq!(sr.clipboard_text(), Some("older"));
            assert_eq!(
                sr.take_terminal_clipboard_writes(),
                [
                    b"\x1b]52;c;cmVtb3Rl\x1b\\".to_vec(),
                    b"\x1b]52;c;\x1b\\".to_vec(),
                ]
            );
            assert!(sr.speech().symbol_level() == Level::All);
            assert!(matches!(
                sr.key_bindings().binding_for_mode(InputMode::Normal, "M-z"),
                Some(Binding::Builtin(crate::commands::Action::CancelSpeaking))
            ));

            let binding = sr
                .key_bindings()
                .binding_for_mode(InputMode::Normal, "M-v")
                .unwrap();
            let Binding::Lua(binding) = binding else {
                panic!("expected Lua binding");
            };
            let invocation = binding.start()?;
            super::enter(&invocation.lua, sr, || invocation.thread.resume::<()>(()))?;
            assert!(!sr.review_follows_screen_cursor());

            sr.speak("?", false)?;
            assert!(!sr.help_mode());
            assert!(!sr.auto_read_enabled());
            assert_eq!(
                sr.hook_on_live_read("value", 2, false)?,
                Some("value hooked".to_string())
            );
            assert!(sr.hook_on_key_unhandled(Some("q"), InputMode::Table)?);
            assert!(!sr.hook_on_key_unhandled(Some("x"), InputMode::Normal)?);

            sr.hook_on_review_cursor_move((0, 0), (0, 1))?;
            assert!(sr.highlight_tracking_enabled());
            sr.hook_on_mode_change(InputMode::Normal, InputMode::Table)?;
            assert!(!sr.stop_speech_on_focus_loss());

            let table_state = TableState::new(
                TableModel::new(
                    0,
                    1,
                    vec![Column::new(0, 1), Column::new(2, 3)],
                    Some(0),
                    None,
                ),
                0,
            );
            sr.hook_on_table_mode_enter(&table_state)?;
            assert!(sr.help_mode());
            sr.hook_on_table_mode_exit()?;
            assert!(!sr.help_mode());

            sr.push_clipboard("entry".to_string())?;
            assert!(sr.auto_read_enabled());
            let mut view = View::new(2, 8);
            view.process_changes(b"changed");
            sr.hook_on_screen_update(&view, false)?;
            assert!(!sr.auto_read_enabled());
            Ok(())
        })
        .unwrap();

        assert!(screen_reader.auto_read_enabled());
        assert_eq!(output.borrow().as_slice(), [" query "]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scoped_aliases_follow_reader_moves_but_not_return_yield_or_drop() {
        let mut reader = screen_reader();
        let lua = super::install_configuration_context(&mut reader).unwrap();
        let alias: mlua::Function = lua
            .load("return function() lector.o.help_mode = not lector.o.help_mode end")
            .eval()
            .unwrap();
        assert!(alias.call::<()>(()).is_err());
        super::enter(&lua, &mut reader, || alias.call::<()>(())).unwrap();
        assert!(reader.help_mode());
        let mut moved = Box::new(reader);
        let thread = lua
            .create_thread(
                lua.load(
                    "lector.o.help_mode = false; coroutine.yield(); lector.o.help_mode = true",
                )
                .into_function()
                .unwrap(),
            )
            .unwrap();
        super::enter(&lua, &mut moved, || thread.resume::<()>(())).unwrap();
        assert!(!moved.help_mode());
        assert!(alias.call::<()>(()).is_err());
        super::enter(&lua, &mut moved, || thread.resume::<()>(())).unwrap();
        assert!(moved.help_mode());
        assert!(alias.call::<()>(()).is_err());
        drop(moved);
        assert!(alias.call::<()>(()).is_err());
    }

    #[test]
    fn retained_generations_and_candidates_cannot_target_another_reader() {
        let directory = tempfile::tempdir().unwrap();
        let init = directory.path().join("init.lua");
        fs::write(&init, "lector.o.help_mode = false").unwrap();
        let mut reader = screen_reader();
        reader.set_config_file(Some(init.clone()));
        let old = super::install_configuration_context(&mut reader).unwrap();
        reader.finish_lua_configuration();
        let alias: mlua::Function = old
            .load("return function() lector.o.help_mode = true end")
            .eval()
            .unwrap();
        fs::write(
            &init,
            "lector.o.help_mode = true; error('reject candidate')",
        )
        .unwrap();
        assert!(reload_configuration(&mut reader).is_err());
        assert!(!reader.help_mode());
        super::enter(&old, &mut reader, || alias.call::<()>(())).unwrap();
        assert!(reader.help_mode());
        fs::write(&init, "lector.o.help_mode = false").unwrap();
        reload_configuration(&mut reader).unwrap();
        assert!(super::enter(&old, &mut reader, || alias.call::<()>(())).is_err());
        assert!(alias.call::<()>(()).is_err());
        assert!(!reader.help_mode());
        let (mut candidate, _) = reader.lua_reload_candidate();
        let candidate_lua = super::install_configuration_context(&mut candidate).unwrap();
        super::enter(&candidate_lua, &mut candidate, || {
            candidate_lua.load("lector.o.help_mode = true").exec()
        })
        .unwrap();
        assert!(candidate.help_mode());
        assert!(!reader.help_mode());
        assert!(super::enter(&candidate_lua, &mut reader, || Ok(())).is_err());
        drop(candidate);
        assert!(
            candidate_lua
                .load("return lector.o.help_mode")
                .eval::<bool>()
                .is_err()
        );
    }

    #[test]
    fn nested_hook_mutation_and_lua_errors_restore_parent_access() {
        let mut reader = screen_reader();
        let lua = super::install_configuration_context(&mut reader).unwrap();
        super::enter(&lua, &mut reader, || {
            lua.load(
                r#"
            local speak = lector.api.speak
            lector.hooks.on_clipboard_change = function()
                lector.o.help_mode = true
                lector.hooks.on_clipboard_change = nil
                error('nested hook error')
            end
            lector.hooks.on_speech_start = function()
                lector.hooks.on_speech_start = function() lector.o.auto_read = false end
                lector.clipboard.internal.text = 'entry'
                speak('inner', false)
                assert(lector.o.help_mode)
            end
            speak('outer', false)
            assert(lector.o.help_mode)
            assert(not lector.o.auto_read)
            lector.o.help_mode = false
        "#,
            )
            .exec()
        })
        .unwrap();
        assert!(!reader.help_mode());
        assert!(!reader.auto_read_enabled());
        assert!(
            reader
                .take_runtime_error()
                .unwrap()
                .message
                .contains("nested hook error")
        );
        assert!(
            lua.load("return lector.o.help_mode")
                .eval::<bool>()
                .is_err()
        );
    }

    #[test]
    fn nested_rust_panic_restores_scopes_and_future_entry() {
        let mut reader = screen_reader();
        let lua = super::install_configuration_context(&mut reader).unwrap();
        lua.globals()
            .set(
                "fail",
                lua.create_function(|_, ()| -> mlua::Result<()> { panic!("neutral nested panic") })
                    .unwrap(),
            )
            .unwrap();
        super::enter(&lua, &mut reader, || {
            lua.load("lector.hooks.on_speech_start = function() fail() end")
                .exec()
        })
        .unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            super::enter(&lua, &mut reader, || {
                lua.load("lector.api.speak('outer', false)").exec()
            })
        }));
        assert!(result.is_err());
        assert!(
            lua.load("return lector.o.help_mode")
                .eval::<bool>()
                .is_err()
        );
        super::enter(&lua, &mut reader, || lua.load("lector.hooks.on_speech_start = nil; lector.o.help_mode = true; lector.api.speak('recovered', false)").exec()).unwrap();
        assert!(reader.help_mode());
    }

    #[test]
    fn argument_metamethods_can_reenter_mutating_api_aliases() {
        let mut reader = screen_reader();
        let lua = super::install_configuration_context(&mut reader).unwrap();
        super::enter(&lua, &mut reader, || {
            lua.load(
                r#"
            local nested = function() lector.o.help_mode = true; return 'value' end
            lector.bindings['M-v'] = setmetatable({}, { __index = function(_, key)
                lector.o.help_mode = false
                if key == 'help' then return nested() end
                return function() lector.o.auto_read = false end
            end })
            lector.symbols['!'] = {'notice', 'all', 'never', false}
            lector.api.set_speech(setmetatable({}, { __index = function(_, key)
                nested()
                if key == 'program' then return 'neutral-server' end
                return {}
            end }))
            assert(lector.o.help_mode)
        "#,
            )
            .exec()
        })
        .unwrap();
        assert!(reader.help_mode());
    }

    #[test]
    fn recursive_hooks_have_a_bounded_recoverable_entry_limit() {
        let mut reader = screen_reader();
        let lua = super::install_configuration_context(&mut reader).unwrap();
        super::enter(&lua, &mut reader, || lua.load("lector.hooks.on_speech_start = function() lector.api.speak('nested', false) end; lector.api.speak('outer', false)").exec()).unwrap();
        let report = reader.take_runtime_error().unwrap();
        assert!(report.message.contains("nesting limit"));
        super::enter(&lua, &mut reader, || {
            lua.load("assert(lector.hooks.on_speech_start == nil); lector.hooks.on_clipboard_change = function() lector.o.help_mode = true end; lector.clipboard.internal.text = 'ordinary'").exec()
        })
        .unwrap();
        assert!(reader.help_mode());
    }

    #[test]
    fn reader_option_names_defaults_aliases_and_rejected_values_are_stable() {
        let mut reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();
        super::enter(&lua, &mut reader, || lua.load(r#"
            local booleans = {
                {'help_mode', false}, {'auto_read', true},
                {'program_status_announcements', true},
                {'suppress_key_echo', false}, {'report_indentation', true},
                {'review_follows_screen_cursor', true}, {'rev_follows', true},
                {'highlight_tracking', false}, {'stop_speech_on_focus_loss', true},
            }
            local function rejects(name, value, detail)
                local before = lector.o[name]
                local ok, error = pcall(function() lector.o[name] = value end)
                assert(not ok)
                assert(string.find(tostring(error), 'set option: ' .. name .. ': ' .. detail, 1, true), tostring(error))
                assert(lector.o[name] == before)
            end
            for _, option in ipairs(booleans) do
                local name, default = option[1], option[2]
                assert(lector.o[name] == default, name)
                lector.o[name] = not default
                assert(lector.o[name] == not default, name)
                if name == 'review_follows_screen_cursor' then assert(not lector.o.rev_follows) end
                if name == 'rev_follows' then assert(not lector.o.review_follows_screen_cursor) end
                for _, value in ipairs({0, 1, 'false', {}, function() end}) do
                    rejects(name, value, 'value must be a boolean')
                end
                rejects(name, nil, 'value must be a boolean')
                lector.o[name] = default
            end
            local strings = {
                {'symbol_level', 'some', {'none', 'some', 'most', 'all', 'character'}},
                {'tmux_bells', 'audible', {'off', 'spoken', 'audible'}},
                {'clipboard.default_register', '"', {'+', '"'}},
                {'clipboard.system_provider', 'native', {'osc52', 'native'}},
            }
            for _, option in ipairs(strings) do
                local name, default, values = option[1], option[2], option[3]
                assert(lector.o[name] == default, name)
                for _, value in ipairs(values) do
                    lector.o[name] = value
                    assert(lector.o[name] == value)
                end
                for _, value in ipairs({0, false, {}, function() end}) do
                    rejects(name, value, 'value must be a string')
                end
                rejects(name, nil, 'value must be a string')
                local before = lector.o[name]
                local ok, error = pcall(function() lector.o[name] = 'unsupported' end)
                assert(not ok, name)
                -- Enum parser errors historically pass through without the
                -- outer option prefix; wrong types retain the prefix above.
                assert(not string.find(tostring(error), 'set option:', 1, true), tostring(error))
                assert(lector.o[name] == before)
                lector.o[name] = default
            end
            local function fails(action, message)
                local ok, error = pcall(action)
                assert(not ok and string.find(tostring(error), message, 1, true), tostring(error))
            end
            fails(function() return lector.o.missing end, 'get option: missing: unknown option')
            fails(function() lector.o.missing = true end, 'set option: missing: unknown option')
            fails(function() return lector.o.table_header_auto end, 'unknown option')
            fails(function() return lector.o.speech.missing end, 'unknown speech option: missing')
            fails(function() lector.o.speech.voices = {} end, 'lector.o.speech.voices is read-only')
            fails(function() lector.o['speech.voices'] = {} end, 'set option: speech.voices: unknown option')
            fails(function() return lector.o.clipboard.missing end, 'unknown clipboard option: missing')
            fails(function() return lector.o[1] end, 'option name must be a string for indexing')
            fails(function() lector.o[1] = true end, 'option name must be a string for assignment')
        "#).exec()).unwrap();
    }

    #[test]
    fn speech_number_dispatch_preserves_ranges_types_and_driver_calls() {
        let rates = Rc::new(RefCell::new(Vec::new()));
        let pitches = Rc::new(RefCell::new(Vec::new()));
        let volumes = Rc::new(RefCell::new(Vec::new()));
        let driver = SpeechOptionsDriver {
            state: OptionState {
                rate: Some(50.0),
                rate_status: CapabilityStatus::Supported,
                pitch: Some(1.0),
                pitch_status: CapabilityStatus::Supported,
                volume: Some(1.0),
                volume_status: CapabilityStatus::Supported,
                ..OptionState::default()
            },
            rates: rates.clone(),
            pitches: pitches.clone(),
            volumes: volumes.clone(),
            voices: Rc::new(RefCell::new(Vec::new())),
        };
        let mut reader = ScreenReader::new(speech::Speech::new(Box::new(driver)));
        let lua = Lua::new();
        setup_repl(&lua).unwrap();
        super::enter(&lua, &mut reader, || lua.load(r#"
            for _, name in ipairs({'rate', 'pitch', 'volume'}) do
                local function rejects(value, detail)
                    local before = lector.o.speech[name]
                    local ok, error = pcall(function() lector.o.speech[name] = value end)
                    assert(not ok and string.find(tostring(error), 'set option: speech.' .. name, 1, true))
                    assert(string.find(tostring(error), detail, 1, true), tostring(error))
                    assert(lector.o.speech[name] == before)
                end
                for _, value in ipairs({false, '50', {}, function() end}) do
                    rejects(value, 'value must be a number')
                end
                rejects(nil, 'value must be a number')
                local detail = name == 'rate' and 'between 0 and 100 inclusive' or 'must be finite'
                rejects(0/0, detail)
                rejects(math.huge, detail)
                rejects(-math.huge, detail)
                rejects(1e100, detail)
                if name == 'rate' then
                    rejects(-0.1, detail)
                    rejects(100.1, detail)
                    lector.o.speech[name] = 0
                    lector.o.speech[name] = 100
                else
                    -- Pitch and volume are backend-domain finite values,
                    -- not normalized percentages.
                    lector.o.speech[name] = -2
                    lector.o.speech[name] = 2.5
                end
            end
        "#).exec()).unwrap();
        assert_eq!(*rates.borrow(), [0.0, 100.0]);
        assert_eq!(*pitches.borrow(), [-2.0, 2.5]);
        assert_eq!(*volumes.borrow(), [-2.0, 2.5]);
    }

    #[test]
    fn symbols_proxy_stays_synced_with_symbol_map_after_full_table_assignment() {
        let mut reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut reader, || {
            lua.load(
                r##"
                    local proxy = lector.symbols
                    assert(next(lector.symbols) == nil)

                    local initial = {
                        ["!"] = { "bang", "all", "never", false },
                        ["?"] = { "query", "most", "before", true },
                    }
                    lector.symbols = initial

                    assert(lector.symbols == proxy)
                    assert(next(lector.symbols) == nil)
                    assert(lector.symbols["."] == nil)
                    assert(lector.symbols["!"][1] == "bang")
                    assert(lector.symbols["?"][1] == "query")

                    lector.symbols["!"] = { "exclaim", "some", "after", true }
                    assert(lector.symbols["!"][1] == "exclaim")
                    assert(lector.symbols["!"][2] == "some")
                    assert(lector.symbols["!"][3] == "after")
                    assert(lector.symbols["!"][4] == true)
                    assert(initial["!"][1] == "bang")

                    lector.symbols["?"] = nil
                    assert(lector.symbols["?"] == nil)

                    lector.symbols["@"] = { "at", "all", "never", false }
                    assert(lector.symbols["@"][1] == "at")
                    assert(initial["@"] == nil)

                    initial["!"] = { "mutated", "none", "never", false }
                    initial["#"] = { "hash", "all", "never", false }
                    assert(lector.symbols["!"][1] == "exclaim")
                    assert(lector.symbols["#"] == nil)
                "##,
            )
            .exec()
        })
        .unwrap();

        let bang = reader
            .speech()
            .symbol("!")
            .expect("updated symbol should exist in SymbolMap");
        assert_eq!(bang.replacement, "exclaim");
        assert!(bang.level == Level::Some);
        assert_eq!(bang.include_original.to_string(), "after");
        assert!(bang.repeat);
        assert!(reader.speech().symbol("?").is_none());
        assert_eq!(reader.speech().symbol("@").unwrap().replacement, "at");
        assert!(reader.speech().symbol("#").is_none());

        super::enter(&lua, &mut reader, || {
            lua.load(
                r##"
                    lector.symbols = {
                        ["#"] = { "pound", "all", "never", false },
                    }
                    assert(next(lector.symbols) == nil)
                    assert(lector.symbols["!"] == nil)
                    assert(lector.symbols["@"] == nil)
                    assert(lector.symbols["#"][1] == "pound")

                    lector.symbols["#"] = nil
                    assert(lector.symbols["#"] == nil)
                "##,
            )
            .exec()
        })
        .unwrap();

        assert!(reader.speech().symbol("!").is_none());
        assert!(reader.speech().symbol("@").is_none());
        assert!(reader.speech().symbol("#").is_none());
    }

    #[test]
    fn symbols_full_table_assignment_rejects_invalid_tables_without_partial_mutation() {
        let mut reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut reader, || {
            lua.load(
                r#"
                    lector.symbols = {
                        ["!"] = { "bang", "all", "never", false },
                    }

                    local invalid_tables = {
                        "not-a-table",
                        123,
                        { [1] = { "one", "all", "never", false } },
                        { ["?"] = "not-a-table" },
                        { ["?"] = { "query", "all", "never" } },
                        {
                            ["@"] = { "at", "all", "never", false },
                            ["?"] = { "query", "invalid-level", "never", false },
                        },
                        {
                            ["@"] = { "at", "all", "never", false },
                            ["?"] = { "query", "all", "invalid-include", false },
                        },
                        {
                            ["@"] = { "at", "all", "never", false },
                            ["?"] = { true, "all", "never", false },
                        },
                        {
                            ["@"] = { "at", "all", "never", false },
                            ["?"] = { nil, "all", "never", false },
                        },
                    }

                    for _, candidate in ipairs(invalid_tables) do
                        assert(not pcall(function() lector.symbols = candidate end))
                        assert(lector.symbols["!"][1] == "bang")
                        assert(lector.symbols["@"] == nil)
                        assert(lector.symbols["?"] == nil)
                    end
                    assert(not pcall(function() lector.symbols = nil end))
                    assert(lector.symbols["!"][1] == "bang")
                "#,
            )
            .exec()
        })
        .unwrap();

        assert_eq!(reader.speech().symbol("!").unwrap().replacement, "bang");
        assert!(reader.speech().symbol("@").is_none());
        assert!(reader.speech().symbol("?").is_none());

        super::enter(&lua, &mut reader, || {
            lua.load(
                r#"
                    lector.symbols["!"] = nil
                    assert(lector.symbols["!"] == nil)
                "#,
            )
            .exec()
        })
        .unwrap();

        assert!(reader.speech().symbol("!").is_none());
    }

    #[test]
    fn symbols_self_assignment_preserves_active_symbols_across_lifecycle() {
        let mut reader = screen_reader();
        let default_count = reader.speech().symbols().count();
        assert!(default_count > 0);
        let lua = super::install_configuration_context(&mut reader).unwrap();

        super::enter(&lua, &mut reader, || {
            lua.load(
                r#"
                    local function count_symbols()
                        local n = 0
                        for _ in pairs(lector.symbols) do
                            n = n + 1
                        end
                        return n
                    end

                    -- Preserve startup defaults on self-assignment.
                    assert(lector.symbols["!"][1] == "bang")
                    local before_count = count_symbols()
                    assert(before_count > 0)
                    lector.symbols = lector.symbols
                    assert(next(lector.symbols) == nil)
                    assert(count_symbols() == before_count)
                    assert(lector.symbols["!"][1] == "bang")
                    assert(lector.symbols["."][1] == "dot")

                    -- Preserve single-key edits and removals across alias self-assignment.
                    lector.symbols["!"] = { "custom_bang", "some", "before", false }
                    lector.symbols["?"] = nil
                    assert(lector.symbols["sym_a"] == nil)
                    lector.symbols["sym_a"] = { "alpha", "all", "never", false }

                    local alias = lector.symbols
                    lector.symbols = alias
                    assert(next(lector.symbols) == nil)
                    assert(count_symbols() == before_count)
                    assert(lector.symbols["!"][1] == "custom_bang")
                    assert(lector.symbols["!"][2] == "some")
                    assert(lector.symbols["!"][3] == "before")
                    assert(lector.symbols["!"][4] == false)
                    assert(lector.symbols["?"] == nil)
                    assert(lector.symbols["sym_a"][1] == "alpha")
                "#,
            )
            .exec()
        })
        .unwrap();

        assert_eq!(reader.speech().symbols().count(), default_count);
        assert_eq!(
            reader.speech().symbol("!").unwrap().replacement,
            "custom_bang"
        );
        assert!(reader.speech().symbol("?").is_none());
        assert_eq!(
            reader.speech().symbol("sym_a").unwrap().replacement,
            "alpha"
        );

        super::enter(&lua, &mut reader, || {
            lua.load(
                r#"
                    -- Proxy __newindex still works after self-assignment.
                    lector.symbols["sym_a"] = nil
                    assert(lector.symbols["sym_a"] == nil)

                    -- Preserve bulk-assigned symbols on self-assignment.
                    lector.symbols = {
                        ["!"] = { "bang", "all", "never", false },
                        ["?"] = { "query", "most", "after", true },
                    }
                    lector.symbols = lector.symbols
                    assert(next(lector.symbols) == nil)
                    assert(lector.symbols["!"][1] == "bang")
                    assert(lector.symbols["?"][1] == "query")

                    -- Preserve empty symbol map on self-assignment.
                    lector.symbols = {}
                    lector.symbols = lector.symbols
                    local n = 0
                    for _ in pairs(lector.symbols) do
                        n = n + 1
                    end
                    assert(n == 0)
                "#,
            )
            .exec()
        })
        .unwrap();

        assert_eq!(reader.speech().symbols().count(), 0);
    }

    #[test]
    fn symbols_pairs_enumerates_defaults_single_updates_and_bulk_replacements() {
        let mut reader = screen_reader();
        let default_count = reader.speech().symbols().count();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        let observed_default_count: usize = super::enter(&lua, &mut reader, || {
            lua.load(
                r#"
                    local seen = {}
                    local count = 0
                    for k, v in pairs(lector.symbols) do
                        assert(type(k) == "string")
                        assert(type(v) == "table" and #v == 4)
                        assert(seen[k] == nil)
                        seen[k] = v
                        count = count + 1
                    end
                    assert(next(lector.symbols) == nil)
                    assert(seen["!"][1] == "bang")
                    assert(seen["."][1] == "dot")

                    -- Mutating yielded table or lector.symbols during iteration does not corrupt it.
                    local visited = 0
                    for k, v in pairs(lector.symbols) do
                        visited = visited + 1
                        v[1] = "mutated_snapshot_only"
                        if k == "?" then
                            lector.symbols["?"] = nil
                        elseif k == "!" then
                            lector.symbols["!"] = { "exclaim", "some", "after", true }
                        end
                    end
                    assert(visited == count)
                    assert(lector.symbols["?"] == nil)
                    assert(lector.symbols["!"][1] == "exclaim")
                    assert(lector.symbols["sym_b"] == nil)
                    lector.symbols["sym_b"] = { "beta", "all", "never", false }

                    local updated = {}
                    local updated_count = 0
                    for k, v in pairs(lector.symbols) do
                        updated[k] = v
                        updated_count = updated_count + 1
                    end
                    assert(updated_count == count)
                    assert(updated["?"] == nil)
                    assert(updated["!"][1] == "exclaim")
                    assert(updated["!"][2] == "some")
                    assert(updated["!"][3] == "after")
                    assert(updated["!"][4] == true)
                    assert(updated["sym_b"][1] == "beta")

                    return count
                "#,
            )
            .eval()
        })
        .unwrap();
        assert_eq!(observed_default_count, default_count);

        super::enter(&lua, &mut reader, || {
            lua.load(
                r##"
                    lector.symbols = {
                        ["!"] = { "bang", "all", "never", false },
                        ["?"] = { "query", "most", "before", true },
                    }
                    assert(next(lector.symbols) == nil)

                    local bulk = {}
                    for k, v in pairs(lector.symbols) do
                        bulk[k] = v
                    end
                    assert(bulk["!"][1] == "bang")
                    assert(bulk["?"][1] == "query")
                    assert(bulk["."] == nil)

                    -- Round-trip copy via pairs and single-key update/removal stay synced.
                    bulk["#"] = { "hash", "character", "never", false }
                    lector.symbols = bulk
                    lector.symbols["?"] = nil

                    local after = {}
                    local n = 0
                    for k, v in pairs(lector.symbols) do
                        after[k] = v
                        n = n + 1
                    end
                    assert(n == 2)
                    assert(after["!"][1] == "bang")
                    assert(after["#"][1] == "hash")
                    assert(after["?"] == nil)
                    assert(next(lector.symbols) == nil)

                    -- Assigning a valid custom __pairs proxy populates matching symbols.
                    local custom_proxy = setmetatable({}, {
                        __pairs = function()
                            return next, {
                                ["!"] = { "bang", "all", "never", false },
                                ["#"] = { "pound", "all", "never", false },
                            }, nil
                        end,
                    })
                    lector.symbols = custom_proxy
                    assert(lector.symbols["!"][1] == "bang")
                    assert(lector.symbols["#"][1] == "pound")
                    assert(next(lector.symbols) == nil)
                "##,
            )
            .exec()
        })
        .unwrap();

        assert_eq!(reader.speech().symbols().count(), 2);
        assert_eq!(reader.speech().symbol("!").unwrap().replacement, "bang");
        assert_eq!(reader.speech().symbol("#").unwrap().replacement, "pound");
        assert!(reader.speech().symbol("?").is_none());
    }

    #[test]
    fn symbols_invalid_assignment_preserves_enumeration_without_partial_mutation() {
        let mut reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut reader, || {
            lua.load(
                r##"
                    lector.symbols = {
                        ["!"] = { "bang", "all", "never", false },
                        ["?"] = { "query", "most", "before", true },
                    }

                    local custom_invalid_proxy = setmetatable({
                        ["@"] = { "at", "all", "never", false },
                    }, {
                        __pairs = function()
                            local items = {
                                { "@", { "at", "all", "never", false } },
                                { "#", { "hash", "bad-level", "never", false } },
                            }
                            local idx = 0
                            return function()
                                idx = idx + 1
                                if items[idx] then
                                    return items[idx][1], items[idx][2]
                                end
                            end
                        end,
                    })

                    local invalid = {
                        "not-a-table",
                        { [1] = { "one", "all", "never", false } },
                        { ["@"] = { "at", "all", "never", false }, ["#"] = { nil, "all", "never", false } },
                        custom_invalid_proxy,
                    }

                    for _, candidate in ipairs(invalid) do
                        assert(not pcall(function() lector.symbols = candidate end))
                        local seen = {}
                        local count = 0
                        for k, v in pairs(lector.symbols) do
                            seen[k] = v
                            count = count + 1
                        end
                        assert(count == 2)
                        assert(seen["!"][1] == "bang")
                        assert(seen["?"][1] == "query")
                        assert(seen["@"] == nil)
                        assert(seen["#"] == nil)
                    end
                "##,
            )
            .exec()
        })
        .unwrap();

        assert_eq!(reader.speech().symbols().count(), 2);
        assert_eq!(reader.speech().symbol("!").unwrap().replacement, "bang");
        assert_eq!(reader.speech().symbol("?").unwrap().replacement, "query");
    }

    #[test]
    fn pairs_respects_metamethods_while_preserving_standard_lua_behavior() {
        struct PairedUserData;
        impl mlua::UserData for PairedUserData {
            fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
                methods.add_meta_function("__pairs", |lua, _ud: mlua::Value| {
                    let tbl = lua.create_table()?;
                    tbl.set("rust_ud", "real")?;
                    let next: mlua::Function = lua.globals().get("next")?;
                    Ok((next, tbl, mlua::Value::Nil))
                });
            }
        }

        struct PlainUserData;
        impl mlua::UserData for PlainUserData {}

        let lua = Lua::new();
        setup_repl(&lua).unwrap();
        let paired_ud = lua.create_userdata(PairedUserData).unwrap();
        lua.globals().set("rust_paired_ud", paired_ud).unwrap();
        lua.globals()
            .set("rust_plain_ud", lua.create_userdata(PlainUserData).unwrap())
            .unwrap();

        lua.load(
            r#"
                -- Plain table iteration matches stock Lua pairs().
                local plain = { a = 1, b = 2 }
                local sum = 0
                for _, v in pairs(plain) do
                    sum = sum + v
                end
                assert(sum == 3)

                    -- Protected metatable without __pairs still falls back to raw next().
                    local locked_plain = setmetatable({ x = 10 }, { __metatable = "locked" })
                    local lx, lv = pairs(locked_plain)(locked_plain, nil)
                    assert(lx == "x" and lv == 10)

                    -- __metatable = false without __pairs falls back to raw next().
                    local false_locked_plain = setmetatable({ x = 11 }, { __metatable = false })
                    local flx, flv = pairs(false_locked_plain)(false_locked_plain, nil)
                    assert(flx == "x" and flv == 11)

                    -- __metatable = false with __pairs still invokes real __pairs.
                    local false_locked_custom = setmetatable({}, {
                        __metatable = false,
                        __pairs = function()
                            return next, { real = 1 }, nil
                        end,
                    })
                    local fiter, fstate, finit = pairs(false_locked_custom)
                    local fk, fv = fiter(fstate, finit)
                    assert(fk == "real" and fv == 1)

                    -- __metatable = { __pairs = decoy } or { __metatable = getmetatable(lector.symbols) }
                    -- cannot spoof __pairs when real __pairs is absent or distinct.
                    local decoy_called = false
                    local decoy = function()
                        decoy_called = true
                        return next, { spoofed = 1 }, nil
                    end
                    local decoy_only = setmetatable({ raw = 2 }, {
                        __metatable = { __pairs = decoy },
                    })
                    local diter, dstate, dinit = pairs(decoy_only)
                    local dk, dv = diter(dstate, dinit)
                    assert(not decoy_called and dk == "raw" and dv == 2)

                    local symbols_mt_spoof = setmetatable({ raw = 5 }, {
                        __metatable = getmetatable(lector.symbols),
                    })
                    local siter, sstate, sinit = pairs(symbols_mt_spoof)
                    local sk, sv = siter(sstate, sinit)
                    assert(sk == "raw" and sv == 5)

                    local decoy_with_real = setmetatable({ raw = 2 }, {
                        __metatable = { __pairs = decoy },
                        __pairs = function()
                            return next, { real = 3 }, nil
                        end,
                    })
                    local riter, rstate, rinit = pairs(decoy_with_real)
                    local rk, rv = riter(rstate, rinit)
                    assert(not decoy_called and rk == "real" and rv == 3)

                    -- Non-callable __pairs raises an error instead of falling back to next().
                    local bad_pairs = setmetatable({ raw = 1 }, { __pairs = false })
                    assert(not pcall(function() pairs(bad_pairs) end))

                    -- Protected metatable with __pairs still invokes __pairs.
                    local locked_custom = setmetatable({}, {
                        __metatable = "locked",
                        __pairs = function()
                            local done = false
                            return function()
                                if not done then
                                    done = true
                                    return "k", "v"
                                end
                            end
                        end,
                    })
                    local out = {}
                    for k, v in pairs(locked_custom) do
                        out[k] = v
                    end
                    assert(out.k == "v")

                    -- Custom __pairs passes through (iter, state, init) and 4 return values.
                    local multi_ret = setmetatable({}, {
                        __pairs = function()
                            return function(state, prev)
                                local next_idx = prev + 1
                                if state[next_idx] ~= nil then
                                    return next_idx, state[next_idx]
                                end
                            end, { "first", "second" }, 0, "extra"
                        end,
                    })
                    local r1, r2, r3, r4 = pairs(multi_ret)
                    assert(type(r1) == "function" and type(r2) == "table" and r3 == 0 and r4 == "extra")
                    local collected = {}
                    for idx, val in pairs(multi_ret) do
                        collected[idx] = val
                    end
                    assert(collected[1] == "first" and collected[2] == "second")

                    -- Callable table as __pairs works.
                    local callable_mt = setmetatable({}, {
                        __call = function(_, tbl)
                            return next, { z = tbl.hidden }, nil
                        end,
                    })
                    local custom = setmetatable({ hidden = 42 }, { __pairs = callable_mt })
                    local kz, vz = pairs(custom)
                    local key, val = kz(vz, nil)
                    assert(key == "z" and val == 42)

                    -- debug library stays hidden from Lua scripts.
                    assert(debug == nil)
                    assert(package.loaded.debug == nil)
                    assert(not pcall(require, "debug"))

                    -- mlua-registered userdata with __pairs invokes __pairs; without __pairs errors cleanly.
                    local rust_ud_out = {}
                    for k, v in pairs(rust_paired_ud) do
                        rust_ud_out[k] = v
                    end
                    assert(rust_ud_out.rust_ud == "real")
                    assert(not pcall(function() pairs(rust_plain_ud) end))

                    -- newproxy(true) userdata with __pairs works, newproxy(false) fails, and
                    -- locked newproxy(true) fails cleanly instead of indexing a non-table metatable.
                    assert(type(newproxy) == "function")
                    assert(not pcall(function() pairs(newproxy(false)) end))
                    local proxy_ud = newproxy(true)
                    local proxy_mt = getmetatable(proxy_ud)
                    proxy_mt.__pairs = function()
                        return next, { ud_key = "ud_val" }, nil
                    end
                    local ud_out = {}
                    for k, v in pairs(proxy_ud) do
                        ud_out[k] = v
                    end
                    assert(ud_out.ud_key == "ud_val")

                    local locked_proxy_ud = newproxy(true)
                    getmetatable(locked_proxy_ud).__metatable = "locked"
                    assert(not pcall(function() pairs(locked_proxy_ud) end))

                    -- Invalid inputs preserve standard LuaJIT pairs() errors.
                    assert(not pcall(function() pairs() end))
                    assert(not pcall(function() pairs(nil) end))
                    assert(not pcall(function() pairs(123) end))
                    assert(not pcall(function() pairs("abc") end))
                "#,
        )
        .set_name("pairs_test.lua")
        .exec()
        .unwrap();
    }

    #[test]
    fn replacing_symbols_proxy_metatable_updates_pairs_resolution() {
        let mut reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut reader, || {
            lua.load(
                r#"
                    -- Verify initial proxy metatable yields startup symbols.
                    local saved_orig_mt = getmetatable(lector.symbols)
                    local initial_count = 0
                    for _ in pairs(lector.symbols) do
                        initial_count = initial_count + 1
                    end
                    assert(initial_count > 0)

                    -- Removing __pairs via an empty metatable stops yielding stale entries.
                    setmetatable(lector.symbols, {})
                    local empty_count = 0
                    for _ in pairs(lector.symbols) do
                        empty_count = empty_count + 1
                    end
                    assert(empty_count == 0)

                    -- Removing the metatable completely also yields empty.
                    setmetatable(lector.symbols, nil)
                    local nil_count = 0
                    for _ in pairs(lector.symbols) do
                        nil_count = nil_count + 1
                    end
                    assert(nil_count == 0)

                    -- Setting a replacement __pairs metamethod invokes the new metamethod.
                    setmetatable(lector.symbols, {
                        __pairs = function()
                            return next, { custom_key = "custom_val" }, nil
                        end,
                    })
                    local custom_seen = {}
                    for k, v in pairs(lector.symbols) do
                        custom_seen[k] = v
                    end
                    assert(custom_seen.custom_key == "custom_val")
                    assert(custom_seen["!"] == nil)

                    -- Replacing metatable with __metatable = saved_orig_mt and custom __pairs
                    -- invokes custom __pairs rather than stale saved_orig_mt.__pairs.
                    setmetatable(lector.symbols, {
                        __metatable = saved_orig_mt,
                        __pairs = function()
                            return next, { shadowed = true }, nil
                        end,
                    })
                    local shadow_seen = {}
                    for k, v in pairs(lector.symbols) do
                        shadow_seen[k] = v
                    end
                    assert(shadow_seen.shadowed == true and shadow_seen["!"] == nil)
                "#,
            )
            .exec()
        })
        .unwrap();

        let lua_disguised = Lua::new();
        setup_repl(&lua_disguised).unwrap();
        super::enter(&lua_disguised, &mut reader, || {
            lua_disguised
                .load(
                    r#"
                        local saved_orig_mt = getmetatable(lector.symbols)
                        setmetatable(lector.symbols, { __metatable = saved_orig_mt })
                        local disguised_empty_count = 0
                        for _ in pairs(lector.symbols) do
                            disguised_empty_count = disguised_empty_count + 1
                        end
                        assert(disguised_empty_count == 0)
                    "#,
                )
                .exec()
        })
        .unwrap();
    }

    #[test]
    fn symbols_assignment_handles_eq_metamethods_reused_descriptors_and_error_lines() {
        let mut reader = screen_reader();
        let lua = Lua::new();
        setup_repl(&lua).unwrap();

        super::enter(&lua, &mut reader, || {
            lua.load(
                r##"
                    -- Distinct table whose __eq returns true must not skip replacement.
                    local shared_eq = function()
                        return true
                    end
                    getmetatable(lector.symbols).__eq = shared_eq
                    local eq_spoof = setmetatable({
                        ["*"] = { "star", "all", "never", false },
                    }, {
                        __eq = shared_eq,
                    })
                    assert(eq_spoof == lector.symbols)
                    lector.symbols = eq_spoof
                    getmetatable(lector.symbols).__eq = nil
                    assert(lector.symbols["*"][1] == "star")
                    assert(lector.symbols["!"] == nil)

                    -- Reused/mutated descriptor table in __pairs snapshots each yield.
                    local shared_desc = { "alpha", "all", "never", false }
                    local reused_proxy = setmetatable({}, {
                        __pairs = function()
                            local step = 0
                            return function()
                                step = step + 1
                                if step == 1 then
                                    shared_desc[1] = "alpha"
                                    shared_desc[2] = "all"
                                    shared_desc[3] = "never"
                                    shared_desc[4] = false
                                    return "a", shared_desc
                                elseif step == 2 then
                                    shared_desc[1] = "beta"
                                    shared_desc[2] = "some"
                                    shared_desc[3] = "after"
                                    shared_desc[4] = true
                                    return "b", shared_desc
                                end
                            end
                        end,
                    })
                    lector.symbols = reused_proxy
                    shared_desc[1] = "mutated_after"
                    assert(lector.symbols["a"][1] == "alpha")
                    assert(lector.symbols["a"][2] == "all")
                    assert(lector.symbols["a"][3] == "never")
                    assert(lector.symbols["a"][4] == false)
                    assert(lector.symbols["b"][1] == "beta")
                    assert(lector.symbols["b"][2] == "some")
                    assert(lector.symbols["b"][3] == "after")
                    assert(lector.symbols["b"][4] == true)

                    -- Invalid first yield followed by valid second yield on the same table is rejected atomically.
                    local invalid_first_proxy = setmetatable({}, {
                        __pairs = function()
                            local step = 0
                            return function()
                                step = step + 1
                                if step == 1 then
                                    shared_desc[1] = true
                                    shared_desc[2] = "all"
                                    shared_desc[3] = "never"
                                    shared_desc[4] = false
                                    return "c", shared_desc
                                elseif step == 2 then
                                    shared_desc[1] = "gamma"
                                    return "d", shared_desc
                                end
                            end
                        end,
                    })
                    assert(not pcall(function() lector.symbols = invalid_first_proxy end))
                    assert(lector.symbols["a"][1] == "alpha")
                    assert(lector.symbols["b"][1] == "beta")
                    assert(lector.symbols["c"] == nil)
                    assert(lector.symbols["d"] == nil)

                    -- Non-callable __pairs on assignment fails without partial mutation.
                    local non_callable_proxy = setmetatable({
                        ["c"] = { "gamma", "all", "never", false },
                    }, {
                        __pairs = false,
                    })
                    assert(not pcall(function() lector.symbols = non_callable_proxy end))
                    assert(lector.symbols["a"][1] == "alpha")
                    assert(lector.symbols["c"] == nil)

                    -- Non-nil init passed directly as control variable works too.
                    local numeric_init_proxy = setmetatable({}, {
                        __pairs = function()
                            local step = 0
                            return function(limit, prev)
                                assert(prev ~= nil)
                                step = step + 1
                                if step <= limit then
                                    return "k" .. step, { "v" .. step, "all", "never", false }
                                end
                            end, 2, "start"
                        end,
                    })
                    lector.symbols = numeric_init_proxy
                    assert(lector.symbols["k1"][1] == "v1")
                    assert(lector.symbols["k2"][1] == "v2")

                    -- Empty __pairs proxy clears active symbols.
                    local empty_proxy = setmetatable({
                        ["z"] = { "zed", "all", "never", false },
                    }, {
                        __pairs = function()
                            return next, {}, nil
                        end,
                    })
                    lector.symbols = empty_proxy
                    local remaining = 0
                    for _ in pairs(lector.symbols) do
                        remaining = remaining + 1
                    end
                    assert(remaining == 0)
                "##,
            )
            .set_name("eq_test.lua")
            .exec()?;

            // Verify error(..., 2) attributes errors to the caller chunk and line, not meta.lua.
            let cases = [
                ("lector.symbols = 'bad'", 1),
                ("local ok = 1\nlector.symbols = { [1] = { 'a', 'all', 'never', false } }", 2),
                ("local a = 1\nlocal b = 2\nlector.symbols = { a = 'bad' }", 3),
                ("lector.symbols[1] = { 'a', 'all', 'never', false }", 1),
                ("local a = 1\nlector.symbols['a'] = 'bad'", 2),
                ("local a = 1\npairs()", 2),
                ("local a = 1\npairs(123)", 2),
            ];
            for (source, expected_line) in cases {
                let err = lua
                    .load(source)
                    .set_name("@caller.lua")
                    .exec()
                    .unwrap_err()
                    .to_string();
                let expected = format!("caller.lua:{expected_line}:");
                let first_line = err.lines().next().unwrap_or("");
                assert!(
                    first_line.contains(&expected),
                    "expected error header to blame {expected}, got: {err}"
                );
            }
            Ok(())
        })
        .unwrap();

        assert_eq!(reader.speech().symbols().count(), 0);
    }
}
