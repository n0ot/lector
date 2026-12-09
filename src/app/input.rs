use super::protocol::{FOCUS_IN_EVENT, FOCUS_OUT_EVENT, timed_out_event};
use super::*;
use crate::{keymap::InputMode, terminal_input::is_kitty_key_encoding, views::ViewController};

struct KeyPressContext<'a> {
    key: &'a KeyInput,
    raw: &'a [u8],
    key_id: KeyId,
}

enum ResolvedKeyBinding {
    Builtin {
        action: commands::Action,
        is_speech_control: bool,
        preempts_tmux_prefix: bool,
    },
    Lua,
}

impl App {
    pub fn handle_stdin(
        &mut self,
        sr: &mut ScreenReader,
        input: &[u8],
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        self.log_bytes("stdin from terminal", input);
        self.log_latency_stage("input-received", || format!("bytes={}", input.len()));
        let input = self
            .presentation
            .ingest_startup_probe_input(input, self.clock.now_ms());
        self.refresh_probed_profile(term_out)?;
        let scope = self.handle_filtered_terminal_input(
            sr,
            &input.bytes,
            input.carried_prefix_len,
            pty_out,
            term_out,
        )?;
        self.input.probe_input_scope = if input.retains_carried_prefix {
            self.input.probe_input_scope.intersect(scope)
        } else {
            scope
        };
        self.flush_pending_clipboard_writes(sr, term_out)
    }

    /// Dispatches bytes whose physical-terminal ownership has already been
    /// resolved. Timeout-released probe prefixes must enter here rather than
    /// being offered to the probe broker a second time.
    pub(super) fn handle_filtered_terminal_input(
        &mut self,
        sr: &mut ScreenReader,
        input: &[u8],
        carried_prefix_len: usize,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<InputScope> {
        let initial_scope = self.paste_input_scope();
        let mut scope = initial_scope;
        let mut cached_now_ms = None;
        let mut pushed_pending_byte = false;
        for (offset, &byte) in input.iter().enumerate() {
            // Every transition into, out of, or within a paste modal
            // requires a new input read before dispatching any more presses.
            if self.paste_input_scope() != initial_scope {
                scope = InputScope::ReleasesOnly;
            }
            let incoming_scope = if offset < carried_prefix_len {
                self.input.probe_input_scope.intersect(scope)
            } else {
                scope
            };
            let buffered_scope = self.input.input_scope(incoming_scope);
            if self.input.is_in_physical_paste() {
                if let Some(paste_result) = self.input.push_physical_paste_byte(byte) {
                    cached_now_ms = None;
                    if buffered_scope != InputScope::ReleasesOnly {
                        match paste_result {
                            Ok(contents) => self.request_paste(sr, contents, pty_out, term_out)?,
                            Err(message) => {
                                sr.speak(message, true)?;
                            }
                        }
                    }
                }
                continue;
            }
            let now_ms = *cached_now_ms.get_or_insert_with(|| self.clock.now_ms());
            let timeout_ms = u128::from(sr.legacy_escape_timeout_ms());
            self.input.push_pending_byte(byte, now_ms, timeout_ms);
            pushed_pending_byte = true;

            if self.parse_pending_input(sr, buffered_scope, pty_out, term_out)? {
                cached_now_ms = None;
            }
            if let Some(raw) = self.input.take_oversized_pending_input() {
                cached_now_ms = None;
                if buffered_scope == InputScope::ReleasesOnly {
                    // The sequence boundary is unknown. Quarantine the rest
                    // of this read even if it started in a fresh dispatch.
                    scope = InputScope::ReleasesOnly;
                } else {
                    self.log_event(&format!(
                        "flushing oversized incomplete terminal input sequence: {} bytes",
                        raw.len()
                    ));
                    self.handle_raw_bytes(sr, &raw, pty_out, term_out)?;
                }
            }
        }
        if pushed_pending_byte && self.input.has_pending_input() {
            // Refresh the escape timer after the whole batch finishes so read
            // processing time cannot starve an incomplete trailing prefix.
            self.input
                .refresh_pending_input_timestamp(self.clock.now_ms());
        }
        if self.paste_input_scope() != initial_scope {
            scope = InputScope::ReleasesOnly;
        }
        Ok(scope)
    }

    fn parse_pending_input(
        &mut self,
        sr: &mut ScreenReader,
        mut scope: InputScope,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        let mut dispatched = false;
        let initial_scope = self.paste_input_scope();
        loop {
            match self.input.next_pending_step() {
                PendingInputStep::NeedMoreBytes => return Ok(dispatched),
                PendingInputStep::Focus { focused } => {
                    dispatched = true;
                    self.log_event(if focused {
                        "recognized focus-in sequence"
                    } else {
                        "recognized focus-out sequence"
                    });
                    // Focus notifications still update Lector's focus when
                    // they follow a modal transition in the same read.
                    self.handle_focus_event(
                        sr,
                        focused,
                        scope == InputScope::Normal,
                        pty_out,
                        term_out,
                    )?;
                }
                PendingInputStep::Event {
                    event,
                    raw,
                    log_label,
                } => {
                    dispatched = true;
                    self.log_bytes(log_label, &raw);
                    self.handle_event(sr, event, &raw, scope, pty_out, term_out)?;
                }
                PendingInputStep::Raw { raw, log_label } => {
                    dispatched = true;
                    self.log_bytes(log_label, &raw);
                    if scope != InputScope::ReleasesOnly {
                        self.handle_raw_bytes(sr, &raw, pty_out, term_out)?;
                    }
                }
            }
            if self.paste_input_scope() != initial_scope {
                scope = self.input.input_scope(InputScope::ReleasesOnly);
            }
        }
    }

    fn handle_focus_event(
        &mut self,
        sr: &mut ScreenReader,
        focused: bool,
        allow_application_input: bool,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        // A focus notification can independently repaint the child. Never
        // attribute that later frame to an earlier key press.
        sr.clear_pending_visual_focus_input();
        sr.clear_pending_forwarded_text();
        let was_focused = sr.terminal_focused();
        let forward_to_app = allow_application_input
            && self
                .view_stack
                .active_mut()
                .model()
                .live_screen()
                .focus_reporting();
        if self.log_enabled {
            self.log_event(&format!(
                "focus event: {} (forward_to_app={})",
                if focused { "in" } else { "out" },
                forward_to_app,
            ));
        }
        if was_focused && !focused {
            self.deactivate_accessible_document_for_focus_loss();
        }
        sr.set_terminal_focused(focused)?;
        if !was_focused && focused {
            self.reactivate_accessible_document_after_focus_gain(sr)?;
        }
        if forward_to_app {
            let raw = if focused {
                FOCUS_IN_EVENT
            } else {
                FOCUS_OUT_EVENT
            };
            self.dispatch_to_view(sr, raw, pty_out, term_out)?;
        }
        Ok(())
    }

    pub(super) fn flush_pending_input(
        &mut self,
        sr: &mut ScreenReader,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let scope = self.paste_input_scope();
        let scope = self.input.input_scope(scope);
        let Some(raw) = self.input.take_timed_out_pending_input(self.clock.now_ms()) else {
            return Ok(());
        };
        self.log_bytes("flushing pending input after timeout", &raw);

        if let Some(event) = timed_out_event(&raw) {
            self.handle_event(sr, event, &raw, scope, pty_out, term_out)
        } else if scope != InputScope::ReleasesOnly {
            self.handle_raw_bytes(sr, &raw, pty_out, term_out)
        } else {
            Ok(())
        }
    }

    fn handle_event(
        &mut self,
        sr: &mut ScreenReader,
        event: Event,
        raw: &[u8],
        scope: InputScope,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        match event {
            Event::Key(key_event) => {
                let key = KeyInput::new(key_event, raw);
                self.handle_key_event(sr, key, raw, scope, pty_out, term_out)
            }
            _ if scope == InputScope::ReleasesOnly => Ok(()),
            Event::Paste(contents) => self.request_paste(sr, contents, pty_out, term_out),
            Event::Mouse(mouse) => {
                sr.clear_pending_visual_focus_input();
                sr.clear_pending_forwarded_text();
                if let Some(view) = self.view_stack.active_tmux_connection_mut() {
                    if let Some(action) = view.translate_mouse_input(mouse) {
                        self.input.record_stdin_update(self.clock.now_ms());
                        self.handle_view_action(sr, action, term_out)
                    } else {
                        Ok(())
                    }
                } else {
                    self.handle_raw_bytes(sr, raw, pty_out, term_out)
                }
            }
            _ => self.handle_raw_bytes(sr, raw, pty_out, term_out),
        }
    }

    fn handle_key_event(
        &mut self,
        sr: &mut ScreenReader,
        key: KeyInput,
        raw: &[u8],
        scope: InputScope,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let key_event = key.event();
        let key_id = key.ownership_key(raw);
        let ctx = KeyPressContext {
            key: &key,
            raw,
            key_id,
        };
        if scope != InputScope::Normal && !key.is_release() {
            let owner = self.input.modal_key_scope(key_id, key_event.kind, scope);
            let result = if let InputScope::PasteModal { popup, active } = scope
                && scope == owner
                && (popup != active || key_event.kind == KeyEventKind::Press)
            {
                self.handle_paste_modal_key(sr, ctx, popup == active, pty_out, term_out)
            } else {
                Ok(())
            };
            self.input.consume_modal_key(key_id, key_event.kind, owner);
            return result;
        }
        if self.input.suppress_modal_repeat(key_id, key_event.kind) {
            return Ok(());
        }
        if key_event.kind != KeyEventKind::Release
            && self.cancel_lua_reader_for_key(sr, pty_out, term_out)?
        {
            self.input.mark_key_consumed(key_id);
            self.log_event("physical key cancelled Lua reader and resumed its binding");
            return Ok(());
        }
        if key.is_kitty_ctrl_c(raw) && self.should_quarantine_kitty_ctrl_c() {
            self.input.clear_key_tracking(key_id);
            if key_event.kind != KeyEventKind::Release {
                sr.clear_pending_visual_focus_input();
            }
            self.log_event("swallowing stale Ctrl-C during Kitty input handoff");
            return Ok(());
        }
        if key_event.kind == KeyEventKind::Release {
            return self.handle_key_release(sr, ctx, scope, pty_out, term_out);
        }
        self.input.clear_view_transition_key(key_id);

        if sr.take_pass_through() {
            self.update_last_key(sr, raw, true, true)?;
            self.input.unmark_key_consumed(key_id);
            return self.dispatch_key_to_view(sr, ctx, pty_out, term_out);
        }

        let mut binding_buf = [0u8; 64];
        let binding_name = format_key_event_binding_name(key_event, &mut binding_buf);
        let resolved = self.resolve_key_binding(sr, sr.input_mode(), binding_name);
        let (is_speech_control_command, preempts_tmux_prefix) = match &resolved {
            Some(ResolvedKeyBinding::Builtin {
                is_speech_control,
                preempts_tmux_prefix,
                ..
            }) => (*is_speech_control, *preempts_tmux_prefix),
            _ => (false, false),
        };
        self.update_last_key(sr, raw, true, !is_speech_control_command)?;
        if !preempts_tmux_prefix && self.handle_tmux_prefix_key(sr, &key, term_out)? {
            self.input.mark_key_consumed(key_id);
            return Ok(());
        }
        if self.log_enabled && resolved.is_some() {
            self.log_event(&format!(
                "parsed bound key event: binding={} raw_length={}",
                binding_name.unwrap_or("<none>"),
                raw.len()
            ));
        }

        self.execute_resolved_binding(sr, ctx, binding_name, resolved, pty_out, term_out)
    }

    fn handle_paste_modal_key(
        &mut self,
        sr: &mut ScreenReader,
        ctx: KeyPressContext<'_>,
        at_confirmation: bool,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let event = ctx.key.event();
        if at_confirmation
            && event.modifiers.is_empty()
            && matches!(event.code, KeyCode::Enter | KeyCode::Esc)
        {
            return self.handle_paste_confirmation_key(sr, event, pty_out, term_out);
        }
        let in_review = !at_confirmation
            && matches!(
                self.view_stack.active_mut().kind(),
                views::ViewKind::Review | views::ViewKind::TableSetup
            );
        let mut binding_buf = [0u8; 64];
        let binding_name = format_key_event_binding_name(event, &mut binding_buf);
        // The covered view keeps its table session while the popup and
        // Review use the normal overlay bindings.
        match self.resolve_key_binding(sr, InputMode::Normal, binding_name) {
            Some(ResolvedKeyBinding::Builtin {
                action,
                is_speech_control,
                ..
            }) if action.is_review_cursor_action()
                || matches!(
                    action,
                    commands::Action::OpenReview | commands::Action::ToggleHelp
                )
                || (in_review
                    && matches!(
                        action,
                        commands::Action::Backspace
                            | commands::Action::Delete
                            | commands::Action::LeftClick
                            | commands::Action::SetMark
                            | commands::Action::Copy
                    )) =>
            {
                // Review snapshots the presented view. A scheduled modal
                // handoff can still be displaying the previous document.
                if action.uses_presented_view() && !self.logical_accessibility_view_is_presented() {
                    return Ok(());
                }
                self.update_last_key(sr, ctx.raw, true, !is_speech_control)?;
                if sr.help_mode() && action != commands::Action::ToggleHelp {
                    sr.speak(action.help_text(), false)?;
                    return Ok(());
                }
                self.execute_builtin_binding(sr, ctx, action, pty_out, term_out)
            }
            None if !at_confirmation && !sr.help_mode() => {
                self.update_last_key(sr, ctx.raw, true, true)?;
                self.dispatch_key_to_view(sr, ctx, pty_out, term_out)
            }
            _ => Ok(()),
        }
    }

    fn handle_key_release(
        &mut self,
        sr: &mut ScreenReader,
        ctx: KeyPressContext<'_>,
        scope: InputScope,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let forwarded_press = match self.input.take_key_release(ctx.key_id) {
            ReleaseTracking::SwallowConsumed => {
                self.log_event("swallowing release for consumed key press");
                return Ok(());
            }
            ReleaseTracking::Forwarded(press) => press,
        };
        if let Some(press) = forwarded_press {
            let view = self.release_input_view();
            let target = press.target;
            if Self::forwarded_input_owner(view) != Some(target) {
                // An application can change while its release is in flight.
                // Lector must not deliver the release to a new input owner.
                self.log_event("swallowing release after application input owner changed");
                return Ok(());
            }
            if target.kitty_keyboard_flags & 2 != 0
                && (press.defer_release || scope != InputScope::Normal)
            {
                // Retain the child's encoding even when the popup owns the
                // normal keyboard route.
                let screen = view.model().live_screen();
                let bytes = ctx.key.kitty_child_bytes(
                    ctx.raw,
                    target.kitty_keyboard_flags,
                    screen.application_cursor(),
                    screen.application_keypad(),
                );
                if press.defer_release {
                    // The child may reset its input mode after the press.
                    // Give it a short handoff window before sending key-up.
                    if self
                        .input
                        .defer_kitty_release(target, &bytes, self.clock.now_ms())
                    {
                        self.log_event("dropping oldest deferred Kitty release at resource bound");
                    }
                    self.log_event("deferring Ctrl-C release across possible application handoff");
                } else {
                    self.write_tracked_release(target.owner.route, &bytes, pty_out)?;
                    if target.owner.route == ForwardedInputTarget::RootPty {
                        pty_out.flush()?;
                    }
                }
                return Ok(());
            }
        }
        if scope == InputScope::Normal {
            self.dispatch_key_to_view(sr, ctx, pty_out, term_out)?;
        }
        Ok(())
    }

    fn resolve_key_binding(
        &self,
        sr: &ScreenReader,
        mode: InputMode,
        binding_name: Option<&str>,
    ) -> Option<ResolvedKeyBinding> {
        let binding =
            binding_name.and_then(|name| sr.key_bindings().binding_for_mode(mode, name))?;
        match binding {
            Binding::Builtin(action) => {
                let action = *action;
                // These commands apply to the underlying terminal. Let an
                // overlay handle its normal keyboard input.
                if self.view_stack.has_overlay()
                    && matches!(
                        action,
                        commands::Action::SayProgress
                            | commands::Action::ToggleApplicationAccessibility
                    )
                {
                    return None;
                }
                let is_speech_control = matches!(
                    action,
                    commands::Action::PauseSpeaking
                        | commands::Action::CancelSpeaking
                        | commands::Action::ResumeSpeaking
                        | commands::Action::ToggleSpeaking
                        | commands::Action::DecreaseSpeechRate
                        | commands::Action::IncreaseSpeechRate
                );
                let preempts_tmux_prefix = matches!(
                    action,
                    commands::Action::OpenTmuxConnectionChooser
                        | commands::Action::OpenPendingTmuxPanes
                        | commands::Action::DetachTmuxConnection
                        | commands::Action::ForceAbandonTmuxGateway
                );
                Some(ResolvedKeyBinding::Builtin {
                    action,
                    is_speech_control,
                    preempts_tmux_prefix,
                })
            }
            Binding::Lua(_) => Some(ResolvedKeyBinding::Lua),
        }
    }

    fn execute_resolved_binding(
        &mut self,
        sr: &mut ScreenReader,
        ctx: KeyPressContext<'_>,
        binding_name: Option<&str>,
        resolved: Option<ResolvedKeyBinding>,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let Some(resolved) = resolved else {
            if sr.help_mode() {
                sr.speak("this key is unmapped", false)?;
                self.input.mark_key_consumed(ctx.key_id);
                return Ok(());
            }
            let table_mode = matches!(
                sr.input_mode(),
                crate::keymap::InputMode::Table | crate::keymap::InputMode::TableSetup
            );
            if sr.hook_on_key_unhandled(binding_name, sr.input_mode())? || table_mode {
                self.input.mark_key_consumed(ctx.key_id);
                return Ok(());
            }
            self.input.unmark_key_consumed(ctx.key_id);
            return self.dispatch_key_to_view(sr, ctx, pty_out, term_out);
        };

        match resolved {
            ResolvedKeyBinding::Builtin { action, .. } => {
                if sr.help_mode() && !matches!(action, commands::Action::ToggleHelp) {
                    sr.speak(action.help_text(), false)?;
                    self.input.mark_key_consumed(ctx.key_id);
                    return Ok(());
                }
                self.execute_builtin_binding(sr, ctx, action, pty_out, term_out)
            }
            ResolvedKeyBinding::Lua => {
                let Some(Binding::Lua(lua_binding)) = binding_name
                    .and_then(|name| sr.key_bindings().binding_for_mode(sr.input_mode(), name))
                else {
                    unreachable!("resolved Lua binding must remain mapped in current mode");
                };
                if sr.help_mode() {
                    let help = lua_binding.help.to_owned();
                    sr.speak(&help, false)?;
                    self.input.mark_key_consumed(ctx.key_id);
                    return Ok(());
                }
                let mode_before = sr.input_mode();
                let invocation = lua_binding.start()?;
                self.start_lua_invocation(sr, invocation, pty_out, term_out)?;
                self.input.mark_key_consumed(ctx.key_id);
                self.sync_table_setup_layer(mode_before, sr, term_out)
            }
        }
    }

    fn command_target_model_mut(&mut self, action: commands::Action) -> &mut View {
        if action.uses_presented_view() {
            self.presented_accessibility_model_mut()
        } else {
            self.view_stack.active_mut().model()
        }
    }

    fn execute_builtin_binding(
        &mut self,
        sr: &mut ScreenReader,
        ctx: KeyPressContext<'_>,
        action: commands::Action,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let key_id = ctx.key_id;
        if matches!(action, commands::Action::ReloadConfig) {
            self.input.mark_key_consumed(key_id);
            if self.lua_task.is_some() {
                sr.speak(
                    "configuration reload is unavailable while a Lua binding is active",
                    true,
                )?;
                return Ok(());
            }
            match crate::lua::reload_configuration(sr) {
                Ok(path) => {
                    let path = path.to_string_lossy();
                    sr.hook_on_reload(&path)?;
                    if !self.present_pending_runtime_error(sr, term_out)? {
                        sr.speak("configuration reloaded", true)?;
                    }
                }
                Err(error) => {
                    let detail = format!("{error:#}");
                    sr.hook_on_error(&detail, "config-reload")?;
                    self.show_popup_error(sr, "configuration reload failed", &detail, term_out)?;
                }
            }
            return Ok(());
        }
        if matches!(action, commands::Action::OpenBindings) {
            if self
                .view_stack
                .active_mut()
                .as_any()
                .is::<views::BindingsView>()
            {
                sr.speak("bindings already open", false)?;
            } else {
                let (rows, cols) = self.view_stack.active_mut().model().live_size();
                let session = self
                    .bindings_session
                    .get_or_insert_with(Default::default)
                    .clone();
                let bindings = views::BindingsView::new(rows, cols, session, sr);
                self.handle_view_action(sr, views::ViewAction::Push(Box::new(bindings)), term_out)?;
            }
            self.input.mark_key_consumed(key_id);
            return Ok(());
        }
        if matches!(action, commands::Action::OpenReview) {
            self.open_review(sr, false, term_out)?;
            self.input.mark_key_consumed(key_id);
            return Ok(());
        }
        if matches!(action, commands::Action::OpenLuaRepl) {
            if self.view_stack.active_mut().kind() == views::ViewKind::LuaRepl {
                sr.speak("Lua REPL already open", false)?;
                self.input.mark_key_consumed(key_id);
                return Ok(());
            }
            let (rows, cols) = self.view_stack.active_mut().model().live_size();
            let session = match &self.lua_repl_session {
                Some(session) => session.clone(),
                None => {
                    let session = views::LuaReplSession::new(Vec::new())?;
                    self.lua_repl_session = Some(session.clone());
                    session
                }
            };
            let repl = views::LuaReplView::from_session(rows, cols, session);
            self.handle_view_action(sr, views::ViewAction::Push(Box::new(repl)), term_out)?;
            self.input.mark_key_consumed(key_id);
            return Ok(());
        }
        let tmux_overlay_opened = match action {
            commands::Action::OpenTmuxConnectionChooser => {
                Some(self.show_tmux_connection_chooser(sr, term_out)?)
            }
            commands::Action::RenameTmuxConnection => {
                Some(self.show_tmux_connection_rename(sr, term_out)?)
            }
            commands::Action::OpenTmuxSessionChooser => {
                Some(self.show_tmux_session_chooser(sr, term_out)?)
            }
            commands::Action::OpenTmuxWindowChooser => {
                Some(self.show_tmux_window_chooser(sr, term_out)?)
            }
            commands::Action::OpenTmuxPaneChooser => {
                Some(self.show_tmux_pane_chooser(sr, term_out)?)
            }
            commands::Action::OpenPendingTmuxPanes => {
                self.show_pending_tmux_panes(sr, term_out)?;
                Some(true)
            }
            commands::Action::OpenTmuxCommandPrompt => {
                Some(self.show_tmux_command_prompt(sr, term_out)?)
            }
            commands::Action::DetachTmuxConnection => Some(self.request_tmux_gateway_action(
                sr,
                crate::tmux_lifecycle::GatewayControlAction::GracefulDetach,
                term_out,
            )?),
            commands::Action::ForceAbandonTmuxGateway => Some(self.request_tmux_gateway_action(
                sr,
                crate::tmux_lifecycle::GatewayControlAction::ForceAbandon,
                term_out,
            )?),
            _ => None,
        };
        if tmux_overlay_opened.is_some() {
            if tmux_overlay_opened == Some(false) {
                if action == commands::Action::OpenTmuxConnectionChooser {
                    sr.speak("no tmux connections active", false)?;
                } else {
                    self.emit_physical_bells(term_out, 1)?;
                }
            }
            self.input.mark_key_consumed(key_id);
            return Ok(());
        }
        if matches!(action, commands::Action::LeftClick)
            && let Some(view_action) = self
                .view_stack
                .active_mut()
                .place_application_cursor_at_review_cursor()
        {
            self.input.record_stdin_update(self.clock.now_ms());
            self.handle_view_action(sr, view_action, term_out)?;
            self.input.mark_key_consumed(key_id);
            return Ok(());
        }
        let mode_before = sr.input_mode();
        if matches!(action, commands::Action::RevLineRead) {
            let view = self.command_target_model_mut(action);
            synchronize_pending_review_cursor(sr, view)?;
        }
        let title = match action {
            commands::Action::SayLocation | commands::Action::SayOverlay => self
                .presentation
                .presented_accessibility_location
                .announcement(action == commands::Action::SayOverlay),
            _ => String::new(),
        };
        let command_result = {
            let view = self.command_target_model_mut(action);
            commands::handle(sr, &title, view, action)?
        };
        let consumed = match command_result {
            commands::CommandResult::Handled => true,
            commands::CommandResult::ForwardInput => {
                self.dispatch_key_to_view(sr, ctx, pty_out, term_out)?;
                false
            }
            commands::CommandResult::Paste(contents) => {
                self.request_paste(sr, contents, pty_out, term_out)?;
                true
            }
            commands::CommandResult::PtyInput(input) => {
                self.dispatch_to_view(sr, &input, pty_out, term_out)?;
                true
            }
        };
        if consumed {
            self.input.mark_key_consumed(key_id);
        } else {
            self.input.unmark_key_consumed(key_id);
        }
        self.sync_table_setup_layer(mode_before, sr, term_out)
    }

    fn dispatch_key_to_view(
        &mut self,
        sr: &mut ScreenReader,
        ctx: KeyPressContext<'_>,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let KeyPressContext {
            key,
            raw: input,
            key_id,
        } = ctx;
        let event = key.event();
        let visual_focus_context = (!key.is_release()).then(|| {
            let view = self.view_stack.active_mut().model();
            (view.view_id(), view.input_intent_revision_boundary())
        });
        let (child_kitty_keyboard_flags, application_cursor, application_keypad, screen_identity) = {
            let screen = self.view_stack.active_mut().model().live_screen();
            (
                screen.kitty_keyboard_flags(),
                screen.application_cursor(),
                screen.application_keypad(),
                screen.screen,
            )
        };
        let track_press = !key.is_release()
            && (child_kitty_keyboard_flags & 2 != 0 || is_kitty_key_encoding(input));
        let history_navigation = !key.is_release()
            && event.modifiers.is_empty()
            && matches!(event.code, KeyCode::Up | KeyCode::Down);
        let forwarded_text = (!key.is_release())
            .then(|| key.text().map(|text| text.into_owned()))
            .flatten();
        if !key.is_release() {
            sr.record_forwarded_key(forwarded_text.as_deref(), screen_identity);
        }
        let input = if child_kitty_keyboard_flags == 0 {
            key.legacy_child_bytes(input, application_cursor, application_keypad)
        } else {
            key.kitty_child_bytes(
                input,
                child_kitty_keyboard_flags,
                application_cursor,
                application_keypad,
            )
        };
        self.log_bytes("dispatching decoded key to active view", &input);
        self.input.record_stdin_update(self.clock.now_ms());
        let action = self
            .view_stack
            .active_mut()
            .handle_key_input(sr, key, &input, pty_out)?;
        let forwarded = match &action {
            views::ViewAction::PtyInput => !input.is_empty(),
            views::ViewAction::TmuxInput { bytes, .. } => !bytes.is_empty(),
            _ => false,
        };
        let visual_focus_claim = visual_focus_context
            .map(|(view_id, revision_boundary)| (view_id, revision_boundary, forwarded));
        if !key.is_release() {
            match event.code {
                KeyCode::Backspace | KeyCode::Delete => {
                    sr.record_delete_forwarding_result(forwarded);
                    if forwarded && event.code == KeyCode::Delete {
                        sr.record_forwarded_text(self.view_stack.active_mut().model(), None);
                    }
                }
                _ if forwarded => sr.record_forwarded_text(
                    self.view_stack.active_mut().model(),
                    forwarded_text.as_deref(),
                ),
                _ => sr.clear_pending_forwarded_text(),
            }
        }
        if track_press
            && forwarded
            && let Some(target) = Self::forwarded_input_owner(self.view_stack.active_mut())
        {
            self.input.record_forwarded_key_press(
                key_id,
                ForwardedKeyPress {
                    target,
                    defer_release: key.is_kitty_ctrl_c(ctx.raw),
                },
            );
        }
        if matches!(
            &action,
            views::ViewAction::Pop
                | views::ViewAction::PopupResponse(_)
                | views::ViewAction::ActivateTmuxConnection(_)
        ) {
            self.input.mark_view_transition_key(key_id);
        }
        self.handle_view_action(sr, action, term_out)?;
        if let Some((view_id, revision_boundary, forwarded)) = visual_focus_claim {
            sr.record_forwarded_visual_focus_input(view_id, revision_boundary, forwarded);
            if history_navigation && forwarded {
                sr.set_pending_history_navigation();
            }
        }
        Ok(())
    }

    pub(super) fn forwarded_input_owner(
        view: &mut dyn ViewController,
    ) -> Option<ApplicationKeyTarget> {
        let route = if view.kind() == views::ViewKind::Terminal {
            ForwardedInputTarget::RootPty
        } else {
            let connection = view.as_any().downcast_ref::<views::TmuxConnectionView>()?;
            ForwardedInputTarget::TmuxPane {
                connection_id: connection.connection_id(),
                pane_id: connection.active_input_pane()?,
            }
        };
        let model = view.model();
        Some(ApplicationKeyTarget {
            owner: ApplicationInputOwner {
                route,
                view_id: model.view_id(),
                application_context_epoch: model.application_context_epoch(),
            },
            kitty_keyboard_flags: model.live_screen().kitty_keyboard_flags(),
        })
    }

    fn release_input_view(&mut self) -> &mut dyn ViewController {
        if self.paste_input_scope() != InputScope::Normal {
            self.view_stack.base_mut()
        } else {
            self.view_stack.active_mut()
        }
    }

    fn should_quarantine_kitty_ctrl_c(&mut self) -> bool {
        if !self.input.has_kitty_ctrl_c_handoff() {
            return false;
        }
        let current_target = Self::forwarded_input_owner(self.release_input_view())
            .map(|press| (press.owner.route, press.kitty_keyboard_flags));
        self.input
            .should_quarantine_kitty_ctrl_c(self.clock.now_ms(), current_target)
    }

    fn write_tracked_release(
        &mut self,
        route: ForwardedInputTarget,
        bytes: &[u8],
        pty_out: &mut dyn Write,
    ) -> Result<()> {
        self.log_bytes("forwarding tracked key release", bytes);
        match route {
            ForwardedInputTarget::RootPty => pty_out.write_all(bytes)?,
            ForwardedInputTarget::TmuxPane {
                connection_id,
                pane_id,
            } => self.tmux.queue_input(connection_id, pane_id, bytes)?,
        }
        self.input.record_stdin_update(self.clock.now_ms());
        Ok(())
    }

    pub(super) fn flush_deferred_kitty_releases(&mut self, pty_out: &mut dyn Write) -> Result<()> {
        let now_ms = self.clock.now_ms();
        let queued = self.input.deferred_kitty_release_count();
        let mut wrote_root_pty = false;
        for _ in 0..queued {
            let Some(release) = self.input.pop_deferred_kitty_release() else {
                break;
            };
            if Self::forwarded_input_owner(self.release_input_view()) != Some(release.target) {
                self.log_event("discarding deferred release after application handoff");
                continue;
            }
            if now_ms < release.release_at_ms {
                self.input.requeue_deferred_kitty_release(release);
                continue;
            }
            let route = release.target.owner.route;
            self.write_tracked_release(route, &release.bytes, pty_out)?;
            wrote_root_pty |= route == ForwardedInputTarget::RootPty;
        }
        if wrote_root_pty {
            pty_out.flush()?;
        }
        Ok(())
    }

    fn handle_raw_bytes(
        &mut self,
        sr: &mut ScreenReader,
        raw: &[u8],
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if self.paste_input_scope() != InputScope::Normal {
            return Ok(());
        }
        self.log_bytes("forwarding raw bytes to active view", raw);
        sr.clear_pending_visual_focus_input();
        self.update_last_key(sr, raw, false, true)?;
        let _ = sr.take_pass_through();
        self.dispatch_to_view(sr, raw, pty_out, term_out)
    }

    fn update_last_key(
        &mut self,
        sr: &mut ScreenReader,
        raw: &[u8],
        decoded_key_event: bool,
        interrupt_speech: bool,
    ) -> Result<()> {
        sr.clear_pending_history_navigation();
        // A decoded key press should always interrupt speech. In particular, Kitty's
        // keyboard protocol encodes Control and Meta keys as CSI-u sequences, which
        // look like non-key terminal traffic to the raw-byte heuristic below.
        if decoded_key_event || !ANSI_CSI_RE.is_match(raw) {
            sr.record_last_key(raw);
            if interrupt_speech {
                sr.pause_speaking()?;
            }
        }
        Ok(())
    }
}

fn format_key_event_binding_name(key_event: KeyEvent, buf: &mut [u8; 64]) -> Option<&str> {
    use std::io::Cursor;

    let key_event = key_event.normalize_case();
    let is_char = matches!(key_event.code, KeyCode::Char(_));
    let mut cursor = Cursor::new(&mut buf[..]);

    if key_event.modifiers.contains(KeyModifiers::CTRL) {
        cursor.write_all(b"C-").ok()?;
    }
    if key_event.modifiers.contains(KeyModifiers::ALT)
        || key_event.modifiers.contains(KeyModifiers::META)
    {
        cursor.write_all(b"M-").ok()?;
    }
    if key_event.modifiers.contains(KeyModifiers::SUPER) {
        cursor.write_all(b"Super-").ok()?;
    }
    if key_event.modifiers.contains(KeyModifiers::HYPER) {
        cursor.write_all(b"Hyper-").ok()?;
    }
    if !is_char && key_event.modifiers.contains(KeyModifiers::SHIFT) {
        cursor.write_all(b"S-").ok()?;
    }

    match key_event.code {
        KeyCode::Char(ch) => {
            let mut utf8 = [0u8; 4];
            cursor
                .write_all(ch.encode_utf8(&mut utf8).as_bytes())
                .ok()?;
        }
        KeyCode::Backspace => cursor.write_all(b"Backspace").ok()?,
        KeyCode::Delete => cursor.write_all(b"Delete").ok()?,
        KeyCode::Esc => cursor.write_all(b"Esc").ok()?,
        KeyCode::Enter => cursor.write_all(b"Enter").ok()?,
        KeyCode::Tab => cursor.write_all(b"Tab").ok()?,
        KeyCode::Up => cursor.write_all(b"Up").ok()?,
        KeyCode::Down => cursor.write_all(b"Down").ok()?,
        KeyCode::Left => cursor.write_all(b"Left").ok()?,
        KeyCode::Right => cursor.write_all(b"Right").ok()?,
        KeyCode::Home => cursor.write_all(b"Home").ok()?,
        KeyCode::End => cursor.write_all(b"End").ok()?,
        KeyCode::PageUp => cursor.write_all(b"PageUp").ok()?,
        KeyCode::PageDown => cursor.write_all(b"PageDown").ok()?,
        KeyCode::Insert => cursor.write_all(b"Insert").ok()?,
        KeyCode::F(num) => write!(cursor, "F{num}").ok()?,
        _ => return None,
    }

    let len = usize::try_from(cursor.position()).ok()?;
    std::str::from_utf8(&buf[..len]).ok()
}
