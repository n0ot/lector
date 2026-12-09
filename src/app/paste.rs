use super::*;

pub(super) const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const APPLICATION_CLIPBOARD_ANNOUNCEMENT_MS: u128 = 2_000;

const PASTE_WARNING: &str = "Pasted text may execute commands.";
const PASTE_UNSAFE_FRAME: &str = "Cannot paste this text exactly. Escape and other control characters can break bracketed paste.";

pub(super) struct PhysicalPaste {
    bytes: Option<Vec<u8>>,
    matched_end: usize,
}

impl PhysicalPaste {
    pub(super) fn new() -> Self {
        Self {
            bytes: Some(Vec::new()),
            matched_end: 0,
        }
    }

    pub(super) fn push(&mut self, byte: u8) -> bool {
        if byte == PASTE_END[self.matched_end] {
            self.matched_end += 1;
        } else {
            self.matched_end = usize::from(byte == PASTE_END[0]);
        }
        if let Some(bytes) = &mut self.bytes {
            bytes.push(byte);
            if bytes.len() - self.matched_end > MAX_PENDING_TERMINAL_INPUT_BYTES {
                // Keep looking for the end after discarding the oversized
                // payload. An ordinary input timeout must never forward its tail.
                self.bytes = None;
            }
        }
        self.matched_end == PASTE_END.len()
    }

    pub(super) fn into_contents(self) -> std::result::Result<String, &'static str> {
        let Some(mut bytes) = self.bytes else {
            return Err("Paste discarded. The terminal paste exceeds the size limit.");
        };
        bytes.truncate(bytes.len() - PASTE_END.len());
        String::from_utf8(bytes)
            .map_err(|_| "Cannot paste this text exactly. It is not valid UTF-8.")
    }
}

pub(super) struct PendingPaste {
    popup: ViewId,
    target: ApplicationInputOwner,
    contents: String,
}

pub(super) enum PasteOutcome {
    Sent,
    Pending(ViewId),
    Rejected(&'static str),
}

impl App {
    pub(super) fn application_paste_target(&mut self) -> Option<(ApplicationInputOwner, bool)> {
        let view = self.view_stack.active_mut();
        let owner = Self::forwarded_input_owner(view)?.owner;
        Some((owner, view.model().live_screen().bracketed_paste()))
    }

    pub(super) fn paste_input_scope(&mut self) -> InputScope {
        if let Some(paste) = &self.input.pending_paste
            && self.view_stack.has_overlay_view(paste.popup)
        {
            return InputScope::PasteModal {
                popup: paste.popup,
                active: self.view_stack.logical_active_view_id(),
            };
        }
        InputScope::Normal
    }

    pub(super) fn request_paste(
        &mut self,
        sr: &mut ScreenReader,
        contents: String,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        sr.clear_pending_visual_focus_input();
        sr.clear_pending_forwarded_text();
        let Some((target, bracketed)) = self.application_paste_target() else {
            let action = self
                .view_stack
                .active_mut()
                .handle_paste(sr, &contents, pty_out)?;
            return self.handle_view_action(sr, action, term_out);
        };
        if matches!(
            self.stage_application_paste(sr, target, bracketed, contents, pty_out, term_out)?,
            PasteOutcome::Sent
        ) {
            sr.speak("pasted", false)?;
        }
        Ok(())
    }

    pub(super) fn stage_application_paste(
        &mut self,
        sr: &mut ScreenReader,
        target: ApplicationInputOwner,
        bracketed: bool,
        contents: String,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<PasteOutcome> {
        let classification = PasteControls::classify(&contents);
        if bracketed && classification == PasteControls::FramingUnsafe {
            sr.speak(PASTE_UNSAFE_FRAME, true)?;
            return Ok(PasteOutcome::Rejected(PASTE_UNSAFE_FRAME));
        }
        if classification != PasteControls::Plain {
            let flags = self
                .view_stack
                .active_mut()
                .model()
                .live_screen()
                .kitty_keyboard_flags();
            let (rows, cols) = self.view_stack.root_mut().model().live_size();
            let popup = views::PopupView::confirmation(
                rows,
                cols,
                "Pasted text may execute commands. Press Enter to confirm or Escape to cancel.",
                PASTE_WARNING,
            )
            .retaining_application_key_releases(flags);
            self.handle_view_action(sr, views::ViewAction::Push(Box::new(popup)), term_out)?;
            let popup = self.view_stack.logical_active_view_id();
            self.input.pending_paste = Some(PendingPaste {
                popup,
                target,
                contents,
            });
            return Ok(PasteOutcome::Pending(popup));
        }
        self.write_paste(sr, &contents, bracketed, pty_out, term_out)
    }

    pub(super) fn handle_paste_confirmation_key(
        &mut self,
        sr: &mut ScreenReader,
        key: KeyEvent,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
            return Ok(());
        }
        let confirmed = match key.code {
            KeyCode::Esc => false,
            KeyCode::Enter
                if sr.terminal_focused()
                    && !self.presentation.pending_view_announcement
                    && self.accessibility_announcement_ready() =>
            {
                true
            }
            _ => return Ok(()),
        };
        let paste = self
            .input
            .pending_paste
            .take()
            .expect("paste confirmation was active");
        self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
        let current = self.application_paste_target();
        let error = match (confirmed, current) {
            (false, _) => Some("paste cancelled"),
            (true, Some((target, bracketed))) if target == paste.target => {
                match self.write_paste(sr, &paste.contents, bracketed, pty_out, term_out)? {
                    PasteOutcome::Sent => None,
                    PasteOutcome::Rejected(message) => Some(message),
                    PasteOutcome::Pending(_) => unreachable!("confirmed paste cannot ask again"),
                }
            }
            _ => Some("paste target changed"),
        };
        self.record_lua_paste_outcome(paste.popup, error);
        match error {
            None => {
                sr.speak("pasted", false)?;
            }
            Some(message) if message != PASTE_UNSAFE_FRAME => {
                sr.speak(message, true)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn write_paste(
        &mut self,
        sr: &mut ScreenReader,
        contents: &str,
        bracketed: bool,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<PasteOutcome> {
        let bytes = if bracketed {
            // Recheck against the live mode after confirmation. Bracketed
            // paste has no mechanism to escape a payload control introducer.
            if PasteControls::classify(contents) == PasteControls::FramingUnsafe {
                sr.speak(PASTE_UNSAFE_FRAME, true)?;
                return Ok(PasteOutcome::Rejected(PASTE_UNSAFE_FRAME));
            }
            [PASTE_START, contents.as_bytes(), PASTE_END].concat()
        } else {
            contents.as_bytes().to_vec()
        };
        self.dispatch_to_view(sr, &bytes, pty_out, term_out)?;
        Ok(PasteOutcome::Sent)
    }

    pub(super) fn accept_application_clipboard_write(
        &mut self,
        sr: &mut ScreenReader,
        event: &crate::terminal::TerminalEvent,
    ) -> Result<()> {
        let crate::terminal::TerminalEvent::ClipboardWrite { contents, .. } = event else {
            return Ok(());
        };
        let Some(text) = contents
            .iter()
            .find(|content| content.mime == "text/plain")
            .and_then(|content| std::str::from_utf8(&content.data).ok())
        else {
            return Ok(());
        };
        sr.push_clipboard(text.to_owned())?;
        let now = self.clock.now_ms();
        if self
            .last_application_clipboard_announcement_ms
            .is_none_or(|last| now.saturating_sub(last) >= APPLICATION_CLIPBOARD_ANNOUNCEMENT_MS)
        {
            self.last_application_clipboard_announcement_ms = Some(now);
            sr.speak("application clipboard updated", false)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PasteControls {
    Plain,
    Confirm,
    FramingUnsafe,
}

impl PasteControls {
    fn classify(text: &str) -> Self {
        let mut result = Self::Plain;
        for control in text.chars().filter(|ch| ch.is_control()) {
            match control {
                '\r' | '\n' | '\t' => result = Self::Confirm,
                _ => return Self::FramingUnsafe,
            }
        }
        result
    }
}
