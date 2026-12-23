//! Safe wrapper over the statically linked Orator C ABI.

#![deny(unsafe_op_in_unsafe_fn)]

use std::{
    ffi::{CStr, CString, c_char, c_int},
    ptr::{self, NonNull},
    slice,
    sync::Arc,
};

use oxilangtag::LanguageTag;
use parking_lot::RwLock;

use crate::{Error, Gender, Voice};

const ORATOR_OK: c_int = 0;
const ORATOR_EOF: c_int = 1;
const ORATOR_ERR_CANCELLED: c_int = -5;
const ORATOR_ERR_VOICE_NOT_FOUND: c_int = -6;

#[repr(C)]
struct OratorRaw {
    _private: [u8; 0],
}

#[repr(C)]
struct OratorStreamRaw {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct OratorParamsRaw {
    rate: f32,
    pitch: f32,
    volume: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OratorVoiceInfoRaw {
    id: *const c_char,
    name: *const c_char,
    language: *const c_char,
    gender: *const c_char,
    sample_rate: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OratorPlaybackMarkRaw {
    start_byte: usize,
    end_byte: usize,
    sample_offset: usize,
}

unsafe extern "C" {
    fn orator_open(out_orator: *mut *mut OratorRaw) -> c_int;
    fn orator_close(synth: *mut OratorRaw);
    fn orator_sample_rate(synth: *const OratorRaw) -> u32;

    fn orator_voice_count(synth: *const OratorRaw) -> usize;
    fn orator_voice_info(
        synth: *const OratorRaw,
        index: usize,
        out_info: *mut OratorVoiceInfoRaw,
    ) -> c_int;
    fn orator_get_voice(synth: *const OratorRaw, out_info: *mut OratorVoiceInfoRaw) -> c_int;
    fn orator_set_voice(synth: *mut OratorRaw, voice_id: *const c_char) -> c_int;

    fn orator_get_params(synth: *const OratorRaw, out_params: *mut OratorParamsRaw) -> c_int;
    fn orator_set_params(synth: *mut OratorRaw, params: *const OratorParamsRaw) -> c_int;
    fn orator_rate_bounds(out_min: *mut f32, out_normal: *mut f32, out_max: *mut f32);
    fn orator_pitch_bounds(out_min: *mut f32, out_normal: *mut f32, out_max: *mut f32);
    fn orator_volume_bounds(out_min: *mut f32, out_normal: *mut f32, out_max: *mut f32);

    fn orator_synthesize(
        synth: *mut OratorRaw,
        text: *const c_char,
        params: *const OratorParamsRaw,
        out_pcm: *mut *mut i16,
        out_samples: *mut usize,
    ) -> c_int;
    fn orator_free_pcm(pcm: *mut i16);

    fn orator_stream_start_indexed(
        synth: *mut OratorRaw,
        text: *const c_char,
        params: *const OratorParamsRaw,
        out_stream: *mut *mut OratorStreamRaw,
    ) -> c_int;
    fn orator_stream_next(
        stream: *mut OratorStreamRaw,
        buf: *mut i16,
        max_samples: usize,
        out_samples: *mut usize,
    ) -> c_int;
    fn orator_stream_marks(
        stream: *const OratorStreamRaw,
        out_count: *mut usize,
    ) -> *const OratorPlaybackMarkRaw;
    fn orator_stream_cancel(stream: *mut OratorStreamRaw);
    fn orator_stream_close(stream: *mut OratorStreamRaw);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Params {
    pub(super) rate: f32,
    pub(super) pitch: f32,
    pub(super) volume: f32,
}

impl From<OratorParamsRaw> for Params {
    fn from(raw: OratorParamsRaw) -> Self {
        Self {
            rate: raw.rate,
            pitch: raw.pitch,
            volume: raw.volume,
        }
    }
}

impl From<Params> for OratorParamsRaw {
    fn from(params: Params) -> Self {
        Self {
            rate: params.rate,
            pitch: params.pitch,
            volume: params.volume,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Bounds {
    pub(super) min: f32,
    pub(super) normal: f32,
    pub(super) max: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PlaybackMark {
    pub(super) start_byte: usize,
    pub(super) end_byte: usize,
    pub(super) sample_offset: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StreamChunk {
    Samples(usize),
    Eof,
    Cancelled,
}

struct OwnedOrator {
    raw: NonNull<OratorRaw>,
}

// SAFETY: Each `orator_t` handle owns independent heap state and has no thread affinity.
// Mutable operations are serialized through `&mut OratorHandle`, and `orator_close` only
// runs in `Drop` once both the `OratorHandle` and every `OratorStream` referencing it
// have been dropped.
unsafe impl Send for OwnedOrator {}
// SAFETY: `OwnedOrator` is only shared with `OratorStream` to keep the underlying engine
// allocation alive until all streams close; Rust code never calls mutating C APIs on
// `&OwnedOrator` concurrently.
unsafe impl Sync for OwnedOrator {}

impl Drop for OwnedOrator {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was created by `orator_open` and all streams referencing it
        // have already closed before the last `Arc<OwnedOrator>` drops.
        unsafe { orator_close(self.raw.as_ptr()) };
    }
}

pub(super) struct OratorHandle {
    owner: Arc<OwnedOrator>,
}

impl OratorHandle {
    pub(super) fn open() -> Result<Self, Error> {
        let mut raw = ptr::null_mut();
        // SAFETY: `raw` is a valid aligned out-pointer for `orator_open`.
        let status = unsafe { orator_open(&raw mut raw) };
        if status != ORATOR_OK {
            return Err(Error::OperationFailed("open Orator synthesizer"));
        }
        let raw = NonNull::new(raw).ok_or(Error::OperationFailed("open Orator synthesizer"))?;
        Ok(Self {
            owner: Arc::new(OwnedOrator { raw }),
        })
    }

    fn as_ptr(&self) -> *mut OratorRaw {
        self.owner.raw.as_ptr()
    }

    pub(super) fn sample_rate(&self) -> u32 {
        // SAFETY: `self.as_ptr()` is a live `orator_t` handle.
        unsafe { orator_sample_rate(self.as_ptr()) }
    }

    pub(super) fn rate_bounds() -> Bounds {
        let (mut min, mut normal, mut max) = (0.0, 0.0, 0.0);
        // SAFETY: All three out-pointers are valid and aligned.
        unsafe { orator_rate_bounds(&raw mut min, &raw mut normal, &raw mut max) };
        Bounds { min, normal, max }
    }

    pub(super) fn pitch_bounds() -> Bounds {
        let (mut min, mut normal, mut max) = (0.0, 0.0, 0.0);
        // SAFETY: All three out-pointers are valid and aligned.
        unsafe { orator_pitch_bounds(&raw mut min, &raw mut normal, &raw mut max) };
        Bounds { min, normal, max }
    }

    pub(super) fn volume_bounds() -> Bounds {
        let (mut min, mut normal, mut max) = (0.0, 0.0, 0.0);
        // SAFETY: All three out-pointers are valid and aligned.
        unsafe { orator_volume_bounds(&raw mut min, &raw mut normal, &raw mut max) };
        Bounds { min, normal, max }
    }

    pub(super) fn get_params(&self) -> Result<Params, Error> {
        let mut raw = OratorParamsRaw {
            rate: 1.0,
            pitch: 1.0,
            volume: 1.0,
        };
        // SAFETY: `self.as_ptr()` is live and `raw` is a valid out-pointer.
        let status = unsafe { orator_get_params(self.as_ptr(), &raw mut raw) };
        if status != ORATOR_OK {
            return Err(Error::OperationFailed("read Orator parameters"));
        }
        Ok(raw.into())
    }

    pub(super) fn set_params(&mut self, params: Params) -> Result<(), Error> {
        let raw = OratorParamsRaw::from(params);
        // SAFETY: `self.as_ptr()` is exclusively borrowed and `raw` is valid for the call.
        let status = unsafe { orator_set_params(self.as_ptr(), &raw const raw) };
        if status != ORATOR_OK {
            return Err(Error::OperationFailed("set Orator parameters"));
        }
        Ok(())
    }

    pub(super) fn voices(&self) -> Result<Vec<Voice>, Error> {
        // SAFETY: `self.as_ptr()` is live.
        let count = unsafe { orator_voice_count(self.as_ptr()) };
        let mut voices = Vec::with_capacity(count);
        for index in 0..count {
            let mut info = empty_voice_info();
            // SAFETY: `self.as_ptr()` is live and `info` is a valid out-pointer.
            let status = unsafe { orator_voice_info(self.as_ptr(), index, &raw mut info) };
            if status != ORATOR_OK {
                return Err(Error::OperationFailed("list Orator voices"));
            }
            // SAFETY: Pointers inside `info` reference static strings owned by the library.
            voices.push(unsafe { voice_from_raw(info)? });
        }
        Ok(voices)
    }

    pub(super) fn voice(&self) -> Result<Option<Voice>, Error> {
        let mut info = empty_voice_info();
        // SAFETY: `self.as_ptr()` is live and `info` is a valid out-pointer.
        let status = unsafe { orator_get_voice(self.as_ptr(), &raw mut info) };
        if status != ORATOR_OK {
            return Err(Error::OperationFailed("read Orator voice"));
        }
        // SAFETY: Pointers inside `info` reference static strings owned by the library.
        Ok(Some(unsafe { voice_from_raw(info)? }))
    }

    pub(super) fn set_voice(&mut self, voice_id: &str) -> Result<(), Error> {
        let Ok(c_id) = CString::new(voice_id) else {
            return Err(Error::VoiceNotFound(voice_id.to_owned()));
        };
        // SAFETY: `self.as_ptr()` is exclusively borrowed and `c_id` is NUL-terminated.
        let status = unsafe { orator_set_voice(self.as_ptr(), c_id.as_ptr()) };
        match status {
            ORATOR_OK => Ok(()),
            ORATOR_ERR_VOICE_NOT_FOUND => Err(Error::VoiceNotFound(voice_id.to_owned())),
            _ => Err(Error::OperationFailed("set Orator voice")),
        }
    }

    pub(super) fn synthesize(
        &mut self,
        text: &str,
        params: Option<Params>,
    ) -> Result<Vec<i16>, Error> {
        let c_text = sanitize_c_string(text);
        let raw_params = params.map(OratorParamsRaw::from);
        let params_ptr = raw_params.as_ref().map_or(ptr::null(), ptr::from_ref);
        let mut pcm_ptr = ptr::null_mut();
        let mut samples = 0usize;
        // SAFETY: `self.as_ptr()` is exclusively borrowed; `c_text`, `params_ptr`, and out-pointers
        // remain valid for the duration of the call.
        let status = unsafe {
            orator_synthesize(
                self.as_ptr(),
                c_text.as_ptr(),
                params_ptr,
                &raw mut pcm_ptr,
                &raw mut samples,
            )
        };
        if status != ORATOR_OK {
            return Err(Error::OperationFailed("synthesize Orator speech"));
        }
        let guard = PcmAllocation(pcm_ptr);
        if samples == 0 || guard.0.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: `orator_synthesize` succeeded and returned `samples` valid `i16` values.
        let pcm = unsafe { slice::from_raw_parts(guard.0, samples) }.to_vec();
        Ok(pcm)
    }

    pub(super) fn start_stream_indexed(
        &mut self,
        text: &str,
        params: Option<Params>,
    ) -> Result<OratorStream, Error> {
        let c_text = sanitize_c_string(text);
        let raw_params = params.map(OratorParamsRaw::from);
        let params_ptr = raw_params.as_ref().map_or(ptr::null(), ptr::from_ref);
        let mut stream = ptr::null_mut();
        // SAFETY: `self.as_ptr()` is exclusively borrowed; `c_text` and `params_ptr` are valid for the call.
        let status = unsafe {
            orator_stream_start_indexed(self.as_ptr(), c_text.as_ptr(), params_ptr, &raw mut stream)
        };
        if status != ORATOR_OK {
            return Err(Error::OperationFailed("start Orator stream"));
        }
        let raw = NonNull::new(stream).ok_or(Error::OperationFailed("start Orator stream"))?;
        Ok(OratorStream {
            slot: Arc::new(RwLock::new(Some(RawStreamPtr(raw)))),
            _owner: Arc::clone(&self.owner),
        })
    }
}

struct PcmAllocation(*mut i16);

impl Drop for PcmAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `orator_synthesize` and is freed once here.
            unsafe { orator_free_pcm(self.0) };
        }
    }
}

struct RawStreamPtr(NonNull<OratorStreamRaw>);

// SAFETY: `orator_stream_t` has no thread affinity; `next` is called only by the owning
// `OratorStream` (`&mut self`), `cancel` performs an atomic release store, and `close` takes the
// exclusive write lock before freeing the stream.
unsafe impl Send for RawStreamPtr {}
// SAFETY: Shared references only invoke `orator_stream_cancel` (atomic store) while the write
// lock guards `orator_stream_close`.
unsafe impl Sync for RawStreamPtr {}

#[derive(Clone)]
pub(super) struct StreamCancelHandle {
    slot: Arc<RwLock<Option<RawStreamPtr>>>,
}

impl StreamCancelHandle {
    pub(super) fn cancel(&self) {
        let guard = self.slot.read();
        if let Some(stream) = guard.as_ref() {
            // SAFETY: The read lock keeps `stream` alive while `orator_stream_cancel` performs
            // an atomic cancellation store.
            unsafe { orator_stream_cancel(stream.0.as_ptr()) };
        }
    }
}

pub(super) struct OratorStream {
    slot: Arc<RwLock<Option<RawStreamPtr>>>,
    /// Keeps the parent `orator_t` engine alive until after `Drop` closes `slot`.
    _owner: Arc<OwnedOrator>,
}

impl OratorStream {
    pub(super) fn cancel_handle(&self) -> StreamCancelHandle {
        StreamCancelHandle {
            slot: Arc::clone(&self.slot),
        }
    }

    pub(super) fn next_chunk(
        &mut self,
        buf: &mut [i16],
        marks_out: &mut Vec<PlaybackMark>,
    ) -> Result<StreamChunk, Error> {
        if buf.is_empty() {
            return Err(Error::OperationFailed("read empty Orator stream buffer"));
        }
        let guard = self.slot.read();
        let Some(stream) = guard.as_ref() else {
            return Ok(StreamChunk::Cancelled);
        };
        let mut got = 0usize;
        // SAFETY: `&mut self` serializes all `orator_stream_next` / `orator_stream_marks` calls;
        // the read lock prevents `Drop` from freeing the stream concurrently while allowing
        // lock-free `orator_stream_cancel` calls from another thread.
        let status = unsafe {
            orator_stream_next(stream.0.as_ptr(), buf.as_mut_ptr(), buf.len(), &raw mut got)
        };
        match status {
            ORATOR_OK => {
                if got > buf.len() {
                    return Err(Error::UnexpectedResponse);
                }
                let mut mark_count = 0usize;
                // SAFETY: `stream` is still alive and holds `pull_marks` from the `next` call above.
                let marks_ptr =
                    unsafe { orator_stream_marks(stream.0.as_ptr(), &raw mut mark_count) };
                if mark_count > 0 && !marks_ptr.is_null() {
                    // SAFETY: `orator_stream_marks` returned `mark_count` initialized entries.
                    let raw_marks = unsafe { slice::from_raw_parts(marks_ptr, mark_count) };
                    marks_out.extend(raw_marks.iter().map(|mark| PlaybackMark {
                        start_byte: mark.start_byte,
                        end_byte: mark.end_byte,
                        sample_offset: mark.sample_offset,
                    }));
                }
                Ok(StreamChunk::Samples(got))
            }
            ORATOR_EOF => Ok(StreamChunk::Eof),
            ORATOR_ERR_CANCELLED => Ok(StreamChunk::Cancelled),
            _ => Err(Error::OperationFailed("stream Orator speech")),
        }
    }
}

impl Drop for OratorStream {
    fn drop(&mut self) {
        let mut guard = self.slot.write();
        if let Some(stream) = guard.take() {
            // SAFETY: Write lock ensures no concurrent `next` or `cancel` holds a pointer.
            unsafe { orator_stream_close(stream.0.as_ptr()) };
        }
    }
}

/// Replaces interior NUL bytes with ASCII spaces so every UTF-8 byte offset in
/// the original text maps 1:1 to Orator's C-string input.
fn sanitize_c_string(text: &str) -> CString {
    if !text.as_bytes().contains(&0) {
        return CString::new(text).expect("checked for interior NUL bytes");
    }
    let bytes: Vec<u8> = text
        .as_bytes()
        .iter()
        .map(|&byte| if byte == 0 { b' ' } else { byte })
        .collect();
    CString::new(bytes).expect("all interior NUL bytes replaced")
}

fn empty_voice_info() -> OratorVoiceInfoRaw {
    OratorVoiceInfoRaw {
        id: ptr::null(),
        name: ptr::null(),
        language: ptr::null(),
        gender: ptr::null(),
        sample_rate: 0,
    }
}

/// # Safety
/// Non-null string pointers in `raw` must point to valid NUL-terminated C strings.
unsafe fn voice_from_raw(raw: OratorVoiceInfoRaw) -> Result<Voice, Error> {
    if raw.id.is_null() || raw.name.is_null() || raw.language.is_null() {
        return Err(Error::UnexpectedResponse);
    }
    // SAFETY: Caller guarantees non-null pointers are valid NUL-terminated C strings.
    let id = unsafe { CStr::from_ptr(raw.id) }
        .to_str()
        .map_err(|_| Error::UnexpectedResponse)?
        .to_owned();
    // SAFETY: Same guarantee as above.
    let name = unsafe { CStr::from_ptr(raw.name) }
        .to_str()
        .map_err(|_| Error::UnexpectedResponse)?
        .to_owned();
    // SAFETY: Same guarantee as above.
    let language_str = unsafe { CStr::from_ptr(raw.language) }
        .to_str()
        .map_err(|_| Error::UnexpectedResponse)?;
    let language =
        LanguageTag::parse(language_str.to_owned()).map_err(|_| Error::UnexpectedResponse)?;
    let gender = if raw.gender.is_null() {
        None
    } else {
        // SAFETY: Same guarantee as above.
        match unsafe { CStr::from_ptr(raw.gender) }.to_str() {
            Ok("male") => Some(Gender::Male),
            Ok("female") => Some(Gender::Female),
            _ => None,
        }
    };
    Ok(Voice {
        id,
        name,
        gender,
        language,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_enumerates_voices_and_synthesizes_deterministically() {
        let mut handle = OratorHandle::open().expect("open Orator");
        assert_eq!(handle.sample_rate(), 24_000);

        let voices = handle.voices().expect("list voices");
        assert!(!voices.is_empty(), "Orator must expose at least one voice");
        assert_eq!(voices[0].id(), "cedar");
        assert_eq!(voices[0].name(), "Cedar");
        assert_eq!(voices[0].language().as_str(), "en-US");
        assert_eq!(voices[0].gender(), Some(Gender::Male));

        let current = handle.voice().expect("current voice").expect("has voice");
        assert_eq!(current.id(), "cedar");
        handle.set_voice("cedar").expect("select cedar");
        assert!(matches!(
            handle.set_voice("missing"),
            Err(Error::VoiceNotFound(id)) if id == "missing"
        ));

        let first = handle
            .synthesize("Neutral sample.", None)
            .expect("first synthesis");
        let second = handle
            .synthesize("Neutral sample.", None)
            .expect("second synthesis");
        assert!(first.len() > 2_000);
        assert_eq!(first, second);
    }

    #[test]
    fn bounds_and_params_round_trip() {
        let rate = OratorHandle::rate_bounds();
        assert!((rate.min - 0.5).abs() < f32::EPSILON);
        assert!((rate.normal - 1.0).abs() < f32::EPSILON);
        assert!((rate.max - 6.0).abs() < f32::EPSILON);

        let pitch = OratorHandle::pitch_bounds();
        assert!((pitch.min - 0.5).abs() < f32::EPSILON);
        assert!((pitch.normal - 1.0).abs() < f32::EPSILON);
        assert!((pitch.max - 2.0).abs() < f32::EPSILON);

        let volume = OratorHandle::volume_bounds();
        assert!(volume.min.abs() < f32::EPSILON);
        assert!((volume.normal - 1.0).abs() < f32::EPSILON);
        assert!((volume.max - 2.0).abs() < f32::EPSILON);

        let mut handle = OratorHandle::open().expect("open Orator");
        let custom = Params {
            rate: 2.0,
            pitch: 1.25,
            volume: 0.75,
        };
        handle.set_params(custom).expect("set params");
        let read_back = handle.get_params().expect("get params");
        assert!((read_back.rate - custom.rate).abs() < 1e-5);
        assert!((read_back.pitch - custom.pitch).abs() < 1e-5);
        assert!((read_back.volume - custom.volume).abs() < 1e-5);
    }

    #[test]
    fn indexed_stream_reports_utf8_word_marks_and_respects_cancel() {
        let mut handle = OratorHandle::open().expect("open Orator");
        let text = "Alpha beta gamma delta.";
        let mut stream = handle
            .start_stream_indexed(text, None)
            .expect("start indexed stream");
        let mut buf = [0i16; 1024];
        let mut marks = Vec::new();
        let mut total_samples = 0usize;
        loop {
            match stream.next_chunk(&mut buf, &mut marks).expect("next chunk") {
                StreamChunk::Samples(n) => total_samples += n,
                StreamChunk::Eof => break,
                StreamChunk::Cancelled => panic!("unexpected cancel"),
            }
        }
        assert!(total_samples > 2_000);
        assert!(marks.len() >= 4);
        let mut last_offset = 0;
        for mark in &marks {
            assert!(mark.start_byte < mark.end_byte);
            assert!(mark.end_byte <= text.len());
            assert!(text.is_char_boundary(mark.start_byte));
            assert!(text.is_char_boundary(mark.end_byte));
            assert!(mark.sample_offset >= last_offset);
            last_offset = mark.sample_offset;
        }

        let mut cancelled = handle
            .start_stream_indexed(text, None)
            .expect("start cancellable stream");
        cancelled.cancel_handle().cancel();
        let mut empty_marks = Vec::new();
        assert_eq!(
            cancelled
                .next_chunk(&mut buf, &mut empty_marks)
                .expect("cancelled chunk"),
            StreamChunk::Cancelled
        );
        assert_eq!(empty_marks, []);
    }

    #[test]
    fn sanitize_preserves_utf8_byte_offsets_across_embedded_nul() {
        let sanitized = sanitize_c_string("ab\0cd");
        assert_eq!(sanitized.as_bytes(), b"ab cd");
    }
}
