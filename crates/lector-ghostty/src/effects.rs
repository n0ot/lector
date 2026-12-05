#![deny(unsafe_op_in_unsafe_fn)]

use crate::handles::{EffectCallbacks, TerminalHandle, terminal_mode_raw};
use crate::snapshot::{
    ClipboardContentSnapshot, ClipboardLocationSnapshot, EffectSnapshot, ProgressSnapshot,
    ProgressStateSnapshot, QuerySnapshot, TerminalColorScheme, TerminalProfile,
};
use crate::{Error, ffi, result_from_code};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::ptr::NonNull;

const UNKNOWN_SEQUENCE_MAX_BYTES: usize = 4 * 1024;

/// DEC private modes understood by Ghostty's parser but not implemented by
/// Lector's application-facing terminal contract.
///
/// Modes 1015 and 1016 select mouse encodings which Lector does not translate,
/// mode 2031 subscribes to live colour-scheme notifications, and mode 2048
/// makes resize notifications arrive in-band. Reporting Ghostty's internal
/// mode bit as supported would therefore make applications select protocols
/// which Lector cannot deliver. Keep these reports at DECRQM state zero until
/// the matching input, theme-notification, and resize paths are implemented.
fn force_unbrokered_private_modes_unsupported(bytes: &mut [u8]) {
    let mut sequence_start = 0usize;
    while sequence_start < bytes.len() {
        let Some((mut cursor, next_start)) = (match bytes[sequence_start] {
            b'\x1b' if bytes.get(sequence_start + 1) == Some(&b'[') => {
                Some((sequence_start + 2, sequence_start + 2))
            }
            0x9b => Some((sequence_start + 1, sequence_start + 1)),
            _ => None,
        }) else {
            sequence_start += 1;
            continue;
        };
        sequence_start = next_start;

        if bytes.get(cursor) != Some(&b'?') {
            continue;
        }
        cursor += 1;

        let mut mode = 0u16;
        let digits_start = cursor;
        while let Some(digit @ b'0'..=b'9') = bytes.get(cursor).copied() {
            let Some(next) = mode
                .checked_mul(10)
                .and_then(|value| value.checked_add(u16::from(digit - b'0')))
            else {
                mode = u16::MAX;
                break;
            };
            mode = next;
            cursor += 1;
        }
        if cursor == digits_start || !matches!(mode, 1015 | 1016 | 2031 | 2048) {
            continue;
        }
        if bytes.get(cursor) != Some(&b';') {
            continue;
        }
        let state_index = cursor + 1;
        if !matches!(bytes.get(state_index), Some(b'0'..=b'4'))
            || bytes.get(state_index + 1) != Some(&b'$')
            || bytes.get(state_index + 2) != Some(&b'y')
        {
            continue;
        }
        bytes[state_index] = b'0';
        sequence_start = state_index + 3;
    }
}

#[derive(Default)]
pub(crate) struct EffectSink {
    pub(crate) progress: ProgressSnapshot,
    pub(crate) events: Vec<EffectSnapshot>,
    pub(crate) pty_replies: Vec<u8>,
    error: Option<Error>,
    pub(crate) terminal_profile: TerminalProfile,
}

impl EffectSink {
    pub(crate) fn new(terminal_profile: TerminalProfile, progress: ProgressSnapshot) -> Self {
        Self {
            progress,
            terminal_profile,
            ..Self::default()
        }
    }

    fn record_error(&mut self, error: Error) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }

    pub(crate) fn take(&mut self) -> Result<(Vec<EffectSnapshot>, Vec<u8>), Error> {
        if let Some(error) = self.error.take() {
            self.events.clear();
            self.pty_replies.clear();
            return Err(error);
        }
        let mut events = std::mem::take(&mut self.events);
        let mut pty_replies = std::mem::take(&mut self.pty_replies);
        force_unbrokered_private_modes_unsupported(&mut pty_replies);
        for event in &mut events {
            if let EffectSnapshot::PtyReply(reply) = event {
                force_unbrokered_private_modes_unsupported(reply);
            }
        }
        Ok((events, pty_replies))
    }
}

unsafe fn effect_sink<'a>(userdata: *mut c_void) -> Option<&'a mut EffectSink> {
    // SAFETY: the caller guarantees this is the registered boxed sink and that
    // the callback's temporary exclusive access does not overlap another use.
    unsafe { userdata.cast::<EffectSink>().as_mut() }
}

fn callback_string(value: ffi::GhosttyString) -> Result<String, Error> {
    if value.len == 0 {
        return Ok(String::new());
    }
    if value.ptr.is_null() {
        return Err(Error::NullString);
    }
    // SAFETY: callback strings are borrowed for the callback duration and are
    // copied before returning to Ghostty.
    let bytes = unsafe { std::slice::from_raw_parts(value.ptr, value.len) };
    Ok(std::str::from_utf8(bytes)
        .map_err(|_| Error::InvalidUtf8)?
        .to_owned())
}

fn callback_terminal_string(
    terminal: ffi::Terminal,
    tag: ffi::TerminalData,
) -> Result<String, Error> {
    let mut value = ffi::GhosttyString::default();
    // SAFETY: the callback-provided terminal remains valid for the callback
    // duration and `value` is writable storage for the requested string.
    result_from_code(unsafe {
        ffi::ghostty_terminal_get(
            terminal,
            tag,
            (&mut value as *mut ffi::GhosttyString).cast(),
        )
    })?;
    callback_string(value)
}

extern "C" fn effect_write_pty(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    // SAFETY: this callback receives the stable userdata registered below and
    // Ghostty invokes callbacks synchronously on the owning thread.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return;
    };
    if len > 0 && data.is_null() {
        sink.record_error(Error::InvalidValue);
        return;
    }
    // SAFETY: Ghostty guarantees the response bytes remain valid for this
    // callback. A zero-length null slice is represented without dereference.
    let bytes = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }
    };
    sink.pty_replies.extend_from_slice(bytes);
    sink.events.push(EffectSnapshot::PtyReply(bytes.to_vec()));
}

extern "C" fn effect_bell(_terminal: ffi::Terminal, userdata: *mut c_void) {
    // SAFETY: see `effect_write_pty`.
    if let Some(sink) = unsafe { effect_sink(userdata) } {
        sink.events.push(EffectSnapshot::Bell);
    }
}

extern "C" fn effect_title_changed(terminal: ffi::Terminal, userdata: *mut c_void) {
    // SAFETY: see `effect_write_pty`.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return;
    };
    match callback_terminal_string(terminal, ffi::TERMINAL_DATA_TITLE) {
        Ok(title) => sink.events.push(EffectSnapshot::TitleChanged(title)),
        Err(error) => sink.record_error(error),
    }
}

extern "C" fn effect_pwd_changed(terminal: ffi::Terminal, userdata: *mut c_void) {
    // SAFETY: see `effect_write_pty`.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return;
    };
    match callback_terminal_string(terminal, ffi::TERMINAL_DATA_PWD) {
        Ok(path) => sink
            .events
            .push(EffectSnapshot::WorkingDirectoryChanged(path)),
        Err(error) => sink.record_error(error),
    }
}

extern "C" fn effect_enquiry(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
) -> ffi::GhosttyString {
    // SAFETY: see `effect_write_pty`.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return ffi::GhosttyString::default();
    };
    sink.events
        .push(EffectSnapshot::Query(QuerySnapshot::Enquiry));
    // SAFETY: `sink` is heap-allocated at a stable address inside
    // `EffectTerminal`, and `sink.terminal_profile.enquiry` lives in its own
    // heap buffer which is never mutated, reallocated, or dropped while
    // `EffectTerminal` is exclusively borrowed (`&mut EffectTerminal`). Ghostty
    // consumes the returned `GhosttyString` bytes synchronously after this
    // callback returns during the enclosing `vt_write` call, so the pointer and
    // length remain valid for the entire consumption lifetime.
    ffi::GhosttyString {
        ptr: sink.terminal_profile.enquiry.as_ptr(),
        len: sink.terminal_profile.enquiry.len(),
    }
}

extern "C" fn effect_xtversion(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
) -> ffi::GhosttyString {
    // SAFETY: see `effect_write_pty`.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return ffi::GhosttyString::default();
    };
    sink.events
        .push(EffectSnapshot::Query(QuerySnapshot::XtVersion));
    // SAFETY: `sink` is heap-allocated at a stable address inside
    // `EffectTerminal`, and `sink.terminal_profile.version` lives in its own
    // heap buffer which is never mutated, reallocated, or dropped while
    // `EffectTerminal` is exclusively borrowed (`&mut EffectTerminal`). Ghostty
    // consumes the returned `GhosttyString` bytes synchronously after this
    // callback returns during the enclosing `vt_write` call, so the pointer and
    // length remain valid for the entire consumption lifetime.
    ffi::GhosttyString {
        ptr: sink.terminal_profile.version.as_ptr(),
        len: sink.terminal_profile.version.len(),
    }
}

extern "C" fn effect_size(
    terminal: ffi::Terminal,
    userdata: *mut c_void,
    out: *mut ffi::SizeReportSize,
) -> bool {
    // SAFETY: see `effect_write_pty`.
    if let Some(sink) = unsafe { effect_sink(userdata) } {
        // 1.x asks for geometry immediately when mode 2048 is enabled.
        // Lector does not broker that mode; decline before any report escapes.
        // Explicit size queries remain available after boundary enforcement.
        // SAFETY: `terminal` is the valid terminal handle passed into this
        // synchronous Ghostty callback.
        match unsafe { terminal_mode_raw(terminal, ffi::MODE_IN_BAND_RESIZE) } {
            Ok(true) => return false,
            Ok(false) => {}
            Err(error) => {
                sink.record_error(error);
                return false;
            }
        }
        sink.events.push(EffectSnapshot::Query(QuerySnapshot::Size));
        // SAFETY: Ghostty passes a valid writable `SizeReportSize` pointer
        // when non-null.
        let Some(out) = (unsafe { out.as_mut() }) else {
            sink.record_error(Error::InvalidValue);
            return false;
        };
        *out = ffi::SizeReportSize {
            rows: sink.terminal_profile.rows,
            columns: sink.terminal_profile.columns,
            cell_width: sink.terminal_profile.cell_width,
            cell_height: sink.terminal_profile.cell_height,
        };
        return true;
    }
    false
}

extern "C" fn effect_color_scheme(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    out: *mut ffi::ColorScheme,
) -> bool {
    // SAFETY: see `effect_write_pty`.
    if let Some(sink) = unsafe { effect_sink(userdata) } {
        sink.events
            .push(EffectSnapshot::Query(QuerySnapshot::ColorScheme));
        // SAFETY: Ghostty passes a valid writable `ColorScheme` pointer when
        // non-null.
        let Some(out) = (unsafe { out.as_mut() }) else {
            sink.record_error(Error::InvalidValue);
            return false;
        };
        *out = match sink.terminal_profile.color_scheme {
            TerminalColorScheme::Light => ffi::COLOR_SCHEME_LIGHT,
            TerminalColorScheme::Dark => ffi::COLOR_SCHEME_DARK,
        };
        return true;
    }
    false
}

extern "C" fn effect_device_attributes(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    out: *mut ffi::DeviceAttributes,
) -> bool {
    // SAFETY: see `effect_write_pty`.
    if let Some(sink) = unsafe { effect_sink(userdata) } {
        sink.events
            .push(EffectSnapshot::Query(QuerySnapshot::DeviceAttributes));
        // SAFETY: Ghostty passes a valid writable `DeviceAttributes` pointer
        // when non-null.
        let Some(out) = (unsafe { out.as_mut() }) else {
            sink.record_error(Error::InvalidValue);
            return false;
        };
        let features_len = sink.terminal_profile.da_features.len().min(64);
        let mut features = [0; 64];
        features[..features_len]
            .copy_from_slice(&sink.terminal_profile.da_features[..features_len]);
        *out = ffi::DeviceAttributes {
            primary: ffi::DeviceAttributesPrimary {
                conformance_level: sink.terminal_profile.da_conformance,
                features,
                num_features: features_len,
            },
            secondary: ffi::DeviceAttributesSecondary {
                device_type: sink.terminal_profile.da_device_type,
                firmware_version: sink.terminal_profile.da_firmware_version,
                rom_cartridge: 0,
            },
            tertiary: ffi::DeviceAttributesTertiary {
                unit_id: sink.terminal_profile.da_unit_id,
            },
        };
        return true;
    }
    false
}

extern "C" fn effect_clipboard_write(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    write: *const ffi::ClipboardWrite,
) {
    // SAFETY: see `effect_write_pty`.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return;
    };
    // SAFETY: Ghostty passes a valid `ClipboardWrite` pointer for the
    // callback duration when non-null.
    let Some(write) = (unsafe { write.as_ref() }) else {
        sink.record_error(Error::InvalidValue);
        return;
    };
    let location = match write.location {
        ffi::CLIPBOARD_LOCATION_STANDARD => ClipboardLocationSnapshot::Standard,
        ffi::CLIPBOARD_LOCATION_SELECTION => ClipboardLocationSnapshot::Selection,
        ffi::CLIPBOARD_LOCATION_PRIMARY => ClipboardLocationSnapshot::Primary,
        _ => {
            sink.record_error(Error::InvalidValue);
            return;
        }
    };
    if write.contents_len > 0 && write.contents.is_null() {
        sink.record_error(Error::InvalidValue);
        return;
    }
    let contents = if write.contents_len == 0 {
        &[]
    } else {
        // SAFETY: Ghostty guarantees this borrowed array has `contents_len`
        // entries for the callback duration.
        unsafe { std::slice::from_raw_parts(write.contents, write.contents_len) }
    };
    let mut copied = Vec::with_capacity(contents.len());
    for content in contents {
        let mime = match callback_string(content.mime) {
            Ok(value) => value,
            Err(error) => {
                sink.record_error(error);
                return;
            }
        };
        let data = if content.data.len == 0 {
            Vec::new()
        } else if content.data.ptr.is_null() {
            sink.record_error(Error::NullString);
            return;
        } else {
            // SAFETY: content bytes are borrowed for this callback and copied.
            unsafe { std::slice::from_raw_parts(content.data.ptr, content.data.len) }.to_vec()
        };
        copied.push(ClipboardContentSnapshot { mime, data });
    }
    sink.events.push(EffectSnapshot::ClipboardWrite {
        location,
        contents: copied,
    });
    // SAFETY: the stable API requires a synchronous reply while the request
    // and this stack-allocated reply struct remain borrowed for the call.
    unsafe {
        (write.reply)(
            write,
            &ffi::ClipboardWriteReply {
                size: std::mem::size_of::<ffi::ClipboardWriteReply>(),
                result: ffi::CLIPBOARD_WRITE_RESULT_SUCCESS,
                remember: false,
            },
        );
    }
}

extern "C" fn effect_desktop_notification(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    notification: *const ffi::DesktopNotification,
) {
    // SAFETY: see `effect_write_pty`.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return;
    };
    // SAFETY: Ghostty passes a valid `DesktopNotification` pointer for the
    // callback duration when non-null.
    let Some(notification) = (unsafe { notification.as_ref() }) else {
        sink.record_error(Error::InvalidValue);
        return;
    };
    match (
        callback_string(notification.title),
        callback_string(notification.body),
    ) {
        (Ok(title), Ok(body)) => sink
            .events
            .push(EffectSnapshot::DesktopNotification { title, body }),
        (Err(error), _) | (_, Err(error)) => sink.record_error(error),
    }
}

extern "C" fn effect_progress_report(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    report: *const ffi::ProgressReport,
) {
    // SAFETY: see `effect_write_pty`.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return;
    };
    // SAFETY: Ghostty passes a valid `ProgressReport` pointer for the callback
    // duration when non-null.
    let Some(report) = (unsafe { report.as_ref() }) else {
        sink.record_error(Error::InvalidValue);
        return;
    };
    let state = match report.state {
        ffi::PROGRESS_STATE_REMOVE => ProgressStateSnapshot::Remove,
        ffi::PROGRESS_STATE_SET => ProgressStateSnapshot::Set,
        ffi::PROGRESS_STATE_ERROR => ProgressStateSnapshot::Error,
        ffi::PROGRESS_STATE_INDETERMINATE => ProgressStateSnapshot::Indeterminate,
        ffi::PROGRESS_STATE_PAUSE => ProgressStateSnapshot::Pause,
        _ => {
            sink.record_error(Error::InvalidValue);
            return;
        }
    };
    let progress = if report.progress < 0 {
        None
    } else {
        Some(report.progress as u8)
    };
    sink.progress = match state {
        ProgressStateSnapshot::Remove => ProgressSnapshot::None,
        ProgressStateSnapshot::Set => ProgressSnapshot::Working(progress),
        ProgressStateSnapshot::Indeterminate => ProgressSnapshot::Working(None),
        ProgressStateSnapshot::Error => ProgressSnapshot::Error(progress),
        ProgressStateSnapshot::Pause => ProgressSnapshot::Paused(progress),
    };
    sink.events
        .push(EffectSnapshot::ProgressReport { state, progress });
}

extern "C" fn effect_unknown_sequence(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    sequence: *const ffi::UnknownSequence,
) {
    // SAFETY: see `effect_write_pty`.
    let Some(sink) = (unsafe { effect_sink(userdata) }) else {
        return;
    };
    // SAFETY: Ghostty passes a valid `UnknownSequence` pointer for the
    // callback duration when non-null.
    let Some(sequence) = (unsafe { sequence.as_ref() }) else {
        sink.record_error(Error::InvalidValue);
        return;
    };
    if sequence.tag != ffi::UNKNOWN_SEQUENCE_APC {
        sink.record_error(Error::InvalidValue);
        return;
    }
    // SAFETY: the tag identifies the active APC member of the C union.
    let apc = unsafe { sequence.value.apc };
    if apc.content.len > 0 && apc.content.ptr.is_null() {
        sink.record_error(Error::NullString);
        return;
    }
    let content = if apc.content.len == 0 {
        Vec::new()
    } else {
        // SAFETY: content is valid for the callback and copied immediately.
        unsafe { std::slice::from_raw_parts(apc.content.ptr, apc.content.len) }.to_vec()
    };
    sink.events.push(EffectSnapshot::UnknownSequence {
        content,
        truncated: apc.truncated,
    });
}

const EFFECT_CALLBACKS: EffectCallbacks = EffectCallbacks {
    write_pty: effect_write_pty,
    bell: effect_bell,
    title_changed: effect_title_changed,
    pwd_changed: effect_pwd_changed,
    enquiry: effect_enquiry,
    xtversion: effect_xtversion,
    size: effect_size,
    color_scheme: effect_color_scheme,
    device_attributes: effect_device_attributes,
    clipboard_write: effect_clipboard_write,
    desktop_notification: effect_desktop_notification,
    progress_report: effect_progress_report,
    unknown_sequence: effect_unknown_sequence,
};

/// An owned `TerminalHandle` paired with the heap-allocated `EffectSink`
/// referenced by its registered Ghostty callbacks.
///
/// Pairing the handle and sink guarantees the sink's heap address remains
/// stable, ensures the C terminal handle is freed before the sink is dropped,
/// and prevents safe code from borrowing the sink across mutating FFI calls.
pub(crate) struct EffectTerminal {
    // Freed first in `Drop::drop` so Ghostty callbacks can never observe a
    // dropped sink.
    terminal: ManuallyDrop<TerminalHandle>,
    sink: NonNull<EffectSink>,
}

impl EffectTerminal {
    pub(crate) fn sink(&self) -> &EffectSink {
        // SAFETY: `self.sink` is exclusively owned by `self` and no callback
        // can run while `&self` is borrowed.
        unsafe { self.sink.as_ref() }
    }

    pub(crate) fn sink_mut(&mut self) -> &mut EffectSink {
        // SAFETY: `self.sink` is exclusively owned by `self` and `&mut self`
        // guarantees exclusive access without concurrent callbacks.
        unsafe { self.sink.as_mut() }
    }

    pub(crate) fn vt_write(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
    }

    pub(crate) fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<(), Error> {
        self.terminal
            .resize(cols, rows, cell_width_px, cell_height_px)
    }

    pub(crate) fn reset(&mut self) {
        self.terminal.reset();
    }

    pub(crate) fn set_mode(&mut self, mode: ffi::Mode, value: bool) -> Result<(), Error> {
        self.terminal.set_mode(mode, value)
    }
}

impl Deref for EffectTerminal {
    type Target = TerminalHandle;

    fn deref(&self) -> &Self::Target {
        &self.terminal
    }
}

impl Drop for EffectTerminal {
    fn drop(&mut self) {
        // SAFETY: `terminal` is owned here and must be freed before `sink` so
        // Ghostty cannot invoke any callback on a dangling userdata pointer.
        unsafe {
            ManuallyDrop::drop(&mut self.terminal);
            drop(Box::from_raw(self.sink.as_ptr()));
        }
    }
}

pub(crate) fn register_effects(
    terminal: TerminalHandle,
    sink: EffectSink,
) -> Result<EffectTerminal, Error> {
    let sink_ptr =
        NonNull::new(Box::into_raw(Box::new(sink))).expect("box allocation must be non-null");
    let mut attached = EffectTerminal {
        terminal: ManuallyDrop::new(terminal),
        sink: sink_ptr,
    };
    // SAFETY: `attached.sink` stays at this stable heap address until
    // `EffectTerminal::drop`, which frees `attached.terminal` first. Mutating
    // methods require `&mut EffectTerminal`, preventing aliasing borrows across
    // callbacks.
    unsafe {
        attached
            .terminal
            .install_effects(sink_ptr.cast(), &EFFECT_CALLBACKS)?;
    }
    attached
        .terminal
        .set_unknown_sequence_max_bytes(UNKNOWN_SEQUENCE_MAX_BYTES)?;
    Ok(attached)
}
