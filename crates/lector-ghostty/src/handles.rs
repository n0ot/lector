#![deny(unsafe_op_in_unsafe_fn)]

use crate::row_pool::{compact_utf8_grapheme, grapheme_from_codepoints};
use crate::snapshot::{
    CellSnapshot, ColorSnapshot, CursorShapeSnapshot, KittyImageFormatSnapshot, ModesSnapshot,
    MouseEncoding, MouseProtocol, StyleSnapshot, UnderlineSnapshot,
};
use crate::{Error, ffi, result_from_code};
use std::{borrow::Cow, ffi::c_void, marker::PhantomData, mem::MaybeUninit, ptr::NonNull, rc::Rc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GridPointTag {
    Viewport,
    Screen,
    History,
}

impl GridPointTag {
    fn to_ffi(self) -> ffi::PointTag {
        match self {
            Self::Viewport => ffi::POINT_TAG_VIEWPORT,
            Self::Screen => ffi::POINT_TAG_SCREEN,
            Self::History => ffi::POINT_TAG_HISTORY,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RenderDirtyState {
    Clean,
    Partial,
    Full,
}

pub(crate) struct EffectCallbacks {
    pub(crate) write_pty: extern "C" fn(ffi::Terminal, *mut c_void, *const u8, usize),
    pub(crate) bell: extern "C" fn(ffi::Terminal, *mut c_void),
    pub(crate) title_changed: extern "C" fn(ffi::Terminal, *mut c_void),
    pub(crate) pwd_changed: extern "C" fn(ffi::Terminal, *mut c_void),
    pub(crate) enquiry: extern "C" fn(ffi::Terminal, *mut c_void) -> ffi::GhosttyString,
    pub(crate) xtversion: extern "C" fn(ffi::Terminal, *mut c_void) -> ffi::GhosttyString,
    pub(crate) size: extern "C" fn(ffi::Terminal, *mut c_void, *mut ffi::SizeReportSize) -> bool,
    pub(crate) color_scheme:
        extern "C" fn(ffi::Terminal, *mut c_void, *mut ffi::ColorScheme) -> bool,
    pub(crate) device_attributes:
        extern "C" fn(ffi::Terminal, *mut c_void, *mut ffi::DeviceAttributes) -> bool,
    pub(crate) clipboard_write:
        extern "C" fn(ffi::Terminal, *mut c_void, *const ffi::ClipboardWrite),
    pub(crate) desktop_notification:
        extern "C" fn(ffi::Terminal, *mut c_void, *const ffi::DesktopNotification),
    pub(crate) progress_report:
        extern "C" fn(ffi::Terminal, *mut c_void, *const ffi::ProgressReport),
    pub(crate) unknown_sequence:
        extern "C" fn(ffi::Terminal, *mut c_void, *const ffi::UnknownSequence),
}

pub(crate) struct TerminalHandle(NonNull<c_void>);

impl TerminalHandle {
    pub(crate) fn new(rows: u16, cols: u16) -> Result<Self, Error> {
        // SAFETY: null selects Ghostty's default allocator.
        unsafe { Self::new_with_allocator(rows, cols, std::ptr::null()) }
    }

    unsafe fn new_with_allocator(
        rows: u16,
        cols: u16,
        allocator: *const ffi::Allocator,
    ) -> Result<Self, Error> {
        if rows == 0 || cols == 0 {
            return Err(Error::InvalidValue);
        }
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` points to writable storage, dimensions were
        // validated, and the caller guarantees `allocator` is either null or
        // valid for the lifetime of any allocations it creates.
        let result = unsafe { ffi::ghostty_terminal_new(allocator, &mut handle, cols, rows) };
        if let Err(error) = result_from_code(result) {
            debug_assert!(handle.is_null(), "Ghostty returned a handle after an error");
            return Err(error);
        }
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    fn as_ptr(&self) -> ffi::Terminal {
        self.0.as_ptr()
    }

    fn from_raw(handle: ffi::Terminal) -> Result<Self, Error> {
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    pub(crate) fn set_scrollback_capacity(&mut self, capacity: usize) -> Result<(), Error> {
        // The C terminal starts with Ghostty's small byte limit. It can prune
        // a complete page long before the independent line limit, leaving
        // fewer rows than Lector's contract. Remove it and bound retention by
        // the physical line limit below instead.
        let unlimited = usize::MAX;
        // SAFETY: the handle is valid and Ghostty synchronously copies the
        // documented size_t option from this pointer.
        unsafe {
            self.set_option(
                ffi::TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&unlimited as *const usize).cast(),
            )?;
            self.set_option(
                ffi::TERMINAL_OPT_SCROLLBACK_MAX_LINES,
                (&capacity as *const usize).cast(),
            )
        }
    }

    pub(crate) fn set_continuation_max_bytes(&mut self, max_bytes: usize) -> Result<(), Error> {
        // SAFETY: the handle is valid and Ghostty synchronously copies the
        // documented `usize` option from this pointer.
        unsafe {
            self.set_option(
                ffi::TERMINAL_OPT_CONTINUATION_MAX_BYTES,
                (&max_bytes as *const usize).cast(),
            )
        }
    }

    pub(crate) fn set_kitty_image_storage_limit(&mut self, limit_bytes: u64) -> Result<(), Error> {
        // SAFETY: the handle is valid and Ghostty synchronously copies the
        // documented `u64` option from this pointer.
        unsafe {
            self.set_option(
                ffi::TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
                (&limit_bytes as *const u64).cast(),
            )
        }
    }

    pub(crate) fn set_unknown_sequence_max_bytes(&mut self, max_bytes: usize) -> Result<(), Error> {
        // SAFETY: the handle is valid and Ghostty synchronously copies the
        // documented `usize` option from this pointer.
        unsafe {
            self.set_option(
                ffi::TERMINAL_OPT_UNKNOWN_MAX_BYTES,
                (&max_bytes as *const usize).cast(),
            )
        }
    }

    /// # Safety
    /// `userdata` must remain valid for `callbacks` and free of conflicting
    /// Rust borrows whenever Ghostty invokes any registered callback until
    /// callbacks are cleared or `self` is dropped.
    pub(crate) unsafe fn install_effects(
        &mut self,
        userdata: NonNull<c_void>,
        callbacks: &EffectCallbacks,
    ) -> Result<(), Error> {
        let options = [
            (
                ffi::TERMINAL_OPT_WRITE_PTY,
                callbacks.write_pty as *const c_void,
            ),
            (ffi::TERMINAL_OPT_BELL, callbacks.bell as *const c_void),
            (
                ffi::TERMINAL_OPT_TITLE_CHANGED,
                callbacks.title_changed as *const c_void,
            ),
            (
                ffi::TERMINAL_OPT_PWD_CHANGED,
                callbacks.pwd_changed as *const c_void,
            ),
            (
                ffi::TERMINAL_OPT_ENQUIRY,
                callbacks.enquiry as *const c_void,
            ),
            (
                ffi::TERMINAL_OPT_XTVERSION,
                callbacks.xtversion as *const c_void,
            ),
            (ffi::TERMINAL_OPT_SIZE, callbacks.size as *const c_void),
            (
                ffi::TERMINAL_OPT_COLOR_SCHEME,
                callbacks.color_scheme as *const c_void,
            ),
            (
                ffi::TERMINAL_OPT_DEVICE_ATTRIBUTES,
                callbacks.device_attributes as *const c_void,
            ),
            (
                ffi::TERMINAL_OPT_CLIPBOARD_WRITE,
                callbacks.clipboard_write as *const c_void,
            ),
            (
                ffi::TERMINAL_OPT_DESKTOP_NOTIFICATION,
                callbacks.desktop_notification as *const c_void,
            ),
            (
                ffi::TERMINAL_OPT_PROGRESS_REPORT,
                callbacks.progress_report as *const c_void,
            ),
            (
                ffi::TERMINAL_OPT_UNKNOWN_SEQUENCE,
                callbacks.unknown_sequence as *const c_void,
            ),
        ];
        // SAFETY: the caller guarantees `userdata` satisfies callback
        // invariants, and each option pairs with its documented C callback
        // signature. Partial registration clears installed state on failure.
        unsafe {
            self.set_option(ffi::TERMINAL_OPT_USERDATA, userdata.as_ptr().cast())?;
            for (index, (option, callback)) in options.into_iter().enumerate() {
                if let Err(error) = self.set_option(option, callback) {
                    for (clear_option, _) in options[..index].iter().copied() {
                        let _ = self.set_option(clear_option, std::ptr::null());
                    }
                    let _ = self.set_option(ffi::TERMINAL_OPT_USERDATA, std::ptr::null());
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    unsafe fn set_option(
        &mut self,
        option: ffi::TerminalOption,
        value: *const c_void,
    ) -> Result<(), Error> {
        // SAFETY: the handle is valid and the caller guarantees `value`
        // satisfies the documented pointer type and lifetime requirements of
        // `option`.
        result_from_code(unsafe { ffi::ghostty_terminal_set(self.as_ptr(), option, value) })
    }

    pub(crate) fn set_mode(&mut self, mode: ffi::Mode, value: bool) -> Result<(), Error> {
        let config = ffi::TerminalModeConfig { mode, value };
        // SAFETY: the handle is valid and Ghostty synchronously reads the
        // documented `TerminalModeConfig` struct from this pointer.
        unsafe {
            self.set_option(
                ffi::TERMINAL_OPT_MODE,
                (&config as *const ffi::TerminalModeConfig).cast(),
            )
        }
    }

    pub(crate) fn resize(
        &mut self,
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

    pub(crate) fn reset(&mut self) {
        // SAFETY: the terminal handle is valid.
        unsafe { ffi::ghostty_terminal_reset(self.as_ptr()) };
    }

    pub(crate) fn vt_write(&mut self, bytes: &[u8]) {
        // SAFETY: the terminal handle is valid and the borrowed byte slice
        // remains valid for the duration of this synchronous call.
        unsafe { ffi::ghostty_terminal_vt_write(self.as_ptr(), bytes.as_ptr(), bytes.len()) };
    }

    pub(crate) fn cursor_style(&self) -> Result<StyleSnapshot, Error> {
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
        normalize_style(style)
    }

    pub(crate) fn total_rows(&self) -> Result<usize, Error> {
        terminal_query(self, ffi::TERMINAL_DATA_TOTAL_ROWS)
    }

    pub(crate) fn scrollback_rows(&self) -> Result<usize, Error> {
        terminal_query(self, ffi::TERMINAL_DATA_SCROLLBACK_ROWS)
    }

    pub(crate) fn alternate_screen(&self) -> Result<bool, Error> {
        match terminal_query::<ffi::TerminalScreen>(self, ffi::TERMINAL_DATA_ACTIVE_SCREEN)? {
            ffi::TERMINAL_SCREEN_PRIMARY => Ok(false),
            ffi::TERMINAL_SCREEN_ALTERNATE => Ok(true),
            _ => Err(Error::InvalidValue),
        }
    }

    pub(crate) fn cursor_row(&self) -> Result<u16, Error> {
        terminal_query(self, ffi::TERMINAL_DATA_CURSOR_Y)
    }

    pub(crate) fn cursor_col(&self) -> Result<u16, Error> {
        terminal_query(self, ffi::TERMINAL_DATA_CURSOR_X)
    }

    pub(crate) fn cursor_visible(&self) -> Result<bool, Error> {
        terminal_query(self, ffi::TERMINAL_DATA_CURSOR_VISIBLE)
    }

    pub(crate) fn width_px(&self) -> Result<u32, Error> {
        terminal_query(self, ffi::TERMINAL_DATA_WIDTH_PX)
    }

    pub(crate) fn height_px(&self) -> Result<u32, Error> {
        terminal_query(self, ffi::TERMINAL_DATA_HEIGHT_PX)
    }

    pub(crate) fn title(&self) -> Result<Option<String>, Error> {
        terminal_string(self, ffi::TERMINAL_DATA_TITLE)
    }

    pub(crate) fn working_directory(&self) -> Result<Option<String>, Error> {
        terminal_string(self, ffi::TERMINAL_DATA_PWD)
    }

    pub(crate) fn modes(&self) -> Result<ModesSnapshot, Error> {
        read_modes(self)
    }

    pub(crate) fn snapshot_bytes(&self) -> Result<Vec<u8>, Error> {
        snapshot_bytes(self)
    }

    pub(crate) fn continuation_bytes(&self) -> Result<Vec<u8>, Error> {
        continuation_bytes(self)
    }

    pub(crate) fn has_continuation(&self) -> Result<bool, Error> {
        terminal_has_continuation(self)
    }

    pub(crate) fn track_grid_ref(
        &self,
        tag: GridPointTag,
        col: u16,
        row: u32,
    ) -> Result<TrackedGridRef, Error> {
        let point = ffi::Point::coordinate(tag.to_ffi(), col, row);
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

    pub(crate) fn kitty_graphics(&self) -> Result<KittyGraphicsRef<'_>, Error> {
        let graphics =
            terminal_query::<ffi::KittyGraphics>(self, ffi::TERMINAL_DATA_KITTY_GRAPHICS)?;
        if graphics.is_null() {
            return Err(Error::NullHandle);
        }
        Ok(KittyGraphicsRef {
            terminal: self,
            graphics,
        })
    }

    pub(crate) fn grid_ref(
        &self,
        tag: GridPointTag,
        col: u16,
        row: u32,
    ) -> Result<GridRef<'_>, Error> {
        let point = ffi::Point::coordinate(tag.to_ffi(), col, row);
        let mut reference = ffi::GridRef {
            node: std::ptr::null_mut(),
            x: 0,
            y: 0,
        };
        // SAFETY: the terminal and output are valid. Callers use a documented
        // coordinate space and the returned `GridRef<'_>` borrows `&self` so
        // no terminal mutation can occur while it is live.
        result_from_code(unsafe {
            ffi::ghostty_terminal_grid_ref(self.as_ptr(), point, &mut reference)
        })?;
        if reference.node.is_null() {
            return Err(Error::NullHandle);
        }
        Ok(GridRef {
            _terminal: PhantomData,
            raw: reference,
        })
    }
}

impl Drop for TerminalHandle {
    fn drop(&mut self) {
        // SAFETY: this handle was created successfully and is owned here.
        unsafe { ffi::ghostty_terminal_free(self.as_ptr()) };
    }
}

pub(crate) struct KittyGraphicsRef<'a> {
    terminal: &'a TerminalHandle,
    graphics: ffi::KittyGraphics,
}

impl<'a> KittyGraphicsRef<'a> {
    pub(crate) fn placements<'b>(
        &'b self,
        iterator: &'b mut KittyPlacementIteratorHandle,
    ) -> Result<KittyPlacementCursor<'b, 'a>, Error> {
        iterator.populate(self.graphics)?;
        Ok(KittyPlacementCursor {
            graphics: self,
            iterator,
        })
    }

    pub(crate) fn image(&self, image_id: u32) -> Result<KittyGraphicsImageRef<'a>, Error> {
        // SAFETY: the graphics handle remains valid while the borrowed
        // `TerminalHandle` is immutable. A null result means the placement is
        // malformed.
        let image = unsafe { ffi::ghostty_kitty_graphics_image(self.graphics, image_id) };
        if image.is_null() {
            Err(Error::NullHandle)
        } else {
            Ok(KittyGraphicsImageRef {
                _terminal: PhantomData,
                image,
            })
        }
    }
}

pub(crate) struct KittyGraphicsImageRef<'a> {
    _terminal: PhantomData<&'a TerminalHandle>,
    image: ffi::KittyGraphicsImage,
}

impl<'a> KittyGraphicsImageRef<'a> {
    fn query<T>(&self, tag: ffi::KittyGraphicsImageData) -> Result<T, Error> {
        let mut value = MaybeUninit::<T>::uninit();
        // SAFETY: private callers in this module pair each image tag with its
        // documented output type while `TerminalHandle` is immutably borrowed.
        result_from_code(unsafe {
            ffi::ghostty_kitty_graphics_image_get(self.image, tag, value.as_mut_ptr().cast())
        })?;
        // SAFETY: success promises initialization of the correctly typed output.
        Ok(unsafe { value.assume_init() })
    }

    pub(crate) fn format(&self) -> Result<KittyImageFormatSnapshot, Error> {
        match self.query::<ffi::KittyImageFormat>(ffi::KITTY_IMAGE_DATA_FORMAT)? {
            ffi::KITTY_IMAGE_FORMAT_RGB => Ok(KittyImageFormatSnapshot::Rgb),
            ffi::KITTY_IMAGE_FORMAT_RGBA => Ok(KittyImageFormatSnapshot::Rgba),
            ffi::KITTY_IMAGE_FORMAT_GRAY_ALPHA => Ok(KittyImageFormatSnapshot::GrayAlpha),
            ffi::KITTY_IMAGE_FORMAT_GRAY => Ok(KittyImageFormatSnapshot::Gray),
            _ => Err(Error::InvalidValue),
        }
    }

    pub(crate) fn number(&self) -> Result<u32, Error> {
        self.query(ffi::KITTY_IMAGE_DATA_NUMBER)
    }

    pub(crate) fn width(&self) -> Result<u32, Error> {
        self.query(ffi::KITTY_IMAGE_DATA_WIDTH)
    }

    pub(crate) fn height(&self) -> Result<u32, Error> {
        self.query(ffi::KITTY_IMAGE_DATA_HEIGHT)
    }

    pub(crate) fn pixels(&self) -> Result<Option<&'a [u8]>, Error> {
        let pixels = match self.query::<ffi::GhosttyString>(ffi::KITTY_IMAGE_DATA_PIXELS) {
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
            // borrowed until the terminal mutates. Returning `&'a [u8]` ties
            // the slice to the `&'a TerminalHandle` borrow, preventing any
            // `&mut TerminalHandle` mutation while the slice is live.
            Ok(Some(unsafe {
                std::slice::from_raw_parts(data_ptr, data_len)
            }))
        }
    }
}

pub(crate) struct KittyPlacementCursor<'b, 'a> {
    graphics: &'b KittyGraphicsRef<'a>,
    iterator: &'b mut KittyPlacementIteratorHandle,
}

impl<'b, 'a> KittyPlacementCursor<'b, 'a> {
    pub(crate) fn next(&mut self) -> bool {
        // SAFETY: the iterator was populated from `self.graphics` and the
        // terminal remains immutable for the cursor's lifetime.
        unsafe { ffi::ghostty_kitty_graphics_placement_next(self.iterator.as_ptr()) }
    }

    fn query<T>(&self, tag: ffi::KittyGraphicsPlacementData) -> Result<T, Error> {
        let mut value = MaybeUninit::<T>::uninit();
        // SAFETY: private callers in this module pair each placement tag with
        // its documented output type while the iterator is positioned.
        result_from_code(unsafe {
            ffi::ghostty_kitty_graphics_placement_get(
                self.iterator.as_ptr(),
                tag,
                value.as_mut_ptr().cast(),
            )
        })?;
        // SAFETY: success promises initialization of the correctly typed output.
        Ok(unsafe { value.assume_init() })
    }

    pub(crate) fn image_id(&self) -> Result<u32, Error> {
        self.query(ffi::KITTY_PLACEMENT_DATA_IMAGE_ID)
    }

    pub(crate) fn placement_id(&self) -> Result<u32, Error> {
        self.query(ffi::KITTY_PLACEMENT_DATA_PLACEMENT_ID)
    }

    pub(crate) fn x_offset(&self) -> Result<u32, Error> {
        self.query(ffi::KITTY_PLACEMENT_DATA_X_OFFSET)
    }

    pub(crate) fn y_offset(&self) -> Result<u32, Error> {
        self.query(ffi::KITTY_PLACEMENT_DATA_Y_OFFSET)
    }

    pub(crate) fn z_index(&self) -> Result<i32, Error> {
        self.query(ffi::KITTY_PLACEMENT_DATA_Z)
    }

    pub(crate) fn virtual_placement(&self) -> Result<bool, Error> {
        self.query(ffi::KITTY_PLACEMENT_DATA_IS_VIRTUAL)
    }

    pub(crate) fn render_info(&self) -> Result<ffi::KittyGraphicsPlacementRenderInfo, Error> {
        let image = self.graphics.image(self.image_id()?)?;
        let mut render = ffi::KittyGraphicsPlacementRenderInfo::init();
        // SAFETY: `image` is resolved from the current placement on the same
        // immutable `TerminalHandle` for `'a`, and the sized output struct
        // follows the official header layout.
        result_from_code(unsafe {
            ffi::ghostty_kitty_graphics_placement_render_info(
                self.iterator.as_ptr(),
                image.image,
                self.graphics.terminal.as_ptr(),
                &mut render,
            )
        })?;
        Ok(render)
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

    fn as_ptr(&self) -> ffi::KittyGraphicsPlacementIterator {
        self.0.as_ptr()
    }

    fn populate(&mut self, graphics: ffi::KittyGraphics) -> Result<(), Error> {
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
}

impl Drop for KittyPlacementIteratorHandle {
    fn drop(&mut self) {
        // SAFETY: this iterator is uniquely owned and is independent of the
        // borrowed graphics/image handles it was populated from.
        unsafe { ffi::ghostty_kitty_graphics_placement_iterator_free(self.as_ptr()) };
    }
}

pub(crate) struct SnapshotDecoderHandle<'a> {
    handle: NonNull<c_void>,
    _bytes: PhantomData<&'a [u8]>,
}

impl<'a> SnapshotDecoderHandle<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: Ghostty borrows `bytes` (`&'a [u8]`) until decode completes
        // or the decoder is freed, which `_bytes` ties to `'a`.
        result_from_code(unsafe {
            ffi::ghostty_snapshot_decoder_new_buf(
                std::ptr::null(),
                &mut handle,
                bytes.as_ptr(),
                bytes.len(),
            )
        })?;
        NonNull::new(handle)
            .map(|handle| Self {
                handle,
                _bytes: PhantomData,
            })
            .ok_or(Error::NullHandle)
    }

    pub(crate) fn decode(&mut self) -> Result<TerminalHandle, Error> {
        let mut terminal = std::ptr::null_mut();
        // SAFETY: the decoder is valid, exclusively borrowed while decoding,
        // and `terminal` points to writable storage. A successful complete
        // decode transfers terminal ownership to the caller.
        result_from_code(unsafe {
            ffi::ghostty_snapshot_decoder_decode(self.handle.as_ptr(), &mut terminal)
        })?;
        TerminalHandle::from_raw(terminal)
    }
}

impl Drop for SnapshotDecoderHandle<'_> {
    fn drop(&mut self) {
        // SAFETY: this decoder handle is uniquely owned and may be freed after
        // its one-shot decode completes or fails, while `'a` remains live.
        unsafe { ffi::ghostty_snapshot_decoder_free(self.handle.as_ptr()) };
    }
}

pub(crate) struct RenderStateHandle(NonNull<c_void>);

impl RenderStateHandle {
    pub(crate) fn new() -> Result<Self, Error> {
        // SAFETY: null selects Ghostty's default allocator.
        unsafe { Self::new_with_allocator(std::ptr::null()) }
    }

    unsafe fn new_with_allocator(allocator: *const ffi::Allocator) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` points to writable storage and the caller guarantees
        // `allocator` is either null or valid for the lifetime of any
        // allocations it creates.
        let result = unsafe { ffi::ghostty_render_state_new(allocator, &mut handle) };
        if let Err(error) = result_from_code(result) {
            debug_assert!(handle.is_null(), "Ghostty returned a handle after an error");
            return Err(error);
        }
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    fn as_ptr(&self) -> ffi::RenderState {
        self.0.as_ptr()
    }

    pub(crate) fn update(&mut self, terminal: &TerminalHandle) -> Result<(), Error> {
        // SAFETY: both owned handles are valid and are only accessed from
        // this thread while `&mut self` excludes concurrent mutation.
        result_from_code(unsafe {
            ffi::ghostty_render_state_update(self.as_ptr(), terminal.as_ptr())
        })
    }

    pub(crate) fn dirty(&self) -> Result<RenderDirtyState, Error> {
        match render_query::<ffi::RenderStateDirty>(self, ffi::RENDER_STATE_DATA_DIRTY)? {
            ffi::RENDER_STATE_DIRTY_FALSE => Ok(RenderDirtyState::Clean),
            ffi::RENDER_STATE_DIRTY_PARTIAL => Ok(RenderDirtyState::Partial),
            ffi::RENDER_STATE_DIRTY_FULL => Ok(RenderDirtyState::Full),
            _ => Err(Error::InvalidValue),
        }
    }

    pub(crate) fn rows(&self) -> Result<u16, Error> {
        render_query(self, ffi::RENDER_STATE_DATA_ROWS)
    }

    pub(crate) fn cols(&self) -> Result<u16, Error> {
        render_query(self, ffi::RENDER_STATE_DATA_COLS)
    }

    pub(crate) fn cursor_visual_style(&self) -> Result<CursorShapeSnapshot, Error> {
        match render_query::<ffi::RenderCursorVisualStyle>(
            self,
            ffi::RENDER_STATE_DATA_CURSOR_VISUAL_STYLE,
        )? {
            ffi::RENDER_CURSOR_VISUAL_STYLE_BAR => Ok(CursorShapeSnapshot::Bar),
            ffi::RENDER_CURSOR_VISUAL_STYLE_BLOCK => Ok(CursorShapeSnapshot::Block),
            ffi::RENDER_CURSOR_VISUAL_STYLE_UNDERLINE => Ok(CursorShapeSnapshot::Underline),
            ffi::RENDER_CURSOR_VISUAL_STYLE_BLOCK_HOLLOW => Ok(CursorShapeSnapshot::BlockHollow),
            _ => Err(Error::InvalidValue),
        }
    }

    pub(crate) fn set_dirty(&mut self, dirty: RenderDirtyState) -> Result<(), Error> {
        let raw_dirty = match dirty {
            RenderDirtyState::Clean => ffi::RENDER_STATE_DIRTY_FALSE,
            RenderDirtyState::Partial => ffi::RENDER_STATE_DIRTY_PARTIAL,
            RenderDirtyState::Full => ffi::RENDER_STATE_DIRTY_FULL,
        };
        // SAFETY: the render state is live and the option's documented value
        // type is `GhosttyRenderStateDirty` (a header-checked C enum).
        result_from_code(unsafe {
            ffi::ghostty_render_state_set(
                self.as_ptr(),
                ffi::RENDER_STATE_OPTION_DIRTY,
                (&raw_dirty as *const ffi::RenderStateDirty).cast(),
            )
        })
    }

    pub(crate) fn row_cursor<'a>(
        &'a mut self,
        row_iterator: &'a mut RowIteratorHandle,
    ) -> Result<RenderRowCursor<'a>, Error> {
        let mut iterator = row_iterator.as_ptr();
        render_query_into(self, ffi::RENDER_STATE_DATA_ROW_ITERATOR, &mut iterator)?;
        if iterator != row_iterator.as_ptr() {
            return Err(Error::InvalidValue);
        }
        Ok(RenderRowCursor {
            _render_state: self,
            row_iterator,
        })
    }
}

impl Drop for RenderStateHandle {
    fn drop(&mut self) {
        // SAFETY: this handle was created successfully and is owned here.
        unsafe { ffi::ghostty_render_state_free(self.as_ptr()) };
    }
}

pub(crate) struct RenderRowCursor<'a> {
    _render_state: &'a mut RenderStateHandle,
    row_iterator: &'a mut RowIteratorHandle,
}

impl<'a> RenderRowCursor<'a> {
    pub(crate) fn next(&mut self) -> bool {
        // SAFETY: the iterator was populated from `self._render_state`, which
        // remains exclusively borrowed for `'a`.
        unsafe { ffi::ghostty_render_state_row_iterator_next(self.row_iterator.as_ptr()) }
    }

    pub(crate) fn set_dirty(&mut self, dirty: bool) -> Result<(), Error> {
        // SAFETY: the iterator is positioned on the current live row and
        // the option's documented value type is `bool`.
        result_from_code(unsafe {
            ffi::ghostty_render_state_row_set(
                self.row_iterator.as_ptr(),
                ffi::RENDER_STATE_ROW_OPTION_DIRTY,
                (&dirty as *const bool).cast(),
            )
        })
    }

    fn query<T>(&self, tag: ffi::RenderStateRowData) -> Result<T, Error> {
        let mut value = MaybeUninit::<T>::uninit();
        self.query_into(tag, value.as_mut_ptr())?;
        // SAFETY: success promises initialization of the correctly typed output.
        Ok(unsafe { value.assume_init() })
    }

    fn query_into<T>(&self, tag: ffi::RenderStateRowData, value: *mut T) -> Result<(), Error> {
        // SAFETY: private callers in this module pair each tag with its
        // documented output type.
        result_from_code(unsafe {
            ffi::ghostty_render_state_row_get(self.row_iterator.as_ptr(), tag, value.cast())
        })
    }

    pub(crate) fn dirty(&self) -> Result<bool, Error> {
        self.query(ffi::RENDER_STATE_ROW_DATA_DIRTY)
    }

    pub(crate) fn raw_row(&self) -> Result<ffi::Row, Error> {
        self.query(ffi::RENDER_STATE_ROW_DATA_RAW)
    }

    pub(crate) fn cells_raw(&self, cols: u16) -> Result<Option<&[ffi::Cell]>, Error> {
        let mut view = ffi::CellsView {
            ptr: std::ptr::null(),
            len: 0,
        };
        self.query_into(ffi::RENDER_STATE_ROW_DATA_CELLS_RAW, &mut view)?;
        if view.ptr.is_null() || view.len != usize::from(cols) {
            return Ok(None);
        }
        // SAFETY: Ghostty documents the view as `len` contiguous raw cells
        // which stay valid until the render state or row iterator is mutated.
        // Borrowing `&self` keeps both `RenderRowCursor` (and thus
        // `RowIteratorHandle`) and `RenderStateHandle` locked while the slice
        // is live.
        Ok(Some(unsafe {
            std::slice::from_raw_parts(view.ptr, view.len)
        }))
    }

    pub(crate) fn row_cells<'b>(
        &'b self,
        row_cells: &'b mut RowCellsHandle,
    ) -> Result<RenderRowCells<'b, 'a>, Error> {
        let mut cells = row_cells.as_ptr();
        self.query_into(ffi::RENDER_STATE_ROW_DATA_CELLS, &mut cells)?;
        if cells != row_cells.as_ptr() {
            return Err(Error::InvalidValue);
        }
        Ok(RenderRowCells {
            _cursor: PhantomData,
            row_cells,
        })
    }
}

pub(crate) struct RenderRowCells<'b, 'a> {
    _cursor: PhantomData<&'b RenderRowCursor<'a>>,
    row_cells: &'b mut RowCellsHandle,
}

impl RenderRowCells<'_, '_> {
    pub(crate) fn next(&mut self) -> bool {
        // SAFETY: the row-cells iterator was populated for the current
        // render row and `self._cursor` prevents advancing or updating the
        // parent render state while this guard is live.
        unsafe { ffi::ghostty_render_state_row_cells_next(self.row_cells.as_ptr()) }
    }

    fn query<T>(&self, tag: ffi::RenderStateRowCellsData) -> Result<T, Error> {
        let mut value = MaybeUninit::<T>::uninit();
        // SAFETY: private callers in this module pair each tag with its
        // documented output type.
        let result = unsafe {
            ffi::ghostty_render_state_row_cells_get(
                self.row_cells.as_ptr(),
                tag,
                value.as_mut_ptr().cast(),
            )
        };
        result_from_code(result)?;
        // SAFETY: success promises initialization of the correctly typed output.
        Ok(unsafe { value.assume_init() })
    }

    pub(crate) fn raw_cell(&self) -> Result<ffi::Cell, Error> {
        self.query(ffi::RENDER_STATE_ROW_CELLS_DATA_RAW)
    }

    pub(crate) fn grapheme(&self) -> Result<Cow<'static, str>, Error> {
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
                self.row_cells.as_ptr(),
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
        // SAFETY: `output` describes writable storage owned by `bytes`, and
        // the row-cells iterator remains positioned on the same cell.
        result_from_code(unsafe {
            ffi::ghostty_render_state_row_cells_get(
                self.row_cells.as_ptr(),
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

    fn raw_style(&self) -> Result<ffi::Style, Error> {
        let mut style = ffi::Style::init();
        // SAFETY: the iterator is positioned on a live cell and `style` is a
        // correctly initialized sized GhosttyStyle output.
        result_from_code(unsafe {
            ffi::ghostty_render_state_row_cells_get(
                self.row_cells.as_ptr(),
                ffi::RENDER_STATE_ROW_CELLS_DATA_STYLE,
                (&mut style as *mut ffi::Style).cast(),
            )
        })?;
        Ok(style)
    }

    pub(crate) fn style(&self) -> Result<StyleSnapshot, Error> {
        normalize_style(self.raw_style()?)
    }

    pub(crate) fn cell_style(&self, cell: ffi::Cell) -> Result<StyleSnapshot, Error> {
        normalize_cell_style(cell, self.raw_style()?)
    }
}

pub(crate) struct RowIteratorHandle(NonNull<c_void>);

impl RowIteratorHandle {
    pub(crate) fn new() -> Result<Self, Error> {
        // SAFETY: null selects Ghostty's default allocator.
        unsafe { Self::new_with_allocator(std::ptr::null()) }
    }

    unsafe fn new_with_allocator(allocator: *const ffi::Allocator) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` points to writable storage and the caller guarantees
        // `allocator` is either null or valid for the lifetime of any
        // allocations it creates.
        let result = unsafe { ffi::ghostty_render_state_row_iterator_new(allocator, &mut handle) };
        if let Err(error) = result_from_code(result) {
            debug_assert!(handle.is_null(), "Ghostty returned a handle after an error");
            return Err(error);
        }
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    fn as_ptr(&self) -> ffi::RenderStateRowIterator {
        self.0.as_ptr()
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
        // SAFETY: null selects Ghostty's default allocator.
        unsafe { Self::new_with_allocator(std::ptr::null()) }
    }

    unsafe fn new_with_allocator(allocator: *const ffi::Allocator) -> Result<Self, Error> {
        let mut handle = std::ptr::null_mut();
        // SAFETY: `handle` points to writable storage and the caller guarantees
        // `allocator` is either null or valid for the lifetime of any
        // allocations it creates.
        let result = unsafe { ffi::ghostty_render_state_row_cells_new(allocator, &mut handle) };
        if let Err(error) = result_from_code(result) {
            debug_assert!(handle.is_null(), "Ghostty returned a handle after an error");
            return Err(error);
        }
        NonNull::new(handle).map(Self).ok_or(Error::NullHandle)
    }

    fn as_ptr(&self) -> ffi::RenderStateRowCells {
        self.0.as_ptr()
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

pub(crate) struct GridRef<'a> {
    _terminal: PhantomData<&'a TerminalHandle>,
    raw: ffi::GridRef,
}

impl GridRef<'_> {
    pub(crate) fn query_cell(&self) -> Result<ffi::Cell, Error> {
        let mut cell = MaybeUninit::<ffi::Cell>::uninit();
        // SAFETY: the untracked reference is still valid because `&'a TerminalHandle`
        // prevents terminal mutation while `self` is live.
        result_from_code(unsafe { ffi::ghostty_grid_ref_cell(&self.raw, cell.as_mut_ptr()) })?;
        // SAFETY: Ghostty initialized the output on success.
        Ok(unsafe { cell.assume_init() })
    }

    pub(crate) fn query_row(&self) -> Result<ffi::Row, Error> {
        let mut row = MaybeUninit::<ffi::Row>::uninit();
        // SAFETY: the untracked reference remains valid while `self` is live
        // and output is writable.
        result_from_code(unsafe { ffi::ghostty_grid_ref_row(&self.raw, row.as_mut_ptr()) })?;
        // SAFETY: Ghostty initialized the output on success.
        Ok(unsafe { row.assume_init() })
    }

    pub(crate) fn grapheme(&self) -> Result<Cow<'static, str>, Error> {
        let mut inline = [0_u32; 8];
        let mut len = 0;
        // SAFETY: `inline` contains writable u32 elements and the untracked
        // reference remains valid throughout this bounded query.
        let first = unsafe {
            ffi::ghostty_grid_ref_graphemes(&self.raw, inline.as_mut_ptr(), inline.len(), &mut len)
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
                &self.raw,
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

    pub(crate) fn hyperlink(&self) -> Result<Option<String>, Error> {
        let mut len = 0;
        // SAFETY: null with zero length is Ghostty's documented sizing query.
        let first = unsafe {
            ffi::ghostty_grid_ref_hyperlink_uri(&self.raw, std::ptr::null_mut(), 0, &mut len)
        };
        if first == ffi::SUCCESS && len == 0 {
            return Ok(None);
        }
        if first != ffi::OUT_OF_SPACE {
            result_from_code(first)?;
        }
        let mut bytes = vec![0; len];
        // SAFETY: the buffer contains `len` writable bytes and the reference
        // remains valid while `&self` borrows `TerminalHandle`.
        result_from_code(unsafe {
            ffi::ghostty_grid_ref_hyperlink_uri(
                &self.raw,
                bytes.as_mut_ptr(),
                bytes.len(),
                &mut len,
            )
        })?;
        if len > bytes.len() {
            return Err(Error::OutOfSpace);
        }
        bytes.truncate(len);
        Ok(Some(
            String::from_utf8(bytes).map_err(|_| Error::InvalidUtf8)?,
        ))
    }

    fn style(&self) -> Result<ffi::Style, Error> {
        let mut style = ffi::Style::init();
        // SAFETY: `style` is a correctly initialized sized output and the
        // untracked reference has not been invalidated.
        result_from_code(unsafe { ffi::ghostty_grid_ref_style(&self.raw, &mut style) })?;
        Ok(style)
    }

    pub(crate) fn read_cell(&self) -> Result<CellSnapshot, Error> {
        let raw_cell = self.query_cell()?;
        let (width, continuation) = cell_wide(raw_cell)?;
        Ok(CellSnapshot {
            grapheme: self.grapheme()?,
            width,
            continuation,
            style: normalize_cell_style(raw_cell, self.style()?)?,
            hyperlink: if cell_has_hyperlink(raw_cell)? {
                self.hyperlink()?
            } else {
                None
            },
        })
    }
}

fn terminal_query<T>(handle: &TerminalHandle, tag: ffi::TerminalData) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: private callers in this module pair each tag with the output
    // type documented by Ghostty, and the owned terminal handle is valid.
    let result =
        unsafe { ffi::ghostty_terminal_get(handle.as_ptr(), tag, value.as_mut_ptr().cast()) };
    result_from_code(result)?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

fn snapshot_bytes(handle: &TerminalHandle) -> Result<Vec<u8>, Error> {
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

fn continuation_bytes(handle: &TerminalHandle) -> Result<Vec<u8>, Error> {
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

fn terminal_has_continuation(handle: &TerminalHandle) -> Result<bool, Error> {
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

fn terminal_string(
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

fn terminal_mode(handle: &TerminalHandle, mode: ffi::Mode) -> Result<bool, Error> {
    // SAFETY: `handle` owns a valid Ghostty terminal handle.
    unsafe { terminal_mode_raw(handle.as_ptr(), mode) }
}

/// # Safety
/// `terminal` must be a valid, non-aliasing `ffi::Terminal` handle for the
/// duration of this synchronous query.
pub(crate) unsafe fn terminal_mode_raw(
    terminal: ffi::Terminal,
    mode: ffi::Mode,
) -> Result<bool, Error> {
    let mut config = ffi::TerminalModeConfig { mode, value: false };
    // SAFETY: the caller guarantees `terminal` is valid and the mode query
    // struct matches the frozen GhosttyTerminalModeConfig layout.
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

fn read_modes(handle: &TerminalHandle) -> Result<ModesSnapshot, Error> {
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

fn render_query<T>(handle: &RenderStateHandle, tag: ffi::RenderStateData) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    render_query_into(handle, tag, value.as_mut_ptr())?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

fn render_query_into<T>(
    handle: &RenderStateHandle,
    tag: ffi::RenderStateData,
    value: *mut T,
) -> Result<(), Error> {
    // SAFETY: private callers in this module pair each tag with its
    // documented output type.
    result_from_code(unsafe { ffi::ghostty_render_state_get(handle.as_ptr(), tag, value.cast()) })
}

// Ghostty stores erased cells' backgrounds in their content payload rather
// than their style ID. Both viewport and history readers must combine the two.
fn normalize_cell_style(cell: ffi::Cell, style: ffi::Style) -> Result<StyleSnapshot, Error> {
    let mut style = normalize_style(style)?;
    match cell_content(cell)? {
        CellContent::Codepoint(_) | CellContent::Grapheme => {}
        CellContent::BgPalette(index) => {
            style.background = ColorSnapshot::Indexed(index);
        }
        CellContent::BgRgb(r, g, b) => {
            style.background = ColorSnapshot::Rgb(r, g, b);
        }
    }
    Ok(style)
}

fn normalize_style(style: ffi::Style) -> Result<StyleSnapshot, Error> {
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

fn row_query<T>(row: ffi::Row, tag: ffi::RowData) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: the row came from a live cursor/grid-ref and private callers in
    // this module pair each tag with its documented output type.
    let result = unsafe { ffi::ghostty_row_get(row, tag, value.as_mut_ptr().cast()) };
    result_from_code(result)?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn row_is_wrapped(row: ffi::Row) -> Result<bool, Error> {
    row_query(row, ffi::ROW_DATA_WRAP)
}

pub(crate) fn row_has_grapheme(row: ffi::Row) -> Result<bool, Error> {
    row_query(row, ffi::ROW_DATA_GRAPHEME)
}

pub(crate) fn row_has_hyperlink(row: ffi::Row) -> Result<bool, Error> {
    row_query(row, ffi::ROW_DATA_HYPERLINK)
}

pub(crate) fn row_is_styled(row: ffi::Row) -> Result<bool, Error> {
    row_query(row, ffi::ROW_DATA_STYLED)
}

fn cell_query<T>(cell: ffi::Cell, tag: ffi::CellData) -> Result<T, Error> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: the cell came from a live cursor/grid-ref and private callers in
    // this module pair each tag with its documented output type.
    let result = unsafe { ffi::ghostty_cell_get(cell, tag, value.as_mut_ptr().cast()) };
    result_from_code(result)?;
    // SAFETY: success promises initialization of the correctly typed output.
    Ok(unsafe { value.assume_init() })
}

pub(crate) enum CellContent {
    Codepoint(u32),
    Grapheme,
    BgPalette(u8),
    BgRgb(u8, u8, u8),
}

pub(crate) fn cell_wide(cell: ffi::Cell) -> Result<(u8, bool), Error> {
    match cell_query::<ffi::CellWide>(cell, ffi::CELL_DATA_WIDE)? {
        ffi::CELL_WIDE_NARROW => Ok((1, false)),
        ffi::CELL_WIDE_WIDE => Ok((2, false)),
        ffi::CELL_WIDE_SPACER_TAIL | ffi::CELL_WIDE_SPACER_HEAD => Ok((0, true)),
        _ => Err(Error::InvalidValue),
    }
}

pub(crate) fn cell_content(cell: ffi::Cell) -> Result<CellContent, Error> {
    match cell_query::<ffi::CellContentTag>(cell, ffi::CELL_DATA_CONTENT_TAG)? {
        ffi::CELL_CONTENT_CODEPOINT => Ok(CellContent::Codepoint(cell_query(
            cell,
            ffi::CELL_DATA_CODEPOINT,
        )?)),
        ffi::CELL_CONTENT_CODEPOINT_GRAPHEME => Ok(CellContent::Grapheme),
        ffi::CELL_CONTENT_BG_COLOR_PALETTE => Ok(CellContent::BgPalette(cell_query(
            cell,
            ffi::CELL_DATA_COLOR_PALETTE,
        )?)),
        ffi::CELL_CONTENT_BG_COLOR_RGB => {
            let rgb = cell_query::<ffi::ColorRgb>(cell, ffi::CELL_DATA_COLOR_RGB)?;
            Ok(CellContent::BgRgb(rgb.r, rgb.g, rgb.b))
        }
        _ => Err(Error::InvalidValue),
    }
}

pub(crate) fn cell_has_hyperlink(cell: ffi::Cell) -> Result<bool, Error> {
    cell_query(cell, ffi::CELL_DATA_HAS_HYPERLINK)
}

pub(crate) fn allocation_failure_probe() -> Result<(), Error> {
    let allocator = ffi::Allocator {
        ctx: std::ptr::null_mut(),
        vtable: &FAILING_VTABLE,
    };
    let allocator_ptr = &allocator as *const ffi::Allocator;
    // SAFETY: `allocator_ptr` stays valid for the duration of this call, and
    // `results` is dropped before `allocator` if any constructor unexpectedly
    // succeeds with an allocation.
    let results = unsafe {
        [
            TerminalHandle::new_with_allocator(2, 2, allocator_ptr).map(|_| ()),
            RenderStateHandle::new_with_allocator(allocator_ptr).map(|_| ()),
            RowIteratorHandle::new_with_allocator(allocator_ptr).map(|_| ()),
            RowCellsHandle::new_with_allocator(allocator_ptr).map(|_| ()),
        ]
    };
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
