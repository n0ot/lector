//! Lector-owned safe boundary for the pinned official `libghostty-vt` C ABI.
//!
//! This crate deliberately exposes only APIs that Lector uses and verifies.
//! Raw declarations and all `unsafe` calls remain private to this crate.

#![deny(unsafe_op_in_unsafe_fn)]

mod effects;
mod ffi;
mod handles;
mod observer;
mod row_pool;
mod snapshot;
mod terminal;
#[cfg(test)]
mod tests;

pub use handles::TrackedGridRef;
pub use snapshot::{
    CellSnapshot, ClipboardContentSnapshot, ClipboardLocationSnapshot, ColorSnapshot,
    CursorShapeSnapshot, CursorSnapshot, DiagnosticSnapshot, EffectSnapshot,
    KittyImageFormatSnapshot, KittyImagePlacementSnapshot, LinearOutputEffectSnapshot,
    LinearOutputReportSnapshot, ModesSnapshot, MouseEncoding, MouseProtocol, OperationSnapshot,
    PrintBoundarySnapshot, PrintedRunSnapshot, ProgramStatusUpdate, ProgressSnapshot,
    ProgressStateSnapshot, QuerySnapshot, RenderDamageSnapshot, RowSnapshot, SemanticKindSnapshot,
    SemanticMarkSnapshot, StyleSnapshot, TerminalColorScheme, TerminalDefaultColor,
    TerminalProfile, TerminalSnapshot, UnderlineSnapshot, UpdateSnapshot,
};
pub use terminal::Terminal;

use handles::{RenderStateHandle, RowCellsHandle, RowIteratorHandle, TerminalHandle};
use std::{ffi::c_void, fmt, mem::MaybeUninit};

/// An error reported by the Ghostty C ABI or by validation at the Rust boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    OutOfMemory,
    InvalidValue,
    OutOfSpace,
    NoValue,
    IoError,
    LimitExceeded,
    Rejected,
    Unsupported,
    UnknownResult(i32),
    NullHandle,
    NullString,
    InvalidUtf8,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "libghostty-vt error: {self:?}")
    }
}

impl std::error::Error for Error {}

/// The optimization mode recorded by the linked Ghostty archive.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptimizeMode {
    Debug = 0,
    ReleaseSafe = 1,
    ReleaseSmall = 2,
    ReleaseFast = 3,
}

impl TryFrom<i32> for OptimizeMode {
    type Error = Error;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Debug),
            1 => Ok(Self::ReleaseSafe),
            2 => Ok(Self::ReleaseSmall),
            3 => Ok(Self::ReleaseFast),
            _ => Err(Error::InvalidValue),
        }
    }
}

/// Compile-time information reported by the linked official Ghostty archive.
pub mod build_info {
    use super::{Error, OptimizeMode, ffi, query, query_string};

    pub fn supports_simd() -> Result<bool, Error> {
        query(ffi::BUILD_INFO_SIMD)
    }

    pub fn supports_kitty_graphics() -> Result<bool, Error> {
        query(ffi::BUILD_INFO_KITTY_GRAPHICS)
    }

    pub fn supports_tmux_control_mode() -> Result<bool, Error> {
        query(ffi::BUILD_INFO_TMUX_CONTROL_MODE)
    }

    pub fn optimize_mode() -> Result<OptimizeMode, Error> {
        query::<i32>(ffi::BUILD_INFO_OPTIMIZE)?.try_into()
    }

    pub fn version_string() -> Result<&'static str, Error> {
        query_string(ffi::BUILD_INFO_VERSION_STRING)
    }

    pub fn major_version() -> Result<usize, Error> {
        query(ffi::BUILD_INFO_VERSION_MAJOR)
    }

    pub fn minor_version() -> Result<usize, Error> {
        query(ffi::BUILD_INFO_VERSION_MINOR)
    }

    pub fn patch_version() -> Result<usize, Error> {
        query(ffi::BUILD_INFO_VERSION_PATCH)
    }

    pub fn pre_version() -> Result<&'static str, Error> {
        query_string(ffi::BUILD_INFO_VERSION_PRE)
    }

    pub fn build_version() -> Result<&'static str, Error> {
        query_string(ffi::BUILD_INFO_VERSION_BUILD)
    }
}

fn query<T>(tag: ffi::BuildInfo) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: Every caller is private to this crate and pairs each official
    // build-info tag with the output type documented by Ghostty's C header.
    let result = unsafe { ffi::ghostty_build_info(tag, value.as_mut_ptr().cast()) };
    result_from_code(result)?;
    // SAFETY: Ghostty promises to initialize the correctly typed output after
    // returning SUCCESS.
    Ok(unsafe { value.assume_init() })
}

fn query_string(tag: ffi::BuildInfo) -> Result<&'static str, Error> {
    let value = query::<ffi::GhosttyString>(tag)?;
    if value.len == 0 {
        return Ok("");
    }
    if value.ptr.is_null() {
        return Err(Error::NullString);
    }
    // SAFETY: Ghostty documents build-info strings as immutable for the
    // process lifetime. Non-empty strings were checked for a non-null pointer.
    let bytes = unsafe { std::slice::from_raw_parts(value.ptr, value.len) };
    std::str::from_utf8(bytes).map_err(|_| Error::InvalidUtf8)
}

pub(crate) fn result_from_code(code: ffi::ResultCode) -> Result<(), Error> {
    match code {
        ffi::SUCCESS => Ok(()),
        ffi::OUT_OF_MEMORY => Err(Error::OutOfMemory),
        ffi::INVALID_VALUE => Err(Error::InvalidValue),
        ffi::OUT_OF_SPACE => Err(Error::OutOfSpace),
        ffi::NO_VALUE => Err(Error::NoValue),
        ffi::IO_ERROR => Err(Error::IoError),
        ffi::LIMIT_EXCEEDED => Err(Error::LimitExceeded),
        ffi::REJECTED => Err(Error::Rejected),
        ffi::UNSUPPORTED => Err(Error::Unsupported),
        other => Err(Error::UnknownResult(other)),
    }
}

const _: () = {
    assert!(std::mem::size_of::<ffi::ResultCode>() == std::mem::size_of::<i32>());
    assert!(std::mem::size_of::<ffi::BuildInfo>() == std::mem::size_of::<i32>());
    assert!(std::mem::size_of::<ffi::GhosttyString>() == 2 * std::mem::size_of::<usize>());
    assert!(std::mem::align_of::<ffi::GhosttyString>() == std::mem::align_of::<usize>());
    assert!(std::mem::offset_of!(ffi::GhosttyString, ptr) == 0);
    assert!(std::mem::offset_of!(ffi::GhosttyString, len) == std::mem::size_of::<usize>());
    assert!(std::mem::size_of::<ffi::GhosttyBuffer>() == 3 * std::mem::size_of::<usize>());
    assert!(std::mem::offset_of!(ffi::GhosttyBuffer, ptr) == 0);
    assert!(std::mem::offset_of!(ffi::GhosttyBuffer, cap) == std::mem::size_of::<usize>());
    assert!(std::mem::offset_of!(ffi::GhosttyBuffer, len) == 2 * std::mem::size_of::<usize>());
    assert!(std::mem::size_of::<OptimizeMode>() == std::mem::size_of::<i32>());
    assert!(std::mem::size_of::<ffi::Cell>() == std::mem::size_of::<u64>());
    assert!(std::mem::size_of::<ffi::Row>() == std::mem::size_of::<u64>());
    assert!(std::mem::size_of::<ffi::Mode>() == std::mem::size_of::<u16>());
    assert!(std::mem::size_of::<ffi::TerminalModeConfig>() == 4);
    assert!(std::mem::offset_of!(ffi::TerminalModeConfig, mode) == 0);
    assert!(std::mem::offset_of!(ffi::TerminalModeConfig, value) == 2);
    assert!(std::mem::size_of::<ffi::Allocator>() == 2 * std::mem::size_of::<usize>());
    assert!(std::mem::offset_of!(ffi::Allocator, ctx) == 0);
    assert!(std::mem::offset_of!(ffi::Allocator, vtable) == std::mem::size_of::<usize>());
    assert!(std::mem::size_of::<ffi::PointCoordinate>() == 8);
    assert!(std::mem::offset_of!(ffi::PointCoordinate, x) == 0);
    assert!(std::mem::offset_of!(ffi::PointCoordinate, y) == 4);
    assert!(std::mem::size_of::<ffi::PointValue>() == 16);
    assert!(std::mem::offset_of!(ffi::Point, tag) == 0);
    assert!(std::mem::offset_of!(ffi::GridRef, node) == 0);
    assert!(std::mem::size_of::<ffi::ColorRgb>() == 3);
    assert!(std::mem::size_of::<ffi::StyleColorValue>() == 3);
    assert!(std::mem::offset_of!(ffi::Style, fg_color) == 0);
    if std::mem::size_of::<usize>() == 8 {
        assert!(std::mem::size_of::<ffi::Point>() == 24);
        assert!(std::mem::offset_of!(ffi::Point, value) == 8);
        assert!(std::mem::size_of::<ffi::GridRef>() == 16);
        assert!(std::mem::size_of::<ffi::StyleColor>() == 4);
        assert!(std::mem::size_of::<ffi::Style>() == 16);
    }
};

/// Exercises each allocation-returning handle constructor with an allocator
/// that always fails. This is public only so Lector's cross-crate integration
/// test can verify the private FFI boundary.
#[doc(hidden)]
pub fn allocation_failure_probe() -> Result<(), Error> {
    let allocator = ffi::Allocator {
        ctx: std::ptr::null_mut(),
        vtable: &FAILING_VTABLE,
    };
    let allocator = &allocator as *const ffi::Allocator;
    let results = [
        TerminalHandle::new_with_allocator(2, 2, allocator).map(|_| ()),
        RenderStateHandle::new_with_allocator(allocator).map(|_| ()),
        RowIteratorHandle::new_with_allocator(allocator).map(|_| ()),
        RowCellsHandle::new_with_allocator(allocator).map(|_| ()),
    ];
    if results
        .into_iter()
        .all(|result| result == Err(Error::OutOfMemory))
    {
        Ok(())
    } else {
        Err(Error::InvalidValue)
    }
}

unsafe extern "C" fn fail_alloc(
    _context: *mut c_void,
    _length: usize,
    _alignment: u8,
    _return_address: usize,
) -> *mut c_void {
    std::ptr::null_mut()
}

unsafe extern "C" fn fail_resize(
    _context: *mut c_void,
    _memory: *mut c_void,
    _memory_length: usize,
    _alignment: u8,
    _new_length: usize,
    _return_address: usize,
) -> bool {
    false
}

unsafe extern "C" fn fail_remap(
    _context: *mut c_void,
    _memory: *mut c_void,
    _memory_length: usize,
    _alignment: u8,
    _new_length: usize,
    _return_address: usize,
) -> *mut c_void {
    std::ptr::null_mut()
}

unsafe extern "C" fn no_op_free(
    _context: *mut c_void,
    _memory: *mut c_void,
    _memory_length: usize,
    _alignment: u8,
    _return_address: usize,
) {
}

static FAILING_VTABLE: ffi::AllocatorVtable = ffi::AllocatorVtable {
    alloc: fail_alloc,
    resize: fail_resize,
    remap: fail_remap,
    free: no_op_free,
};
