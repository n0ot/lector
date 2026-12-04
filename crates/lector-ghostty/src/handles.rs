#![deny(unsafe_op_in_unsafe_fn)]

use crate::row_pool::{compact_utf8_grapheme, grapheme_from_codepoints};
use crate::snapshot::{
    CellSnapshot, ColorSnapshot, ModesSnapshot, MouseEncoding, MouseProtocol, StyleSnapshot,
    UnderlineSnapshot,
};
use crate::{Error, ffi, result_from_code};
use std::{borrow::Cow, ffi::c_void, marker::PhantomData, mem::MaybeUninit, ptr::NonNull, rc::Rc};

pub(crate) struct TerminalHandle(NonNull<c_void>);

impl TerminalHandle {
    pub(crate) fn new(rows: u16, cols: u16) -> Result<Self, Error> {
        Self::new_with_allocator(rows, cols, std::ptr::null())
    }

    pub(crate) fn new_with_allocator(
        rows: u16,
        cols: u16,
        allocator: *const ffi::Allocator,
    ) -> Result<Self, Error> {
        if rows == 0 || cols == 0 {
            return Err(Error::InvalidValue);
        }
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` points to writable storage, dimensions were
        // validated, and the private caller supplies either null or a valid
        // allocator for the duration of this synchronous call.
        let result = unsafe { ffi::ghostty_terminal_new(allocator, &mut handle, cols, rows) };
        if let Err(error) = result_from_code(result) {
            debug_assert!(handle.is_null(), "Ghostty returned a handle after an error");
            return Err(error);
        }
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    pub(crate) fn as_ptr(&self) -> ffi::Terminal {
        self.0.as_ptr()
    }

    pub(crate) fn from_raw(handle: ffi::Terminal) -> Result<Self, Error> {
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    pub(crate) fn set_scrollback_capacity(&self, capacity: usize) -> Result<(), Error> {
        // The C terminal starts with Ghostty's small byte limit. It can prune
        // a complete page long before the independent line limit, leaving
        // fewer rows than Lector's contract. Remove it and bound retention by
        // the physical line limit below instead.
        let unlimited = usize::MAX;
        // SAFETY: the handle is valid and Ghostty synchronously copies the
        // documented size_t option from this pointer.
        result_from_code(unsafe {
            ffi::ghostty_terminal_set(
                self.as_ptr(),
                ffi::TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&unlimited as *const usize).cast(),
            )
        })?;
        // SAFETY: the handle is valid and Ghostty synchronously copies the
        // documented size_t option from this pointer.
        result_from_code(unsafe {
            ffi::ghostty_terminal_set(
                self.as_ptr(),
                ffi::TERMINAL_OPT_SCROLLBACK_MAX_LINES,
                (&capacity as *const usize).cast(),
            )
        })
    }

    pub(crate) fn set_option(
        &self,
        option: ffi::TerminalOption,
        value: *const c_void,
    ) -> Result<(), Error> {
        // SAFETY: the handle is valid. Each caller supplies the pointer type
        // documented for the selected option, and Ghostty consumes it
        // synchronously except for userdata and function pointers whose
        // lifetimes are tied to the owning `Terminal`.
        result_from_code(unsafe { ffi::ghostty_terminal_set(self.as_ptr(), option, value) })
    }

    pub(crate) fn set_mode(&self, mode: ffi::Mode, value: bool) -> Result<(), Error> {
        let config = ffi::TerminalModeConfig { mode, value };
        self.set_option(
            ffi::TERMINAL_OPT_MODE,
            (&config as *const ffi::TerminalModeConfig).cast(),
        )
    }

    pub(crate) fn resize(
        &self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<(), Error> {
        // SAFETY: the terminal handle is valid and dimensions were validated
        // by the caller.
        let result = unsafe {
            ffi::ghostty_terminal_resize(self.as_ptr(), cols, rows, cell_width_px, cell_height_px)
        };
        result_from_code(result)
    }

    pub(crate) fn reset(&self) {
        // SAFETY: the terminal handle is valid.
        unsafe { ffi::ghostty_terminal_reset(self.as_ptr()) };
    }

    pub(crate) fn vt_write(&mut self, bytes: &[u8]) {
        // SAFETY: the terminal handle is valid and the borrowed byte slice
        // remains valid for the duration of this synchronous call.
        unsafe { ffi::ghostty_terminal_vt_write(self.as_ptr(), bytes.as_ptr(), bytes.len()) };
    }

    pub(crate) fn cursor_style(&self) -> Result<ffi::Style, Error> {
        let mut style = ffi::Style::init();
        // SAFETY: the terminal is valid and the sized GhosttyStyle output is
        // initialized according to the official C API contract.
        result_from_code(unsafe {
            ffi::ghostty_terminal_get(
                self.as_ptr(),
                ffi::TERMINAL_DATA_CURSOR_STYLE,
                (&mut style as *mut ffi::Style).cast(),
            )
        })?;
        Ok(style)
    }

    pub(crate) fn track_grid_ref(&self, point: ffi::Point) -> Result<TrackedGridRef, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: the terminal and output pointers are valid and callers
        // bounds-check the point in the selected coordinate system.
        result_from_code(unsafe {
            ffi::ghostty_terminal_grid_ref_track(self.as_ptr(), point, &mut handle)
        })?;
        Ok(TrackedGridRef {
            handle: NonNull::new(handle).ok_or(Error::NullHandle)?,
            _thread_bound: PhantomData,
        })
    }
}

impl Drop for TerminalHandle {
    fn drop(&mut self) {
        // SAFETY: this handle was created successfully and is owned here.
        unsafe { ffi::ghostty_terminal_free(self.as_ptr()) };
    }
}

pub(crate) struct KittyPlacementIteratorHandle(NonNull<c_void>);

impl KittyPlacementIteratorHandle {
    pub(crate) fn new() -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: the output points to writable storage and null selects
        // Ghostty's default allocator. A successful result owns the iterator.
        result_from_code(unsafe {
            ffi::ghostty_kitty_graphics_placement_iterator_new(std::ptr::null(), &mut handle)
        })?;
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    pub(crate) fn as_ptr(&self) -> ffi::KittyGraphicsPlacementIterator {
        self.0.as_ptr()
    }

    pub(crate) fn populate(&mut self, graphics: ffi::KittyGraphics) -> Result<(), Error> {
        let mut handle = self.as_ptr();
        // SAFETY: both handles are valid and `handle` is writable storage for
        // the documented pre-allocated iterator query.
        result_from_code(unsafe {
            ffi::ghostty_kitty_graphics_get(
                graphics,
                ffi::KITTY_GRAPHICS_DATA_PLACEMENT_ITERATOR,
                (&mut handle as *mut ffi::KittyGraphicsPlacementIterator).cast(),
            )
        })?;
        self.0 = NonNull::new(handle).ok_or(Error::NullHandle)?;
        Ok(())
    }

    pub(crate) fn next(&mut self) -> bool {
        // SAFETY: the iterator is valid and the terminal remains immutable
        // during traversal.
        unsafe { ffi::ghostty_kitty_graphics_placement_next(self.as_ptr()) }
    }

    pub(crate) fn render_info(
        &self,
        image: ffi::KittyGraphicsImage,
        terminal: &TerminalHandle,
    ) -> Result<ffi::KittyGraphicsPlacementRenderInfo, Error> {
        let mut render = ffi::KittyGraphicsPlacementRenderInfo::init();
        // SAFETY: all handles are valid during this immutable traversal and
        // the sized output struct follows the official header layout.
        result_from_code(unsafe {
            ffi::ghostty_kitty_graphics_placement_render_info(
                self.as_ptr(),
                image,
                terminal.as_ptr(),
                &mut render,
            )
        })?;
        Ok(render)
    }
}

impl Drop for KittyPlacementIteratorHandle {
    fn drop(&mut self) {
        // SAFETY: this iterator is uniquely owned and is independent of the
        // borrowed graphics/image handles it was populated from.
        unsafe { ffi::ghostty_kitty_graphics_placement_iterator_free(self.as_ptr()) };
    }
}

pub(crate) struct SnapshotDecoderHandle(NonNull<c_void>);

impl SnapshotDecoderHandle {
    pub(crate) fn new(bytes: &[u8]) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: Ghostty borrows this non-null byte slice only for the
        // decoder's synchronous lifetime, which remains nested inside the
        // caller that owns `bytes`.
        result_from_code(unsafe {
            ffi::ghostty_snapshot_decoder_new_buf(
                std::ptr::null(),
                &mut handle,
                bytes.as_ptr(),
                bytes.len(),
            )
        })?;
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    pub(crate) fn decode(&self) -> Result<TerminalHandle, Error> {
        let mut terminal = std::ptr::null_mut();
        // SAFETY: the decoder is valid and `terminal` points to writable
        // storage. A successful complete decode transfers terminal ownership
        // to the caller.
        result_from_code(unsafe {
            ffi::ghostty_snapshot_decoder_decode(self.0.as_ptr(), &mut terminal)
        })?;
        TerminalHandle::from_raw(terminal)
    }
}

impl Drop for SnapshotDecoderHandle {
    fn drop(&mut self) {
        // SAFETY: this decoder handle is uniquely owned and may be freed after
        // its one-shot decode completes or fails.
        unsafe { ffi::ghostty_snapshot_decoder_free(self.0.as_ptr()) };
    }
}

pub(crate) struct RenderStateHandle(NonNull<c_void>);

impl RenderStateHandle {
    pub(crate) fn new() -> Result<Self, Error> {
        Self::new_with_allocator(std::ptr::null())
    }

    pub(crate) fn new_with_allocator(allocator: *const ffi::Allocator) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` points to writable storage and the private caller
        // supplies either null or a valid allocator for this call.
        let result = unsafe { ffi::ghostty_render_state_new(allocator, &mut handle) };
        if let Err(error) = result_from_code(result) {
            debug_assert!(handle.is_null(), "Ghostty returned a handle after an error");
            return Err(error);
        }
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    pub(crate) fn as_ptr(&self) -> ffi::RenderState {
        self.0.as_ptr()
    }

    pub(crate) fn update(&mut self, terminal: &TerminalHandle) -> Result<(), Error> {
        // SAFETY: both owned handles are valid and are only accessed from
        // this thread while `&mut self` excludes concurrent mutation.
        result_from_code(unsafe {
            ffi::ghostty_render_state_update(self.as_ptr(), terminal.as_ptr())
        })
    }

    pub(crate) fn set_dirty(&mut self, dirty: ffi::RenderStateDirty) -> Result<(), Error> {
        // SAFETY: the render state is live and the option's documented value
        // type is `GhosttyRenderStateDirty` (a header-checked C enum).
        result_from_code(unsafe {
            ffi::ghostty_render_state_set(
                self.as_ptr(),
                ffi::RENDER_STATE_OPTION_DIRTY,
                (&dirty as *const ffi::RenderStateDirty).cast(),
            )
        })
    }

    pub(crate) fn cells_raw<'a>(
        &'a self,
        row_iterator: &RowIteratorHandle,
        cols: u16,
    ) -> Result<Option<&'a [ffi::Cell]>, Error> {
        let mut view = ffi::CellsView {
            ptr: std::ptr::null(),
            len: 0,
        };
        row_iterator_query_into(
            row_iterator,
            ffi::RENDER_STATE_ROW_DATA_CELLS_RAW,
            &mut view,
        )?;
        if view.ptr.is_null() || view.len != usize::from(cols) {
            return Ok(None);
        }
        // SAFETY: Ghostty documents the view as `len` contiguous raw cells
        // which stay valid until the render state is next updated. The
        // returned slice borrows `&self` (`RenderStateHandle`), preventing
        // `RenderStateHandle::update` while the slice is live.
        Ok(Some(unsafe {
            std::slice::from_raw_parts(view.ptr, view.len)
        }))
    }
}

impl Drop for RenderStateHandle {
    fn drop(&mut self) {
        // SAFETY: this handle was created successfully and is owned here.
        unsafe { ffi::ghostty_render_state_free(self.as_ptr()) };
    }
}

pub(crate) struct RowIteratorHandle(NonNull<c_void>);

impl RowIteratorHandle {
    pub(crate) fn new() -> Result<Self, Error> {
        Self::new_with_allocator(std::ptr::null())
    }

    pub(crate) fn new_with_allocator(allocator: *const ffi::Allocator) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` points to writable storage and the private caller
        // supplies either null or a valid allocator for this call.
        let result = unsafe { ffi::ghostty_render_state_row_iterator_new(allocator, &mut handle) };
        if let Err(error) = result_from_code(result) {
            debug_assert!(handle.is_null(), "Ghostty returned a handle after an error");
            return Err(error);
        }
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    pub(crate) fn as_ptr(&self) -> ffi::RenderStateRowIterator {
        self.0.as_ptr()
    }

    pub(crate) fn next(&mut self) -> bool {
        // SAFETY: the iterator was populated from the current render state
        // and remains valid until its next render-state update.
        unsafe { ffi::ghostty_render_state_row_iterator_next(self.as_ptr()) }
    }

    pub(crate) fn set_dirty(&mut self, dirty: bool) -> Result<(), Error> {
        // SAFETY: the iterator is positioned on the current live row and
        // the option's documented value type is `bool`.
        result_from_code(unsafe {
            ffi::ghostty_render_state_row_set(
                self.as_ptr(),
                ffi::RENDER_STATE_ROW_OPTION_DIRTY,
                (&dirty as *const bool).cast(),
            )
        })
    }
}

impl Drop for RowIteratorHandle {
    fn drop(&mut self) {
        // SAFETY: this handle was created successfully and is owned here.
        unsafe { ffi::ghostty_render_state_row_iterator_free(self.as_ptr()) };
    }
}

pub(crate) struct RowCellsHandle(NonNull<c_void>);

impl RowCellsHandle {
    pub(crate) fn new() -> Result<Self, Error> {
        Self::new_with_allocator(std::ptr::null())
    }

    pub(crate) fn new_with_allocator(allocator: *const ffi::Allocator) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` points to writable storage and the private caller
        // supplies either null or a valid allocator for this call.
        let result = unsafe { ffi::ghostty_render_state_row_cells_new(allocator, &mut handle) };
        if let Err(error) = result_from_code(result) {
            debug_assert!(handle.is_null(), "Ghostty returned a handle after an error");
            return Err(error);
        }
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    pub(crate) fn as_ptr(&self) -> ffi::RenderStateRowCells {
        self.0.as_ptr()
    }

    pub(crate) fn next(&mut self) -> bool {
        // SAFETY: the row-cells iterator was populated for the current
        // render row and has not been invalidated.
        unsafe { ffi::ghostty_render_state_row_cells_next(self.as_ptr()) }
    }
}

impl Drop for RowCellsHandle {
    fn drop(&mut self) {
        // SAFETY: this handle was created successfully and is owned here.
        unsafe { ffi::ghostty_render_state_row_cells_free(self.as_ptr()) };
    }
}

/// A sparse, owned Ghostty anchor that follows a cell through scrolling and
/// resize/reflow. It becomes valueless when Ghostty discards the cell.
pub struct TrackedGridRef {
    handle: NonNull<c_void>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl TrackedGridRef {
    /// Returns this anchor's position in Ghostty's full active screen,
    /// including scrollback, or `None` after its location is discarded.
    pub fn screen_position(&self) -> Result<Option<(usize, u16)>, Error> {
        // SAFETY: the owned tracked handle is valid. Ghostty explicitly
        // permits these queries after the originating terminal is freed.
        if !unsafe { ffi::ghostty_tracked_grid_ref_has_value(self.handle.as_ptr()) } {
            return Ok(None);
        }
        let mut coordinate = ffi::PointCoordinate::default();
        // SAFETY: output is valid writable storage and the tag requests the
        // documented full-screen coordinate system.
        let result = unsafe {
            ffi::ghostty_tracked_grid_ref_point(
                self.handle.as_ptr(),
                ffi::POINT_TAG_SCREEN,
                &mut coordinate,
            )
        };
        if result == ffi::NO_VALUE {
            return Ok(None);
        }
        result_from_code(result)?;
        Ok(Some((coordinate.y as usize, coordinate.x)))
    }
}

impl Drop for TrackedGridRef {
    fn drop(&mut self) {
        // SAFETY: the handle is owned here and Ghostty permits freeing it
        // even after its originating terminal has been freed.
        unsafe { ffi::ghostty_tracked_grid_ref_free(self.handle.as_ptr()) };
    }
}

pub(crate) fn terminal_query<T>(
    handle: &TerminalHandle,
    tag: ffi::TerminalData,
) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: private callers pair each tag with the output type documented
    // by Ghostty, and the owned terminal handle is valid.
    let result =
        unsafe { ffi::ghostty_terminal_get(handle.as_ptr(), tag, value.as_mut_ptr().cast()) };
    result_from_code(result)?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn kitty_graphics_image(
    graphics: ffi::KittyGraphics,
    image_id: u32,
) -> Result<ffi::KittyGraphicsImage, Error> {
    // SAFETY: the graphics handle remains valid while the terminal is
    // immutable. A null result means the placement is malformed.
    let image = unsafe { ffi::ghostty_kitty_graphics_image(graphics, image_id) };
    if image.is_null() {
        Err(Error::NullHandle)
    } else {
        Ok(image)
    }
}

pub(crate) fn kitty_image_pixels(
    image: ffi::KittyGraphicsImage,
    _terminal: &TerminalHandle,
) -> Result<Option<&[u8]>, Error> {
    let pixels = match kitty_image_query::<ffi::GhosttyString>(image, ffi::KITTY_IMAGE_DATA_PIXELS)
    {
        Ok(pixels) => pixels,
        // A placement may exist before all image pixels arrive.
        Err(Error::NoValue) => return Ok(None),
        Err(error) => return Err(error),
    };
    let data_len = pixels.len;
    let data_ptr = pixels.ptr;
    if data_len > 0 && data_ptr.is_null() {
        return Err(Error::NullString);
    }
    if data_len == 0 {
        Ok(Some(&[]))
    } else {
        // SAFETY: Ghostty documents exactly `data_len` decoded bytes
        // borrowed until the terminal mutates. Borrowing `&'a TerminalHandle`
        // prevents mutation while the returned slice is alive.
        Ok(Some(unsafe {
            std::slice::from_raw_parts(data_ptr, data_len)
        }))
    }
}

pub(crate) fn kitty_placement_query<T>(
    iterator: &KittyPlacementIteratorHandle,
    tag: ffi::KittyGraphicsPlacementData,
) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: private callers pair each placement tag with the documented
    // output type and invoke this only while the iterator is positioned.
    result_from_code(unsafe {
        ffi::ghostty_kitty_graphics_placement_get(iterator.as_ptr(), tag, value.as_mut_ptr().cast())
    })?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn kitty_image_query<T>(
    image: ffi::KittyGraphicsImage,
    tag: ffi::KittyGraphicsImageData,
) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: private callers pair each image tag with the documented output
    // type and the borrowed image handle remains valid for this query.
    result_from_code(unsafe {
        ffi::ghostty_kitty_graphics_image_get(image, tag, value.as_mut_ptr().cast())
    })?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn snapshot_bytes(handle: &TerminalHandle) -> Result<Vec<u8>, Error> {
    let mut required = 0usize;
    // SAFETY: this is the documented size query with a null, zero-length
    // destination and valid output counter.
    let first = unsafe {
        ffi::ghostty_snapshot_encode_buf(handle.as_ptr(), std::ptr::null_mut(), 0, &mut required)
    };
    if first != ffi::OUT_OF_SPACE {
        result_from_code(first)?;
    }
    if required == 0 {
        return Err(Error::InvalidValue);
    }
    let mut bytes = vec![0; required];
    let mut written = 0usize;
    // SAFETY: `bytes` owns the writable destination for the duration of this
    // synchronous encode and `written` is valid output storage.
    result_from_code(unsafe {
        ffi::ghostty_snapshot_encode_buf(
            handle.as_ptr(),
            bytes.as_mut_ptr(),
            bytes.len(),
            &mut written,
        )
    })?;
    if written > bytes.len() {
        return Err(Error::OutOfSpace);
    }
    bytes.truncate(written);
    Ok(bytes)
}

pub(crate) fn continuation_bytes(handle: &TerminalHandle) -> Result<Vec<u8>, Error> {
    let configured = terminal_query::<usize>(handle, ffi::TERMINAL_DATA_CONTINUATION_MAX_BYTES)?;
    if configured == 0 {
        return Err(Error::InvalidValue);
    }
    let mut required = 0usize;
    // SAFETY: this is the documented continuation size query.
    let first = unsafe {
        ffi::ghostty_terminal_continuation_buf(
            handle.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut required,
        )
    };
    if first != ffi::OUT_OF_SPACE {
        result_from_code(first)?;
    }
    if required == 0 {
        return Ok(Vec::new());
    }
    let mut bytes = vec![0; required];
    let mut written = 0usize;
    // SAFETY: `bytes` is a writable destination and the terminal is not being
    // mutated concurrently through this shared owning-thread reference.
    result_from_code(unsafe {
        ffi::ghostty_terminal_continuation_buf(
            handle.as_ptr(),
            bytes.as_mut_ptr(),
            bytes.len(),
            &mut written,
        )
    })?;
    if written > bytes.len() {
        return Err(Error::OutOfSpace);
    }
    bytes.truncate(written);
    Ok(bytes)
}

pub(crate) fn terminal_has_continuation(handle: &TerminalHandle) -> Result<bool, Error> {
    let mut required = 0usize;
    // SAFETY: this is the documented size query with a null destination and
    // valid output counter. A nonzero requirement is exactly Ghostty's
    // retained parser continuation.
    let result = unsafe {
        ffi::ghostty_terminal_continuation_buf(
            handle.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut required,
        )
    };
    if result != ffi::OUT_OF_SPACE {
        result_from_code(result)?;
    }
    Ok(required != 0)
}

pub(crate) fn terminal_string(
    handle: &TerminalHandle,
    tag: ffi::TerminalData,
) -> Result<Option<String>, Error> {
    let value = terminal_query::<ffi::GhosttyString>(handle, tag)?;
    if value.len == 0 {
        return Ok(None);
    }
    if value.ptr.is_null() {
        return Err(Error::NullString);
    }
    // SAFETY: this borrowed terminal string remains valid until the next
    // mutation. It is copied before this function returns.
    let bytes = unsafe { std::slice::from_raw_parts(value.ptr, value.len) };
    Ok(Some(
        std::str::from_utf8(bytes)
            .map_err(|_| Error::InvalidUtf8)?
            .to_owned(),
    ))
}

pub(crate) fn terminal_mode(handle: &TerminalHandle, mode: ffi::Mode) -> Result<bool, Error> {
    terminal_mode_raw(handle.as_ptr(), mode)
}

pub(crate) fn terminal_mode_raw(terminal: ffi::Terminal, mode: ffi::Mode) -> Result<bool, Error> {
    let mut config = ffi::TerminalModeConfig { mode, value: false };
    // SAFETY: the handle is valid and the mode query struct matches the
    // frozen GhosttyTerminalModeConfig layout.
    let result = unsafe {
        ffi::ghostty_terminal_get(
            terminal,
            ffi::TERMINAL_DATA_MODE,
            (&mut config as *mut ffi::TerminalModeConfig).cast(),
        )
    };
    result_from_code(result)?;
    Ok(config.value)
}

pub(crate) fn read_modes(handle: &TerminalHandle) -> Result<ModesSnapshot, Error> {
    let x10 = terminal_mode(handle, ffi::MODE_X10_MOUSE)?;
    let normal = terminal_mode(handle, ffi::MODE_NORMAL_MOUSE)?;
    let button = terminal_mode(handle, ffi::MODE_BUTTON_MOUSE)?;
    let any = terminal_mode(handle, ffi::MODE_ANY_MOUSE)?;
    let utf8 = terminal_mode(handle, ffi::MODE_UTF8_MOUSE)?;
    let sgr = terminal_mode(handle, ffi::MODE_SGR_MOUSE)?;
    Ok(ModesSnapshot {
        application_keypad: terminal_mode(handle, ffi::MODE_APPLICATION_KEYPAD)?,
        application_cursor: terminal_mode(handle, ffi::MODE_APPLICATION_CURSOR)?,
        bracketed_paste: terminal_mode(handle, ffi::MODE_BRACKETED_PASTE)?,
        synchronized_output: terminal_mode(handle, ffi::MODE_SYNCHRONIZED_OUTPUT)?,
        focus_reporting: terminal_mode(handle, ffi::MODE_FOCUS_EVENT)?,
        kitty_keyboard_flags: terminal_query(handle, ffi::TERMINAL_DATA_KITTY_KEYBOARD_FLAGS)?,
        mouse_protocol: if any {
            MouseProtocol::AnyMotion
        } else if button {
            MouseProtocol::ButtonMotion
        } else if normal {
            MouseProtocol::PressRelease
        } else if x10 {
            MouseProtocol::Press
        } else {
            MouseProtocol::None
        },
        mouse_encoding: if sgr {
            MouseEncoding::Sgr
        } else if utf8 {
            MouseEncoding::Utf8
        } else {
            MouseEncoding::Default
        },
    })
}

pub(crate) fn render_query<T>(
    handle: &RenderStateHandle,
    tag: ffi::RenderStateData,
) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    render_query_into(handle, tag, value.as_mut_ptr())?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn render_query_into<T>(
    handle: &RenderStateHandle,
    tag: ffi::RenderStateData,
    value: *mut T,
) -> Result<(), Error> {
    // SAFETY: private callers pair each tag with its documented output type.
    result_from_code(unsafe { ffi::ghostty_render_state_get(handle.as_ptr(), tag, value.cast()) })
}

pub(crate) fn row_iterator_query<T>(
    handle: &RowIteratorHandle,
    tag: ffi::RenderStateRowData,
) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    row_iterator_query_into(handle, tag, value.as_mut_ptr())?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn row_iterator_query_into<T>(
    handle: &RowIteratorHandle,
    tag: ffi::RenderStateRowData,
    value: *mut T,
) -> Result<(), Error> {
    // SAFETY: private callers pair each tag with its documented output type.
    result_from_code(unsafe {
        ffi::ghostty_render_state_row_get(handle.as_ptr(), tag, value.cast())
    })
}

pub(crate) fn row_cells_query<T>(
    handle: &RowCellsHandle,
    tag: ffi::RenderStateRowCellsData,
) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: private callers pair each tag with its documented output type.
    let result = unsafe {
        ffi::ghostty_render_state_row_cells_get(handle.as_ptr(), tag, value.as_mut_ptr().cast())
    };
    result_from_code(result)?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn row_cell_grapheme(handle: &RowCellsHandle) -> Result<Cow<'static, str>, Error> {
    let mut inline = [0_u8; 16];
    let mut output = ffi::GhosttyBuffer {
        ptr: inline.as_mut_ptr(),
        cap: inline.len(),
        len: 0,
    };
    // SAFETY: the row-cells handle is positioned and output points to a
    // correctly laid-out GhosttyBuffer.
    let first = unsafe {
        ffi::ghostty_render_state_row_cells_get(
            handle.as_ptr(),
            ffi::RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
            (&mut output as *mut ffi::GhosttyBuffer).cast(),
        )
    };
    if first == ffi::SUCCESS {
        if output.len > inline.len() {
            return Err(Error::OutOfSpace);
        }
        return compact_utf8_grapheme(&inline[..output.len]);
    }
    if first != ffi::OUT_OF_SPACE {
        result_from_code(first)?;
    }
    let mut bytes = vec![0; output.len];
    output.ptr = bytes.as_mut_ptr();
    output.cap = bytes.len();
    // SAFETY: `output` describes writable storage owned by `bytes`, and the
    // row-cells iterator remains positioned on the same cell.
    result_from_code(unsafe {
        ffi::ghostty_render_state_row_cells_get(
            handle.as_ptr(),
            ffi::RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
            (&mut output as *mut ffi::GhosttyBuffer).cast(),
        )
    })?;
    if output.len > bytes.len() {
        return Err(Error::OutOfSpace);
    }
    bytes.truncate(output.len);
    String::from_utf8(bytes)
        .map(Cow::Owned)
        .map_err(|_| Error::InvalidUtf8)
}

pub(crate) fn row_cell_style(handle: &RowCellsHandle) -> Result<ffi::Style, Error> {
    let mut style = ffi::Style::init();
    // SAFETY: the iterator is positioned on a live cell and `style` is a
    // correctly initialized sized GhosttyStyle output.
    result_from_code(unsafe {
        ffi::ghostty_render_state_row_cells_get(
            handle.as_ptr(),
            ffi::RENDER_STATE_ROW_CELLS_DATA_STYLE,
            (&mut style as *mut ffi::Style).cast(),
        )
    })?;
    Ok(style)
}

// Ghostty stores erased cells' backgrounds in their content payload rather
// than their style ID. Both viewport and history readers must combine the two.
pub(crate) fn normalize_cell_style(
    cell: ffi::Cell,
    style: ffi::Style,
) -> Result<StyleSnapshot, Error> {
    let mut style = normalize_style(style)?;
    match cell_query::<ffi::CellContentTag>(cell, ffi::CELL_DATA_CONTENT_TAG)? {
        ffi::CELL_CONTENT_CODEPOINT | ffi::CELL_CONTENT_CODEPOINT_GRAPHEME => {}
        ffi::CELL_CONTENT_BG_COLOR_PALETTE => {
            style.background =
                ColorSnapshot::Indexed(cell_query(cell, ffi::CELL_DATA_COLOR_PALETTE)?);
        }
        ffi::CELL_CONTENT_BG_COLOR_RGB => {
            let rgb = cell_query::<ffi::ColorRgb>(cell, ffi::CELL_DATA_COLOR_RGB)?;
            style.background = ColorSnapshot::Rgb(rgb.r, rgb.g, rgb.b);
        }
        _ => return Err(Error::InvalidValue),
    }
    Ok(style)
}

pub(crate) fn normalize_style(style: ffi::Style) -> Result<StyleSnapshot, Error> {
    Ok(StyleSnapshot {
        foreground: normalize_style_color(style.fg_color)?,
        background: normalize_style_color(style.bg_color)?,
        underline_color: normalize_style_color(style.underline_color)?,
        bold: style.flags & (1 << 0) != 0,
        dim: style.flags & (1 << 2) != 0,
        italic: style.flags & (1 << 1) != 0,
        blink: style.flags & (1 << 3) != 0,
        inverse: style.flags & (1 << 4) != 0,
        invisible: style.flags & (1 << 5) != 0,
        strikethrough: style.flags & (1 << 6) != 0,
        overline: style.flags & (1 << 7) != 0,
        underline: match i32::from((style.flags >> 8) & 7) {
            ffi::SGR_UNDERLINE_NONE => UnderlineSnapshot::None,
            ffi::SGR_UNDERLINE_SINGLE => UnderlineSnapshot::Single,
            ffi::SGR_UNDERLINE_DOUBLE => UnderlineSnapshot::Double,
            ffi::SGR_UNDERLINE_CURLY => UnderlineSnapshot::Curly,
            ffi::SGR_UNDERLINE_DOTTED => UnderlineSnapshot::Dotted,
            ffi::SGR_UNDERLINE_DASHED => UnderlineSnapshot::Dashed,
            _ => return Err(Error::InvalidValue),
        },
    })
}

fn normalize_style_color(color: ffi::StyleColor) -> Result<ColorSnapshot, Error> {
    match color.tag {
        ffi::STYLE_COLOR_NONE => Ok(ColorSnapshot::Default),
        // SAFETY: the active union member is selected by the checked tag.
        ffi::STYLE_COLOR_PALETTE => Ok(ColorSnapshot::Indexed(unsafe { color.value.palette })),
        ffi::STYLE_COLOR_RGB => {
            // SAFETY: the active union member is selected by the checked tag.
            let rgb = unsafe { color.value.rgb };
            Ok(ColorSnapshot::Rgb(rgb.r, rgb.g, rgb.b))
        }
        _ => Err(Error::InvalidValue),
    }
}

pub(crate) fn terminal_grid_ref(
    handle: &TerminalHandle,
    tag: ffi::PointTag,
    col: u16,
    row: u32,
) -> Result<ffi::GridRef, Error> {
    let point = ffi::Point::coordinate(tag, col, row);
    let mut reference = ffi::GridRef {
        node: std::ptr::null_mut(),
        x: 0,
        y: 0,
    };
    // SAFETY: the terminal and output are valid. Callers use a documented
    // coordinate space and immediately consume the untracked reference.
    result_from_code(unsafe {
        ffi::ghostty_terminal_grid_ref(handle.as_ptr(), point, &mut reference)
    })?;
    if reference.node.is_null() {
        return Err(Error::NullHandle);
    }
    Ok(reference)
}

pub(crate) fn grid_ref_query_cell(reference: &ffi::GridRef) -> Result<ffi::Cell, Error> {
    let mut cell = MaybeUninit::<ffi::Cell>::uninit();
    // SAFETY: the untracked reference is still valid because no terminal
    // mutation occurs between its creation and this query.
    result_from_code(unsafe { ffi::ghostty_grid_ref_cell(reference, cell.as_mut_ptr()) })?;
    // SAFETY: Ghostty initialized the output on success.
    Ok(unsafe { cell.assume_init() })
}

pub(crate) fn grid_ref_query_row(reference: &ffi::GridRef) -> Result<ffi::Row, Error> {
    let mut row = MaybeUninit::<ffi::Row>::uninit();
    // SAFETY: the untracked reference remains valid and output is writable.
    result_from_code(unsafe { ffi::ghostty_grid_ref_row(reference, row.as_mut_ptr()) })?;
    // SAFETY: Ghostty initialized the output on success.
    Ok(unsafe { row.assume_init() })
}

pub(crate) fn grid_ref_grapheme(reference: &ffi::GridRef) -> Result<Cow<'static, str>, Error> {
    let mut inline = [0_u32; 8];
    let mut len = 0;
    // SAFETY: `inline` contains writable u32 elements and the untracked
    // reference remains valid throughout this bounded query.
    let first = unsafe {
        ffi::ghostty_grid_ref_graphemes(reference, inline.as_mut_ptr(), inline.len(), &mut len)
    };
    if first == ffi::SUCCESS {
        if len > inline.len() {
            return Err(Error::OutOfSpace);
        }
        return grapheme_from_codepoints(&inline[..len]);
    }
    if first != ffi::OUT_OF_SPACE {
        result_from_code(first)?;
    }
    let mut codepoints = vec![0; len];
    // SAFETY: the buffer contains `len` writable u32 elements and the
    // untracked reference is still valid.
    result_from_code(unsafe {
        ffi::ghostty_grid_ref_graphemes(
            reference,
            codepoints.as_mut_ptr(),
            codepoints.len(),
            &mut len,
        )
    })?;
    if len > codepoints.len() {
        return Err(Error::OutOfSpace);
    }
    grapheme_from_codepoints(&codepoints[..len])
}

pub(crate) fn grid_ref_hyperlink(reference: &ffi::GridRef) -> Result<Option<String>, Error> {
    let mut len = 0;
    // SAFETY: null with zero length is Ghostty's documented sizing query.
    let first = unsafe {
        ffi::ghostty_grid_ref_hyperlink_uri(reference, std::ptr::null_mut(), 0, &mut len)
    };
    if first == ffi::SUCCESS && len == 0 {
        return Ok(None);
    }
    if first != ffi::OUT_OF_SPACE {
        result_from_code(first)?;
    }
    let mut bytes = vec![0; len];
    // SAFETY: the buffer contains `len` writable bytes and the reference is
    // valid until the next terminal mutation.
    result_from_code(unsafe {
        ffi::ghostty_grid_ref_hyperlink_uri(reference, bytes.as_mut_ptr(), bytes.len(), &mut len)
    })?;
    if len > bytes.len() {
        return Err(Error::OutOfSpace);
    }
    bytes.truncate(len);
    Ok(Some(
        String::from_utf8(bytes).map_err(|_| Error::InvalidUtf8)?,
    ))
}

fn grid_ref_style(reference: &ffi::GridRef) -> Result<ffi::Style, Error> {
    let mut style = ffi::Style::init();
    // SAFETY: `style` is a correctly initialized sized output and the
    // untracked reference has not been invalidated.
    result_from_code(unsafe { ffi::ghostty_grid_ref_style(reference, &mut style) })?;
    Ok(style)
}

pub(crate) fn read_grid_cell(reference: &ffi::GridRef) -> Result<CellSnapshot, Error> {
    let raw_cell = grid_ref_query_cell(reference)?;
    let wide = cell_query::<ffi::CellWide>(raw_cell, ffi::CELL_DATA_WIDE)?;
    let (width, continuation) = match wide {
        ffi::CELL_WIDE_NARROW => (1, false),
        ffi::CELL_WIDE_WIDE => (2, false),
        ffi::CELL_WIDE_SPACER_TAIL | ffi::CELL_WIDE_SPACER_HEAD => (0, true),
        _ => return Err(Error::InvalidValue),
    };
    Ok(CellSnapshot {
        grapheme: grid_ref_grapheme(reference)?,
        width,
        continuation,
        style: normalize_cell_style(raw_cell, grid_ref_style(reference)?)?,
        hyperlink: if cell_query(raw_cell, ffi::CELL_DATA_HAS_HYPERLINK)? {
            grid_ref_hyperlink(reference)?
        } else {
            None
        },
    })
}

pub(crate) fn row_query<T>(row: ffi::Row, tag: ffi::RowData) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: the row came from the live iterator and private callers pair
    // each tag with its documented output type.
    let result = unsafe { ffi::ghostty_row_get(row, tag, value.as_mut_ptr().cast()) };
    result_from_code(result)?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn cell_query<T>(cell: ffi::Cell, tag: ffi::CellData) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: the cell came from the live iterator and private callers pair
    // each tag with its documented output type.
    let result = unsafe { ffi::ghostty_cell_get(cell, tag, value.as_mut_ptr().cast()) };
    result_from_code(result)?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}
