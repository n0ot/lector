//! Engine-independent scene, presentation shadow, renderer, and render oracle.
//!
//! These contracts keep source-terminal state separate from physical-terminal
//! presentation. Every renderer change can therefore be proved against a
//! second Ghostty terminal without trusting one exact VT serialization.

use crate::terminal::{
    Cell, Color, Cursor, CursorShape, GhosttyEngine, Row, ScreenIdentity, Style, TerminalDamage,
    TerminalEvent, TerminalGeometry, TerminalModes, TerminalOperation, TerminalSnapshot,
    UnderlineStyle, UpdateSummary,
};
use serde::Serialize;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt, fs,
    path::PathBuf,
    sync::Arc,
};

#[cfg(test)]
thread_local! {
    static COMPOSE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct SurfaceId(pub u64);

/// Stable identity of a logical view whose accessibility state can outlive a
/// particular scene composition.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ViewId(pub u64);

/// Monotonic version of a view's authoritative terminal model.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ViewRevision(pub u64);

/// Identity of one continuous accessibility-update context within a view.
///
/// Screen-identity and ownership handoffs start a new epoch without resetting
/// the view's monotonic presentation revision. Carrying this compact token in
/// a render receipt lets the view select only the parser evidence belonging to
/// that exact context, even when the live parser has already entered a newer
/// one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AccessibilityEpoch {
    pub generation: u64,
    pub start_revision: ViewRevision,
}

/// Program states with an on-demand location suffix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProgramActivity {
    Working,
    Blocked,
}

/// App identity and activity from the same root status report.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocationProgram {
    pub name: Option<String>,
    pub activity: Option<ProgramActivity>,
}

impl LocationProgram {
    fn app_title(&self, title: &str, fallback: &str) -> String {
        let name = self.name.as_deref().filter(|name| !name.is_empty());
        let subject = name.unwrap_or(fallback);
        if title.is_empty() {
            subject.to_owned()
        } else if subject.is_empty()
            || name.is_some_and(|name| {
                title
                    .as_bytes()
                    .windows(name.len())
                    .any(|part| part.eq_ignore_ascii_case(name.as_bytes()))
            })
        {
            title.to_owned()
        } else {
            format!("{subject} - {title}")
        }
    }

    fn describe(&self, title: &str, fallback: &str) -> String {
        self.with_activity(self.app_title(title, fallback))
    }

    pub(crate) fn describe_pane(
        &self,
        title: &str,
        position: &str,
        include_position: bool,
    ) -> String {
        let label = self.app_title(title, "");
        let label = if label.is_empty() {
            position.to_owned()
        } else if include_position || self.name.as_deref().unwrap_or_default().is_empty() {
            format!("{position}: {label}")
        } else {
            label
        };
        self.with_activity(label)
    }

    fn with_activity(&self, mut label: String) -> String {
        match self.activity {
            Some(ProgramActivity::Working) => label.push_str(" (working)"),
            Some(ProgramActivity::Blocked) => label.push_str(" (blocked)"),
            None => {}
        }
        label
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PresentedLocation {
    Terminal {
        view_id: ViewId,
        title: String,
        program: LocationProgram,
    },
    Pane {
        title: String,
        location: crate::tmux_model::TmuxLocation,
        program: LocationProgram,
    },
    TmuxPlaceholder(String),
    Named(String),
}

impl PresentedLocation {
    pub(crate) fn named(name: impl Into<String>) -> Self {
        Self::Named(name.into())
    }

    pub(crate) fn activation_label(&self) -> String {
        match self {
            Self::Terminal { title, .. } if !title.is_empty() => format!("terminal, {title}"),
            Self::Terminal { .. } => "terminal".to_owned(),
            Self::Pane { location, .. } => location.accessible_title(),
            Self::TmuxPlaceholder(label) | Self::Named(label) => label.clone(),
        }
    }

    pub(crate) fn announcement(&self, detailed: bool) -> String {
        match self {
            Self::Terminal { title, program, .. } => {
                let label = program.describe(title, "terminal");
                if detailed && program.name.is_some() {
                    format!("terminal, {label}")
                } else {
                    label
                }
            }
            Self::Pane {
                title,
                location,
                program,
            } => {
                let label = program.describe_pane(title, &location.window_position(), detailed);
                if detailed {
                    format!("tmux, {}, {label}", location.session_name)
                } else {
                    label
                }
            }
            Self::TmuxPlaceholder(_) if !detailed => "tmux".to_owned(),
            Self::TmuxPlaceholder(label) | Self::Named(label) => label.clone(),
        }
    }
}

/// The exact view state represented by one physically presented surface.
///
/// Visible state is retained with the render transaction. Scrollback is
/// revisioned separately and shared only when it changed, so accessibility
/// remains generation-exact without copying the full history every frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PresentedViewFrame {
    pub view_id: ViewId,
    pub revision: ViewRevision,
    pub surface_id: SurfaceId,
    /// Visible state for this render generation. Scrollback rows are carried
    /// separately so unchanged history can be shared instead of copied for
    /// every frame.
    pub snapshot: TerminalSnapshot,
    pub location_program: LocationProgram,
    pub history_revision: u64,
    /// Basis of the history carried or reused by this frame. This is separate
    /// from visible geometry because compositor transitions may fit an older
    /// committed viewport to a newly resized surface without reflowing its
    /// still-committed history.
    pub history_basis: PresentedHistoryBasis,
    pub history: Option<Arc<PresentedHistoryDelta>>,
    /// Selects the bounded, view-owned accessibility evidence ending at
    /// `revision`. The evidence itself stays out of replaceable render frames,
    /// avoiding a clone of a growing update summary on every enqueue.
    pub accessibility_epoch: AccessibilityEpoch,
    /// Application-requested suppressions represented by this exact frame.
    /// These travel with presentation so one tmux pane or render generation
    /// cannot affect another.
    pub application_auto_read_suppressed: bool,
    pub application_cursor_tracking_suppressed: bool,
    /// The source update for this exact revision ended at an explicit DEC
    /// 2026 synchronized-output close.
    pub synchronized_output_closed: bool,
    /// The source update ended at a hidden-to-visible cursor transition. This
    /// is painting provenance, not an application transaction or accessibility
    /// commit boundary.
    pub cursor_visibility_restored: bool,
}

/// Compact identity and absolute interval of one history generation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PresentedHistoryBasis {
    pub(crate) screen: ScreenIdentity,
    pub(crate) geometry: TerminalGeometry,
    pub(crate) origin: usize,
    pub(crate) extent: usize,
}

impl PresentedHistoryBasis {
    pub(crate) fn from_snapshot(snapshot: &TerminalSnapshot) -> Self {
        Self {
            screen: snapshot.screen,
            geometry: snapshot.geometry,
            origin: snapshot.history_origin,
            extent: snapshot.scrollback_extent,
        }
    }

    pub(crate) fn end(self) -> Option<usize> {
        self.origin.checked_add(self.extent)
    }
}

/// One exact, structurally shared history transition carried by a render
/// receipt. Coordinates are absolute within the monotonic history lineage.
/// `rows` replaces `[replace_from, origin + extent)`; an unchanged prefix is
/// shared logically with the preceding generation and never re-read from
/// Ghostty. Structural transitions use `full_replacement` and deliberately
/// discard that prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PresentedHistoryDelta {
    pub(crate) revision: u64,
    pub(crate) base_revision: u64,
    pub(crate) basis: PresentedHistoryBasis,
    pub(crate) replace_from: usize,
    pub(crate) rows: Arc<[Row]>,
    pub(crate) full_replacement: bool,
    pub(crate) previous: Option<Arc<PresentedHistoryDelta>>,
    pub(crate) depth: usize,
    pub(crate) retained_rows: usize,
}

/// Accessibility frames committed atomically with a physical render flush.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PresentedAccessibilityBundle {
    /// View which owns screen-relative accessibility commands for this scene.
    pub active_view: Option<ViewId>,
    /// The active view's title, context, and program activity captured with
    /// this scene. Controller titles can change without changing its ViewId.
    pub(crate) active_location: Option<PresentedLocation>,
    pub(crate) active_tmux_pane: Option<crate::tmux_model::TmuxPaneIdentity>,
    pub frames: Vec<PresentedViewFrame>,
}

/// Per-receipt routing table for bundles which contain multiple view frames.
///
/// Frame ownership is globally identified by [`ViewId`]. Building this table
/// once lets the view hierarchy walk each owned model exactly once instead of
/// scanning every pane for every frame. Single-frame bundles deliberately use
/// their allocation-free targeted routing path instead.
pub(crate) struct PresentedFrameIndex<'a> {
    frames: HashMap<ViewId, &'a PresentedViewFrame>,
}

impl<'a> PresentedFrameIndex<'a> {
    pub(crate) fn new(frames: &'a [PresentedViewFrame]) -> Self {
        let mut indexed = HashMap::with_capacity(frames.len());
        for frame in frames {
            let previous = indexed.insert(frame.view_id, frame);
            debug_assert!(
                previous.is_none(),
                "a presentation bundle must contain at most one frame per view"
            );
        }
        Self { frames: indexed }
    }

    pub(crate) fn get(&self, view_id: ViewId) -> Option<&'a PresentedViewFrame> {
        self.frames.get(&view_id).copied()
    }
}

impl PresentedAccessibilityBundle {
    pub fn new(active_view: Option<ViewId>, frames: Vec<PresentedViewFrame>) -> Self {
        Self {
            active_view,
            active_location: None,
            active_tmux_pane: None,
            frames,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.active_view.is_none()
            && self.active_location.is_none()
            && self.active_tmux_pane.is_none()
            && self.frames.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct GridPoint {
    pub row: i32,
    pub col: i32,
}

impl GridPoint {
    pub const fn new(row: i32, col: i32) -> Self {
        Self { row, col }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct GridRect {
    pub origin: GridPoint,
    pub rows: u16,
    pub cols: u16,
}

impl GridRect {
    pub const fn new(origin: GridPoint, rows: u16, cols: u16) -> Self {
        Self { origin, rows, cols }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SceneSurface {
    pub id: SurfaceId,
    pub origin: GridPoint,
    pub snapshot: TerminalSnapshot,
}

impl SceneSurface {
    pub fn new(id: SurfaceId, origin: GridPoint, snapshot: TerminalSnapshot) -> Self {
        Self {
            id,
            origin,
            snapshot,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SceneOverlay {
    pub surface: SceneSurface,
    pub z_index: i32,
}

impl SceneOverlay {
    pub fn new(surface: SceneSurface, z_index: i32) -> Self {
        Self { surface, z_index }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorOwner {
    Pane(SurfaceId),
    Overlay(SurfaceId),
    #[default]
    Hidden,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PixelFormat {
    Rgb,
    #[default]
    Rgba,
    GrayAlpha,
    Gray,
}

/// Image state observable on the outer terminal.
///
/// The digest is over the decoded, uncompressed pixel bytes. Keeping only the
/// digest in the presentation shadow makes oracle artifacts small while still
/// detecting replacement of an image with the same dimensions and IDs.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct PresentedImage {
    pub image_id: u32,
    pub placement_id: u32,
    pub image_number: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub rendered_pixel_width: u32,
    pub rendered_pixel_height: u32,
    pub format: PixelFormat,
    pub data_len: usize,
    pub data_digest: u64,
    pub grid_rect: GridRect,
    pub x_offset: u32,
    pub y_offset: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub z_index: i32,
    pub virtual_placement: bool,
    pub visible: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MediaLimits {
    pub maximum_image_bytes: usize,
    pub maximum_pane_bytes: usize,
    pub maximum_scene_bytes: usize,
    pub maximum_placements: usize,
}

impl Default for MediaLimits {
    fn default() -> Self {
        Self {
            maximum_image_bytes: 32 * 1024 * 1024,
            maximum_pane_bytes: 64 * 1024 * 1024,
            maximum_scene_bytes: 128 * 1024 * 1024,
            maximum_placements: 4096,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SceneImageUpload {
    pub owner: SurfaceId,
    pub image_id: u32,
    pub image_number: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub format: PixelFormat,
    pub data: Arc<[u8]>,
    pub data_digest: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct PresentedImageUpload {
    image_id: u32,
    pixel_width: u32,
    pixel_height: u32,
    format: PixelFormat,
    data_len: usize,
    data_digest: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MediaSyncReport {
    pub uploads_added: usize,
    pub uploads_removed: usize,
    pub placements_added: usize,
    pub placements_removed: usize,
}

#[derive(Clone, Debug)]
struct PaneImageUpload {
    image_number: u32,
    pixel_width: u32,
    pixel_height: u32,
    source_format: lector_ghostty::KittyImageFormatSnapshot,
    source_data_digest: u64,
    source_data: Arc<[u8]>,
    format: PixelFormat,
    data: Arc<[u8]>,
    data_digest: u64,
}

/// Retained, pane-scoped decoded media. Uploads are deduplicated independently
/// from their placement state so hiding or moving a placement never duplicates
/// its pixel payload.
pub struct PaneMediaStore {
    limits: MediaLimits,
    uploads: BTreeMap<u32, PaneImageUpload>,
    placements: Vec<PresentedImage>,
    total_bytes: usize,
}

impl PaneMediaStore {
    pub fn new(limits: MediaLimits) -> Self {
        Self {
            limits,
            uploads: BTreeMap::new(),
            placements: Vec::new(),
            total_bytes: 0,
        }
    }

    pub const fn animation_exposed_by_engine() -> bool {
        false
    }

    pub fn synchronize(
        &mut self,
        placements: &[lector_ghostty::KittyImagePlacementSnapshot],
    ) -> Result<MediaSyncReport, PresentationError> {
        if placements.len() > self.limits.maximum_placements {
            return Err(PresentationError::MediaLimitExceeded {
                resource: "placements",
                requested: placements.len(),
                limit: self.limits.maximum_placements,
            });
        }

        let mut uploads = BTreeMap::new();
        let mut normalized = Vec::with_capacity(placements.len());
        let mut total_bytes = 0usize;
        for placement in placements {
            let (format, digest) = match uploads.entry(placement.image_id) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let upload = self
                        .uploads
                        .get(&placement.image_id)
                        .filter(|existing| pane_upload_matches_source(existing, placement))
                        .map(|existing| PaneImageUpload {
                            image_number: placement.image_number,
                            pixel_width: placement.pixel_width,
                            pixel_height: placement.pixel_height,
                            source_format: placement.format,
                            source_data_digest: placement.data_digest,
                            source_data: Arc::clone(&placement.data),
                            format: existing.format,
                            data: Arc::clone(&existing.data),
                            data_digest: existing.data_digest,
                        })
                        .unwrap_or_else(|| pane_upload_from_ghostty(placement));
                    if upload.data.len() > self.limits.maximum_image_bytes {
                        return Err(PresentationError::MediaLimitExceeded {
                            resource: "image bytes",
                            requested: upload.data.len(),
                            limit: self.limits.maximum_image_bytes,
                        });
                    }
                    let format = upload.format;
                    let digest = upload.data_digest;
                    total_bytes = total_bytes.saturating_add(upload.data.len());
                    entry.insert(upload);
                    (format, digest)
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    let existing = entry.get();
                    if !pane_upload_matches_source(existing, placement) {
                        return Err(PresentationError::InconsistentMediaUpload(
                            placement.image_id,
                        ));
                    }
                    (existing.format, existing.data_digest)
                }
            };
            normalized.push(presented_image_from_ghostty(placement, format, digest));
        }
        if total_bytes > self.limits.maximum_pane_bytes {
            return Err(PresentationError::MediaLimitExceeded {
                resource: "pane image bytes",
                requested: total_bytes,
                limit: self.limits.maximum_pane_bytes,
            });
        }

        let report = MediaSyncReport {
            uploads_added: uploads
                .iter()
                .filter(|(id, upload)| {
                    self.uploads
                        .get(id)
                        .is_none_or(|existing| !pane_upload_matches(existing, upload))
                })
                .count(),
            uploads_removed: self
                .uploads
                .iter()
                .filter(|(id, upload)| {
                    uploads
                        .get(id)
                        .is_none_or(|replacement| !pane_upload_matches(upload, replacement))
                })
                .count(),
            placements_added: normalized
                .iter()
                .filter(|placement| !self.placements.contains(placement))
                .count(),
            placements_removed: self
                .placements
                .iter()
                .filter(|placement| !normalized.contains(placement))
                .count(),
        };
        self.uploads = uploads;
        self.placements = normalized;
        self.total_bytes = total_bytes;
        Ok(report)
    }

    pub fn append_to_scene(
        &self,
        owner: SurfaceId,
        origin: GridPoint,
        clip: GridRect,
        scene: &mut Scene,
    ) -> Result<(), PresentationError> {
        let existing_bytes = scene
            .image_uploads
            .iter()
            .map(|upload| upload.data.len())
            .sum::<usize>();
        let requested = existing_bytes.saturating_add(self.total_bytes);
        if requested > self.limits.maximum_scene_bytes {
            return Err(PresentationError::MediaLimitExceeded {
                resource: "scene image bytes",
                requested,
                limit: self.limits.maximum_scene_bytes,
            });
        }
        scene
            .image_uploads
            .extend(
                self.uploads
                    .iter()
                    .map(|(&image_id, upload)| SceneImageUpload {
                        owner,
                        image_id,
                        image_number: upload.image_number,
                        pixel_width: upload.pixel_width,
                        pixel_height: upload.pixel_height,
                        format: upload.format,
                        data: upload.data.clone(),
                        data_digest: upload.data_digest,
                    }),
            );
        for placement in &self.placements {
            let mut image = placement.clone();
            image.grid_rect.origin.row = image.grid_rect.origin.row.saturating_add(origin.row);
            image.grid_rect.origin.col = image.grid_rect.origin.col.saturating_add(origin.col);
            let Some(clipped) = clip_image_placement(&image, clip) else {
                continue;
            };
            scene.images.push(SceneImagePlacement {
                owner,
                image: clipped,
            });
        }
        Ok(())
    }

    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn upload_count(&self) -> usize {
        self.uploads.len()
    }

    pub fn placement_count(&self) -> usize {
        self.placements.len()
    }
}

fn pane_upload_matches(left: &PaneImageUpload, right: &PaneImageUpload) -> bool {
    left.pixel_width == right.pixel_width
        && left.pixel_height == right.pixel_height
        && left.format == right.format
        && left.data_digest == right.data_digest
}

fn pane_upload_matches_source(
    upload: &PaneImageUpload,
    placement: &lector_ghostty::KittyImagePlacementSnapshot,
) -> bool {
    upload.pixel_width == placement.pixel_width
        && upload.pixel_height == placement.pixel_height
        && upload.source_format == placement.format
        && upload.source_data_digest == placement.data_digest
        && Arc::ptr_eq(&upload.source_data, &placement.data)
}

fn pane_upload_from_ghostty(
    placement: &lector_ghostty::KittyImagePlacementSnapshot,
) -> PaneImageUpload {
    let (format, data, data_digest) =
        normalize_pixel_data(placement.format, &placement.data, placement.data_digest);
    PaneImageUpload {
        image_number: placement.image_number,
        pixel_width: placement.pixel_width,
        pixel_height: placement.pixel_height,
        source_format: placement.format,
        source_data_digest: placement.data_digest,
        source_data: Arc::clone(&placement.data),
        format,
        data,
        data_digest,
    }
}

/// A pane-scoped image placement in the logical scene. `owner` is retained
/// even when different panes reuse the same protocol image and placement IDs;
/// the renderer maps those namespaced IDs into the outer terminal's ID space.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct SceneImagePlacement {
    pub owner: SurfaceId,
    pub image: PresentedImage,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct TerminalWideEffects {
    pub title: Option<String>,
    pub working_directory: Option<String>,
    pub bell_count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Scene {
    pub geometry: TerminalGeometry,
    pub panes: Vec<SceneSurface>,
    pub overlays: Vec<SceneOverlay>,
    pub cursor_owner: CursorOwner,
    pub image_uploads: Vec<SceneImageUpload>,
    pub images: Vec<SceneImagePlacement>,
    pub effects: TerminalWideEffects,
}

impl Scene {
    pub fn new(geometry: TerminalGeometry) -> Self {
        Self {
            geometry,
            panes: Vec::new(),
            overlays: Vec::new(),
            cursor_owner: CursorOwner::Hidden,
            image_uploads: Vec::new(),
            images: Vec::new(),
            effects: TerminalWideEffects::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PresentedScene {
    geometry: TerminalGeometry,
    rows: Arc<Vec<Row>>,
    cursor: Cursor,
    cursor_owner: CursorOwner,
    screen: ScreenIdentity,
    modes: TerminalModes,
    title: Option<String>,
    working_directory: Option<String>,
    image_uploads: Vec<PresentedImageUpload>,
    images: Vec<PresentedImage>,
    bell_count: usize,
}

impl PresentedScene {
    pub fn blank(geometry: TerminalGeometry) -> Self {
        Self::with_rows(geometry, Arc::new(blank_rows(geometry)))
    }

    fn with_rows(geometry: TerminalGeometry, rows: Arc<Vec<Row>>) -> Self {
        Self {
            geometry,
            rows,
            cursor: Cursor {
                visible: false,
                ..Cursor::default()
            },
            cursor_owner: CursorOwner::Hidden,
            screen: ScreenIdentity::Primary,
            modes: TerminalModes::default(),
            title: None,
            working_directory: None,
            image_uploads: Vec::new(),
            images: Vec::new(),
            bell_count: 0,
        }
    }

    pub fn from_engine(engine: &GhosttyEngine) -> Result<Self, PresentationError> {
        let snapshot = engine.normalized_snapshot();
        let images: Vec<PresentedImage> = engine
            .kitty_image_placements()?
            .into_iter()
            .map(|placement| PresentedImage {
                image_id: placement.image_id,
                placement_id: placement.placement_id,
                image_number: placement.image_number,
                pixel_width: placement.pixel_width,
                pixel_height: placement.pixel_height,
                rendered_pixel_width: placement.rendered_pixel_width,
                rendered_pixel_height: placement.rendered_pixel_height,
                format: match placement.format {
                    lector_ghostty::KittyImageFormatSnapshot::Rgb => PixelFormat::Rgb,
                    lector_ghostty::KittyImageFormatSnapshot::Rgba => PixelFormat::Rgba,
                    lector_ghostty::KittyImageFormatSnapshot::GrayAlpha => PixelFormat::GrayAlpha,
                    lector_ghostty::KittyImageFormatSnapshot::Gray => PixelFormat::Gray,
                },
                data_len: placement.data.len(),
                data_digest: placement.data_digest,
                grid_rect: GridRect::new(
                    GridPoint::new(placement.viewport_row, placement.viewport_col),
                    u16::try_from(placement.grid_rows).unwrap_or(u16::MAX),
                    u16::try_from(placement.grid_cols).unwrap_or(u16::MAX),
                ),
                x_offset: placement.x_offset,
                y_offset: placement.y_offset,
                source_x: placement.source_x,
                source_y: placement.source_y,
                source_width: placement.source_width,
                source_height: placement.source_height,
                z_index: placement.z_index,
                virtual_placement: placement.virtual_placement,
                visible: placement.visible,
            })
            .collect();
        let mut image_uploads = images
            .iter()
            .map(|image| PresentedImageUpload {
                image_id: image.image_id,
                pixel_width: image.pixel_width,
                pixel_height: image.pixel_height,
                format: image.format,
                data_len: image.data_len,
                data_digest: image.data_digest,
            })
            .collect::<Vec<_>>();
        image_uploads.sort_by_key(|upload| upload.image_id);
        image_uploads.dedup();
        Ok(Self::from_snapshot_and_images(
            snapshot,
            image_uploads,
            images,
        ))
    }

    fn from_snapshot_and_images(
        snapshot: TerminalSnapshot,
        image_uploads: Vec<PresentedImageUpload>,
        images: Vec<PresentedImage>,
    ) -> Self {
        Self {
            geometry: snapshot.geometry,
            rows: snapshot.rows,
            cursor: snapshot.cursor,
            cursor_owner: CursorOwner::Hidden,
            screen: snapshot.screen,
            modes: snapshot.modes,
            title: snapshot.title,
            working_directory: snapshot.working_directory,
            image_uploads,
            images,
            bell_count: 0,
        }
    }

    pub fn compose(scene: &Scene) -> Result<Self, PresentationError> {
        #[cfg(test)]
        COMPOSE_CALLS.with(|calls| calls.set(calls.get() + 1));

        let mut panes = scene.panes.iter();
        let first = panes.next();
        let first_covers_scene = first.is_some_and(|surface| {
            surface.origin == GridPoint::new(0, 0)
                && surface.snapshot.geometry == scene.geometry
                && surface.snapshot.rows.len() == usize::from(scene.geometry.rows)
        });
        let rows = if first_covers_scene {
            first
                .expect("a covering first pane exists")
                .snapshot
                .rows
                .clone()
        } else {
            Arc::new(blank_rows(scene.geometry))
        };
        let mut presented = Self::with_rows(scene.geometry, rows);
        if let Some(first) = first
            && !first_covers_scene
        {
            let rows = Arc::make_mut(&mut presented.rows);
            blit_surface(rows, scene.geometry, first);
        }
        for pane in panes {
            let rows = Arc::make_mut(&mut presented.rows);
            blit_surface(rows, scene.geometry, pane);
        }

        let mut overlays: Vec<(usize, &SceneOverlay)> = scene.overlays.iter().enumerate().collect();
        overlays.sort_by_key(|(order, overlay)| (overlay.z_index, *order));
        for (_, overlay) in overlays {
            let rows = Arc::make_mut(&mut presented.rows);
            blit_surface(rows, scene.geometry, &overlay.surface);
        }

        presented.cursor_owner = scene.cursor_owner;
        if let Some(surface) = cursor_surface(scene) {
            presented.screen = surface.snapshot.screen;
            presented.modes = surface.snapshot.modes;
            let row = surface
                .origin
                .row
                .saturating_add(i32::from(surface.snapshot.cursor.row));
            let col = surface
                .origin
                .col
                .saturating_add(i32::from(surface.snapshot.cursor.col));
            let in_bounds = row >= 0
                && col >= 0
                && row < i32::from(scene.geometry.rows)
                && col < i32::from(scene.geometry.cols);
            presented.cursor = Cursor {
                row: u16::try_from(row.max(0)).unwrap_or(u16::MAX),
                col: u16::try_from(col.max(0)).unwrap_or(u16::MAX),
                visible: surface.snapshot.cursor.visible && in_bounds,
                shape: surface.snapshot.cursor.shape,
            };
        }
        presented.title.clone_from(&scene.effects.title);
        presented
            .working_directory
            .clone_from(&scene.effects.working_directory);
        if !scene.image_uploads.is_empty() || !scene.images.is_empty() {
            let image_ids = outer_image_ids(scene);
            presented.image_uploads = compose_image_uploads_with_ids(scene, &image_ids);
            presented.images = compose_image_records_with_ids(scene, &image_ids)
                .into_iter()
                .map(|record| record.image)
                .collect();
        }
        presented.bell_count = scene.effects.bell_count;
        Ok(presented)
    }

    pub const fn geometry(&self) -> TerminalGeometry {
        self.geometry
    }

    pub fn row_text(&self, row: u16) -> String {
        self.rows
            .get(usize::from(row))
            .map_or_else(String::new, Row::contents)
    }

    pub const fn cursor_owner(&self) -> CursorOwner {
        self.cursor_owner
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn working_directory(&self) -> Option<&str> {
        self.working_directory.as_deref()
    }

    /// Advances terminal-wide state which was flushed independently of a
    /// cell render. Keeping this shadow current prevents later scene diffs
    /// from treating an already-visible OSC effect as unpresented.
    pub(crate) fn apply_terminal_effect(&mut self, event: &TerminalEvent) {
        match event {
            TerminalEvent::TitleChanged(title) => self.title = Some(title.clone()),
            TerminalEvent::WorkingDirectoryChanged(directory) => {
                self.working_directory = Some(directory.clone());
            }
            TerminalEvent::Bell
            | TerminalEvent::ClipboardWrite { .. }
            | TerminalEvent::DesktopNotification { .. }
            | TerminalEvent::ProgressReport { .. }
            | TerminalEvent::Query(_)
            | TerminalEvent::PtyReply(_)
            | TerminalEvent::TerminalContextChanged
            | TerminalEvent::UnknownSequence { .. } => {}
        }
    }

    /// Preserves terminal-wide OSC title and working-directory state from a
    /// previously flushed presentation when adopting a render that omitted
    /// inline terminal effects.
    pub(crate) fn preserve_terminal_effects_from(&mut self, previous: &Self) {
        self.title.clone_from(&previous.title);
        self.working_directory
            .clone_from(&previous.working_directory);
    }

    pub fn images(&self) -> &[PresentedImage] {
        &self.images
    }

    pub const fn cursor(&self) -> Cursor {
        self.cursor
    }

    pub const fn screen(&self) -> ScreenIdentity {
        self.screen
    }

    pub fn into_terminal_snapshot(self) -> TerminalSnapshot {
        TerminalSnapshot {
            rows: self.rows,
            cursor: self.cursor,
            geometry: self.geometry,
            screen: self.screen,
            modes: self.modes,
            title: self.title,
            working_directory: self.working_directory,
            ..TerminalSnapshot::default()
        }
    }

    fn physically_matches(&self, other: &Self) -> bool {
        self.screen == other.screen && self.physical_fields_match(other)
    }

    fn physically_matches_in_owned_alternate(&self, other: &Self) -> bool {
        self.screen == ScreenIdentity::Alternate && self.physical_fields_match(other)
    }

    fn physical_fields_match(&self, other: &Self) -> bool {
        self.geometry == other.geometry
            && (Arc::ptr_eq(&self.rows, &other.rows)
                || rows_physically_match(&self.rows, &other.rows))
            && self.cursor == other.cursor
            && self.modes == other.modes
            && terminal_string_matches(&self.title, &other.title)
            && terminal_string_matches(&self.working_directory, &other.working_directory)
            && self.images == other.images
            && self.bell_count == other.bell_count
    }
}

fn terminal_string_matches(left: &Option<String>, right: &Option<String>) -> bool {
    left == right
        || left.as_deref().unwrap_or_default().is_empty()
            && right.as_deref().unwrap_or_default().is_empty()
}

fn rows_physically_match(left: &[Row], right: &[Row]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.wrapped == right.wrapped
                && (Arc::ptr_eq(&left.cells, &right.cells)
                    || left.cells.len() == right.cells.len()
                        && left
                            .cells
                            .iter()
                            .zip(right.cells.iter())
                            .all(|(left, right)| {
                                let left_blank = matches!(left.grapheme.as_ref(), "" | " ");
                                let right_blank = matches!(right.grapheme.as_ref(), "" | " ");
                                (left.grapheme == right.grapheme || left_blank && right_blank)
                                    && left.width == right.width
                                    && left.continuation == right.continuation
                                    && left.style == right.style
                                    && left.hyperlink == right.hyperlink
                            }))
        })
}

fn stable_digest(bytes: &[u8]) -> u64 {
    // FNV-1a is deterministic, tiny, and sufficient for regression identity;
    // this is not a security boundary.
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        digest ^= u64::from(*byte);
        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
    }
    digest
}

fn normalize_pixel_data(
    format: lector_ghostty::KittyImageFormatSnapshot,
    data: &Arc<[u8]>,
    source_digest: u64,
) -> (PixelFormat, Arc<[u8]>, u64) {
    match format {
        lector_ghostty::KittyImageFormatSnapshot::Rgb => {
            (PixelFormat::Rgb, Arc::clone(data), source_digest)
        }
        lector_ghostty::KittyImageFormatSnapshot::Rgba => {
            (PixelFormat::Rgba, Arc::clone(data), source_digest)
        }
        lector_ghostty::KittyImageFormatSnapshot::GrayAlpha => {
            let mut rgba = Vec::with_capacity(data.len().saturating_mul(2));
            for pair in data.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[pair[0], pair[0], pair[0], pair[1]]);
            }
            let digest = stable_digest(&rgba);
            (PixelFormat::Rgba, Arc::from(rgba), digest)
        }
        lector_ghostty::KittyImageFormatSnapshot::Gray => {
            let mut rgb = Vec::with_capacity(data.len().saturating_mul(3));
            for &gray in data.iter() {
                rgb.extend_from_slice(&[gray, gray, gray]);
            }
            let digest = stable_digest(&rgb);
            (PixelFormat::Rgb, Arc::from(rgb), digest)
        }
    }
}

fn presented_image_from_ghostty(
    placement: &lector_ghostty::KittyImagePlacementSnapshot,
    format: PixelFormat,
    data_digest: u64,
) -> PresentedImage {
    PresentedImage {
        image_id: placement.image_id,
        placement_id: placement.placement_id,
        image_number: placement.image_number,
        pixel_width: placement.pixel_width,
        pixel_height: placement.pixel_height,
        rendered_pixel_width: placement.rendered_pixel_width,
        rendered_pixel_height: placement.rendered_pixel_height,
        format,
        data_len: placement.data.len(),
        data_digest,
        grid_rect: GridRect::new(
            GridPoint::new(placement.viewport_row, placement.viewport_col),
            u16::try_from(placement.grid_rows).unwrap_or(u16::MAX),
            u16::try_from(placement.grid_cols).unwrap_or(u16::MAX),
        ),
        x_offset: placement.x_offset,
        y_offset: placement.y_offset,
        source_x: placement.source_x,
        source_y: placement.source_y,
        source_width: placement.source_width,
        source_height: placement.source_height,
        z_index: placement.z_index,
        virtual_placement: placement.virtual_placement,
        visible: placement.visible,
    }
}

fn clip_image_placement(image: &PresentedImage, clip: GridRect) -> Option<PresentedImage> {
    let intersection = intersect_rect(image.grid_rect, clip)?;
    let mut clipped = image.clone();
    let top_cells = intersection
        .origin
        .row
        .saturating_sub(image.grid_rect.origin.row)
        .max(0) as u32;
    let left_cells = intersection
        .origin
        .col
        .saturating_sub(image.grid_rect.origin.col)
        .max(0) as u32;
    let original_rows = u32::from(image.grid_rect.rows.max(1));
    let original_cols = u32::from(image.grid_rect.cols.max(1));
    let source_width = if image.source_width == 0 {
        image.pixel_width
    } else {
        image.source_width
    };
    let source_height = if image.source_height == 0 {
        image.pixel_height
    } else {
        image.source_height
    };
    let left_pixels = source_width.saturating_mul(left_cells) / original_cols;
    let top_pixels = source_height.saturating_mul(top_cells) / original_rows;
    let kept_width = (source_width.saturating_mul(u32::from(intersection.cols)) / original_cols)
        .max(u32::from(source_width > 0));
    let kept_height = (source_height.saturating_mul(u32::from(intersection.rows)) / original_rows)
        .max(u32::from(source_height > 0));
    clipped.grid_rect = intersection;
    clipped.source_x = clipped.source_x.saturating_add(left_pixels);
    clipped.source_y = clipped.source_y.saturating_add(top_pixels);
    clipped.source_width = kept_width;
    clipped.source_height = kept_height;
    if left_cells > 0 {
        clipped.x_offset = 0;
    }
    if top_cells > 0 {
        clipped.y_offset = 0;
    }
    clipped.rendered_pixel_width = clipped
        .rendered_pixel_width
        .saturating_mul(u32::from(intersection.cols))
        / original_cols;
    clipped.rendered_pixel_height = clipped
        .rendered_pixel_height
        .saturating_mul(u32::from(intersection.rows))
        / original_rows;
    if image.rendered_pixel_width > 0 {
        clipped.rendered_pixel_width = clipped.rendered_pixel_width.max(1);
    }
    if image.rendered_pixel_height > 0 {
        clipped.rendered_pixel_height = clipped.rendered_pixel_height.max(1);
    }
    Some(clipped)
}

fn intersect_rect(left: GridRect, right: GridRect) -> Option<GridRect> {
    let top = left.origin.row.max(right.origin.row);
    let left_col = left.origin.col.max(right.origin.col);
    let bottom = left
        .origin
        .row
        .saturating_add(i32::from(left.rows))
        .min(right.origin.row.saturating_add(i32::from(right.rows)));
    let right_col = left
        .origin
        .col
        .saturating_add(i32::from(left.cols))
        .min(right.origin.col.saturating_add(i32::from(right.cols)));
    (bottom > top && right_col > left_col).then(|| {
        GridRect::new(
            GridPoint::new(top, left_col),
            u16::try_from(bottom - top).unwrap_or(u16::MAX),
            u16::try_from(right_col - left_col).unwrap_or(u16::MAX),
        )
    })
}

fn subtract_image_placement(image: &PresentedImage, occluder: GridRect) -> Vec<PresentedImage> {
    let Some(intersection) = intersect_rect(image.grid_rect, occluder) else {
        return vec![image.clone()];
    };
    let image_bottom = image
        .grid_rect
        .origin
        .row
        .saturating_add(i32::from(image.grid_rect.rows));
    let image_right = image
        .grid_rect
        .origin
        .col
        .saturating_add(i32::from(image.grid_rect.cols));
    let intersection_bottom = intersection
        .origin
        .row
        .saturating_add(i32::from(intersection.rows));
    let intersection_right = intersection
        .origin
        .col
        .saturating_add(i32::from(intersection.cols));
    let candidates = [
        GridRect::new(
            image.grid_rect.origin,
            u16::try_from(intersection.origin.row - image.grid_rect.origin.row).unwrap_or(0),
            image.grid_rect.cols,
        ),
        GridRect::new(
            GridPoint::new(intersection_bottom, image.grid_rect.origin.col),
            u16::try_from(image_bottom - intersection_bottom).unwrap_or(0),
            image.grid_rect.cols,
        ),
        GridRect::new(
            GridPoint::new(intersection.origin.row, image.grid_rect.origin.col),
            intersection.rows,
            u16::try_from(intersection.origin.col - image.grid_rect.origin.col).unwrap_or(0),
        ),
        GridRect::new(
            GridPoint::new(intersection.origin.row, intersection_right),
            intersection.rows,
            u16::try_from(image_right - intersection_right).unwrap_or(0),
        ),
    ];
    candidates
        .into_iter()
        .filter(|rect| rect.rows > 0 && rect.cols > 0)
        .filter_map(|rect| clip_image_placement(image, rect))
        .collect()
}

#[derive(Clone)]
struct ComposedImage {
    owner: SurfaceId,
    source_image_id: u32,
    image: PresentedImage,
}

fn compose_image_uploads_with_ids(
    scene: &Scene,
    image_ids: &BTreeMap<(SurfaceId, u32, u64), u32>,
) -> Vec<PresentedImageUpload> {
    let mut uploads = BTreeMap::new();
    for upload in &scene.image_uploads {
        let key = (upload.owner, upload.image_id, upload.data_digest);
        let Some(&image_id) = image_ids.get(&key) else {
            continue;
        };
        uploads.insert(
            image_id,
            PresentedImageUpload {
                image_id,
                pixel_width: upload.pixel_width,
                pixel_height: upload.pixel_height,
                format: upload.format,
                data_len: upload.data.len(),
                data_digest: upload.data_digest,
            },
        );
    }
    uploads.into_values().collect()
}

fn outer_image_ids(scene: &Scene) -> BTreeMap<(SurfaceId, u32, u64), u32> {
    let mut keys = scene
        .image_uploads
        .iter()
        .map(|upload| (upload.owner, upload.image_id, upload.data_digest))
        .collect::<BTreeSet<_>>();
    for placement in &scene.images {
        let digest = scene
            .image_uploads
            .iter()
            .find(|upload| {
                upload.owner == placement.owner && upload.image_id == placement.image.image_id
            })
            .map_or(placement.image.data_digest, |upload| upload.data_digest);
        keys.insert((placement.owner, placement.image.image_id, digest));
    }

    let mut used = BTreeSet::new();
    keys.into_iter()
        .map(|key @ (owner, source_image_id, digest)| {
            let outer = allocate_outer_id(
                stable_namespace_seed(owner, source_image_id, digest, 0x494d_4147_4500_0001),
                &mut used,
            );
            (key, outer)
        })
        .collect()
}

fn compose_image_records_with_ids(
    scene: &Scene,
    image_ids: &BTreeMap<(SurfaceId, u32, u64), u32>,
) -> Vec<ComposedImage> {
    if scene.images.is_empty() {
        return Vec::new();
    }
    let scene_bounds = GridRect::new(
        GridPoint::new(0, 0),
        scene.geometry.rows,
        scene.geometry.cols,
    );
    let mut overlay_layers: Vec<(i32, usize, SurfaceId, GridRect)> = scene
        .overlays
        .iter()
        .enumerate()
        .map(|(order, overlay)| {
            (
                overlay.z_index,
                order,
                overlay.surface.id,
                GridRect::new(
                    overlay.surface.origin,
                    overlay.surface.snapshot.geometry.rows,
                    overlay.surface.snapshot.geometry.cols,
                ),
            )
        })
        .collect();
    overlay_layers.sort_by_key(|(z, order, _, _)| (*z, *order));

    let mut used_placement_ids = BTreeSet::new();
    let mut result = Vec::new();
    for placement in &scene.images {
        let Some(image) = clip_image_placement(&placement.image, scene_bounds) else {
            continue;
        };
        let owner_layer = overlay_layers
            .iter()
            .position(|(_, _, id, _)| *id == placement.owner);
        if !image.visible {
            continue;
        }
        let mut fragments = vec![image];
        for (index, (_, _, _, rect)) in overlay_layers.iter().enumerate() {
            if owner_layer.is_some_and(|owner| index <= owner) {
                continue;
            }
            fragments = fragments
                .iter()
                .flat_map(|fragment| subtract_image_placement(fragment, *rect))
                .collect();
            if fragments.is_empty() {
                break;
            }
        }
        let upload = scene.image_uploads.iter().find(|upload| {
            upload.owner == placement.owner && upload.image_id == placement.image.image_id
        });
        let digest = upload.map_or(placement.image.data_digest, |upload| upload.data_digest);
        let source_image_id = placement.image.image_id;
        let outer_image_id = image_ids[&(placement.owner, source_image_id, digest)];
        for mut fragment in fragments {
            if let Some(upload) = upload {
                fragment.data_len = upload.data.len();
                fragment.format = upload.format;
                fragment.pixel_width = upload.pixel_width;
                fragment.pixel_height = upload.pixel_height;
            }
            // Pane engines may not know the physical cell size even when the
            // outer terminal does. Kitty derives a placement's rendered pixel
            // dimensions from its cell rectangle in that case, so keep the
            // presentation shadow in the same physical units.
            if fragment.rendered_pixel_width == 0 && scene.geometry.cell_width_px > 0 {
                fragment.rendered_pixel_width =
                    u32::from(fragment.grid_rect.cols).saturating_mul(scene.geometry.cell_width_px);
            }
            if fragment.rendered_pixel_height == 0 && scene.geometry.cell_height_px > 0 {
                fragment.rendered_pixel_height = u32::from(fragment.grid_rect.rows)
                    .saturating_mul(scene.geometry.cell_height_px);
            }
            fragment.image_id = outer_image_id;
            fragment.placement_id = allocate_outer_id(
                stable_namespace_seed(
                    placement.owner,
                    placement.image.placement_id,
                    placement_fragment_digest(&fragment),
                    0x504c_4143_4500_0001,
                ),
                &mut used_placement_ids,
            );
            result.push(ComposedImage {
                owner: placement.owner,
                source_image_id,
                image: fragment,
            });
        }
    }
    result.sort_by_key(|record| {
        (
            record.image.z_index,
            record.image.image_id,
            record.image.placement_id,
        )
    });
    result
}

fn placement_fragment_digest(image: &PresentedImage) -> u64 {
    let mut bytes = [0u8; 41];
    bytes[0..4].copy_from_slice(&image.grid_rect.origin.row.to_le_bytes());
    bytes[4..8].copy_from_slice(&image.grid_rect.origin.col.to_le_bytes());
    bytes[8..10].copy_from_slice(&image.grid_rect.rows.to_le_bytes());
    bytes[10..12].copy_from_slice(&image.grid_rect.cols.to_le_bytes());
    bytes[12..16].copy_from_slice(&image.source_x.to_le_bytes());
    bytes[16..20].copy_from_slice(&image.source_y.to_le_bytes());
    bytes[20..24].copy_from_slice(&image.source_width.to_le_bytes());
    bytes[24..28].copy_from_slice(&image.source_height.to_le_bytes());
    bytes[28..32].copy_from_slice(&image.x_offset.to_le_bytes());
    bytes[32..36].copy_from_slice(&image.y_offset.to_le_bytes());
    bytes[36..40].copy_from_slice(&image.z_index.to_le_bytes());
    bytes[40] = u8::from(image.virtual_placement);
    stable_digest(&bytes)
}

fn stable_namespace_seed(owner: SurfaceId, source_id: u32, extra: u64, tag: u64) -> u64 {
    let mut bytes = [0u8; 28];
    bytes[..8].copy_from_slice(&owner.0.to_le_bytes());
    bytes[8..12].copy_from_slice(&source_id.to_le_bytes());
    bytes[12..20].copy_from_slice(&extra.to_le_bytes());
    bytes[20..].copy_from_slice(&tag.to_le_bytes());
    stable_digest(&bytes)
}

fn allocate_outer_id(seed: u64, used: &mut BTreeSet<u32>) -> u32 {
    let mut id = (seed as u32).max(1);
    while !used.insert(id) {
        id = id.wrapping_add(1).max(1);
    }
    id
}

fn blank_rows(geometry: TerminalGeometry) -> Vec<Row> {
    // Rows are copy-on-write, so every blank row can share one cell vector.
    let blank = Arc::new(vec![Cell::default(); usize::from(geometry.cols)]);
    Vec::from_fn(usize::from(geometry.rows), |_| Row {
        cells: Arc::clone(&blank),
        wrapped: false,
    })
}

fn blit_surface(target: &mut [Row], geometry: TerminalGeometry, surface: &SceneSurface) {
    let target_cols = i64::from(geometry.cols);
    let origin_col = i64::from(surface.origin.col);
    for (source_row_index, source_row) in surface.snapshot.rows.iter().enumerate() {
        let Ok(source_row_index) = i32::try_from(source_row_index) else {
            break;
        };
        let target_row = surface.origin.row.saturating_add(source_row_index);
        if target_row < 0 || target_row >= i32::from(geometry.rows) {
            continue;
        }
        let target_row = usize::try_from(target_row).expect("non-negative clipped row");
        let source_cols = i64::try_from(source_row.cells.len()).unwrap_or(i64::MAX);
        if origin_col == 0 && source_cols == target_cols {
            // Every target cell is overwritten by the same source cell, so
            // the row can share the source cells instead of copying them.
            target[target_row].cells = Arc::clone(&source_row.cells);
        } else {
            // Source columns whose target column lies inside the grid form
            // one contiguous range.
            let first = (-origin_col).max(0);
            let last = source_cols.min(target_cols - origin_col);
            // Do not detach shared cells for a row with no visible writes.
            if first < last {
                let source_range = usize::try_from(first).expect("non-negative source column")
                    ..usize::try_from(last).expect("non-negative source column");
                let target_start =
                    usize::try_from(origin_col + first).expect("non-negative clipped column");
                let target_cells = Arc::make_mut(&mut target[target_row].cells);
                target_cells[target_start..target_start + source_range.len()]
                    .clone_from_slice(&source_row.cells[source_range]);
            }
        }
        if surface.origin.col <= 0
            && surface
                .origin
                .col
                .saturating_add(i32::from(surface.snapshot.geometry.cols))
                >= i32::from(geometry.cols)
        {
            target[target_row].wrapped = source_row.wrapped;
        }
    }
}

fn cursor_surface(scene: &Scene) -> Option<&SceneSurface> {
    match scene.cursor_owner {
        CursorOwner::Pane(id) => scene.panes.iter().find(|surface| surface.id == id),
        CursorOwner::Overlay(id) => scene
            .overlays
            .iter()
            .find(|overlay| overlay.surface.id == id)
            .map(|overlay| &overlay.surface),
        CursorOwner::Hidden => None,
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneDamage {
    #[default]
    None,
    Full,
    Cursor,
    Resize {
        previous: TerminalGeometry,
        next: TerminalGeometry,
    },
    Surfaces(Vec<SurfaceId>),
    Regions(Vec<GridRect>),
    Operations {
        owner: SurfaceId,
        regions: Vec<GridRect>,
        operations: Vec<SceneOperation>,
    },
    Effects,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneOperation {
    ScrollUp { region: GridRect, count: u16 },
    ScrollDown { region: GridRect, count: u16 },
    InsertLines { region: GridRect, count: u16 },
    DeleteLines { region: GridRect, count: u16 },
    InsertChars { region: GridRect, count: u16 },
    DeleteChars { region: GridRect, count: u16 },
    EraseChars { region: GridRect },
    WriteRun { origin: GridPoint, text: String },
}

impl SceneDamage {
    pub fn regions(regions: impl IntoIterator<Item = GridRect>) -> Self {
        Self::Regions(
            regions
                .into_iter()
                .filter(|region| region.rows > 0 && region.cols > 0)
                .collect(),
        )
    }

    /// Map pane-local Ghostty row damage into compositor coordinates.
    pub fn from_terminal_damage(
        surface: &SceneSurface,
        damage: &TerminalDamage,
        scene_geometry: TerminalGeometry,
    ) -> Self {
        match damage {
            TerminalDamage::Full => Self::Full,
            TerminalDamage::None => Self::Cursor,
            TerminalDamage::Rows(ranges) => {
                let regions = ranges.iter().filter_map(|range| {
                    let start =
                        (*range.start()).min(surface.snapshot.geometry.rows.saturating_sub(1));
                    let end = (*range.end()).min(surface.snapshot.geometry.rows.saturating_sub(1));
                    if start > end {
                        return None;
                    }
                    clip_grid_rect(
                        GridRect::new(
                            GridPoint::new(
                                surface.origin.row.saturating_add(i32::from(start)),
                                surface.origin.col,
                            ),
                            end.saturating_sub(start).saturating_add(1),
                            surface.snapshot.geometry.cols,
                        ),
                        scene_geometry,
                    )
                });
                let result = Self::regions(regions);
                if matches!(&result, Self::Regions(regions) if regions.is_empty()) {
                    Self::Cursor
                } else {
                    result
                }
            }
        }
    }

    /// Preserve validated, non-authoritative operation hints alongside the
    /// ordinary dirty regions used when a structural fast path is unsafe.
    pub fn from_terminal_update(
        surface: &SceneSurface,
        update: &UpdateSummary,
        scene_geometry: TerminalGeometry,
    ) -> Self {
        if update.operations.is_empty() {
            return Self::from_terminal_damage(surface, &update.damage, scene_geometry);
        }
        let mut regions = terminal_damage_regions(surface, &update.damage, scene_geometry);
        let operations: Vec<_> = update
            .operations
            .iter()
            .map(|operation| map_terminal_operation(surface, operation))
            .collect();
        for operation in &operations {
            let region = scene_operation_region(operation);
            if let Some(region) = clip_grid_rect(region, scene_geometry) {
                regions.push(region);
            }
        }
        normalize_grid_regions(&mut regions);
        Self::Operations {
            owner: surface.id,
            regions,
            operations,
        }
    }

    /// Merge pane-local damage from one PTY drain without discarding its
    /// compositor bounds. Structural operation hints cannot be replayed
    /// across multiple owners, so their affected regions join the ordinary
    /// cell diff instead.
    pub fn from_terminal_updates<'a>(
        updates: impl IntoIterator<Item = (&'a SceneSurface, &'a UpdateSummary)>,
        scene_geometry: TerminalGeometry,
    ) -> Self {
        let mut regions = Vec::new();
        for (surface, update) in updates {
            regions.extend(terminal_damage_regions(
                surface,
                &update.damage,
                scene_geometry,
            ));
            for operation in &update.operations {
                let operation = map_terminal_operation(surface, operation);
                if let Some(region) =
                    clip_grid_rect(scene_operation_region(&operation), scene_geometry)
                {
                    regions.push(region);
                }
            }
        }
        normalize_grid_regions(&mut regions);
        if regions.is_empty() {
            Self::Cursor
        } else {
            Self::Regions(regions)
        }
    }
}

fn scene_operation_region(operation: &SceneOperation) -> GridRect {
    match operation {
        SceneOperation::ScrollUp { region, .. }
        | SceneOperation::ScrollDown { region, .. }
        | SceneOperation::InsertLines { region, .. }
        | SceneOperation::DeleteLines { region, .. }
        | SceneOperation::InsertChars { region, .. }
        | SceneOperation::DeleteChars { region, .. }
        | SceneOperation::EraseChars { region } => *region,
        SceneOperation::WriteRun { origin, text } => GridRect::new(
            *origin,
            1,
            text.chars().count().try_into().unwrap_or(u16::MAX),
        ),
    }
}

fn terminal_damage_regions(
    surface: &SceneSurface,
    damage: &TerminalDamage,
    scene_geometry: TerminalGeometry,
) -> Vec<GridRect> {
    match damage {
        TerminalDamage::None => Vec::new(),
        TerminalDamage::Full => clip_grid_rect(
            GridRect::new(
                surface.origin,
                surface.snapshot.geometry.rows,
                surface.snapshot.geometry.cols,
            ),
            scene_geometry,
        )
        .into_iter()
        .collect(),
        TerminalDamage::Rows(ranges) => ranges
            .iter()
            .filter_map(|range| {
                let start = (*range.start()).min(surface.snapshot.geometry.rows.saturating_sub(1));
                let end = (*range.end()).min(surface.snapshot.geometry.rows.saturating_sub(1));
                (start <= end)
                    .then(|| {
                        GridRect::new(
                            GridPoint::new(
                                surface.origin.row.saturating_add(i32::from(start)),
                                surface.origin.col,
                            ),
                            end.saturating_sub(start).saturating_add(1),
                            surface.snapshot.geometry.cols,
                        )
                    })
                    .and_then(|region| clip_grid_rect(region, scene_geometry))
            })
            .collect(),
    }
}

fn map_terminal_operation(surface: &SceneSurface, operation: &TerminalOperation) -> SceneOperation {
    let row_region = |top: u16, bottom: u16| {
        GridRect::new(
            GridPoint::new(
                surface.origin.row.saturating_add(i32::from(top)),
                surface.origin.col,
            ),
            bottom.saturating_sub(top).saturating_add(1),
            surface.snapshot.geometry.cols,
        )
    };
    let char_region = |row: u16, col: u16, count: Option<u16>| {
        GridRect::new(
            GridPoint::new(
                surface.origin.row.saturating_add(i32::from(row)),
                surface.origin.col.saturating_add(i32::from(col)),
            ),
            1,
            count.unwrap_or_else(|| surface.snapshot.geometry.cols.saturating_sub(col)),
        )
    };
    match operation {
        TerminalOperation::ScrollUp { top, bottom, count } => SceneOperation::ScrollUp {
            region: row_region(*top, *bottom),
            count: *count,
        },
        TerminalOperation::ScrollDown { top, bottom, count } => SceneOperation::ScrollDown {
            region: row_region(*top, *bottom),
            count: *count,
        },
        TerminalOperation::InsertLines { row, bottom, count } => SceneOperation::InsertLines {
            region: row_region(*row, *bottom),
            count: *count,
        },
        TerminalOperation::DeleteLines { row, bottom, count } => SceneOperation::DeleteLines {
            region: row_region(*row, *bottom),
            count: *count,
        },
        TerminalOperation::InsertChars { row, col, count } => SceneOperation::InsertChars {
            region: char_region(*row, *col, None),
            count: *count,
        },
        TerminalOperation::DeleteChars { row, col, count } => SceneOperation::DeleteChars {
            region: char_region(*row, *col, None),
            count: *count,
        },
        TerminalOperation::EraseChars { row, col, count } => SceneOperation::EraseChars {
            region: char_region(*row, *col, Some(*count)),
        },
        TerminalOperation::WriteRun { row, col, text } => SceneOperation::WriteRun {
            origin: GridPoint::new(
                surface.origin.row.saturating_add(i32::from(*row)),
                surface.origin.col.saturating_add(i32::from(*col)),
            ),
            text: text.clone(),
        },
    }
}

fn normalize_grid_regions(regions: &mut Vec<GridRect>) {
    regions.sort_unstable_by_key(|region| (region.origin.row, region.origin.col));
    regions.dedup();
}

fn clip_grid_rect(rect: GridRect, geometry: TerminalGeometry) -> Option<GridRect> {
    let top = rect.origin.row.max(0).min(i32::from(geometry.rows));
    let left = rect.origin.col.max(0).min(i32::from(geometry.cols));
    let bottom = rect
        .origin
        .row
        .saturating_add(i32::from(rect.rows))
        .max(0)
        .min(i32::from(geometry.rows));
    let right = rect
        .origin
        .col
        .saturating_add(i32::from(rect.cols))
        .max(0)
        .min(i32::from(geometry.cols));
    (bottom > top && right > left).then(|| {
        GridRect::new(
            GridPoint::new(top, left),
            u16::try_from(bottom - top).expect("clipped row extent fits u16"),
            u16::try_from(right - left).expect("clipped column extent fits u16"),
        )
    })
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OutputTransaction {
    pub resize: Option<TerminalGeometry>,
    pub bytes: Vec<u8>,
}

impl OutputTransaction {
    pub fn new(bytes: impl AsRef<[u8]>) -> Self {
        Self {
            resize: None,
            bytes: bytes.as_ref().to_vec(),
        }
    }

    pub fn with_resize(geometry: TerminalGeometry, bytes: impl AsRef<[u8]>) -> Self {
        Self {
            resize: Some(geometry),
            bytes: bytes.as_ref().to_vec(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RenderBatch {
    pub transactions: Vec<OutputTransaction>,
    pub predicted: PresentedScene,
}

impl RenderBatch {
    pub fn new(transactions: Vec<OutputTransaction>, predicted: PresentedScene) -> Self {
        Self {
            transactions,
            predicted,
        }
    }
}

pub trait RendererBackend {
    fn render(
        &mut self,
        scene: &Scene,
        damage: &SceneDamage,
        presented: &PresentedScene,
    ) -> Result<RenderBatch, PresentationError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RenderCapabilities {
    /// The outer terminal has explicitly reported support for DEC mode 2026.
    pub synchronized_output: bool,
    /// OSC 8 is supported by the outer terminal.
    pub hyperlinks: bool,
    /// Kitty graphics APC upload and placement commands are supported.
    pub kitty_graphics: bool,
    /// Kitty keyboard flags owned by Lector rather than the active child.
    /// These are composed into physical presentation without changing the
    /// child terminal model.
    pub kitty_keyboard_flags_floor: u8,
    /// Title, working-directory, and related effects are encoded inside render
    /// transactions. Scheduled mode disables this so typed scheduler work owns
    /// the physical effect boundary.
    pub inline_terminal_effects: bool,
}

impl Default for RenderCapabilities {
    fn default() -> Self {
        Self {
            synchronized_output: false,
            hyperlinks: true,
            kitty_graphics: false,
            kitty_keyboard_flags_floor: 0,
            inline_terminal_effects: true,
        }
    }
}

/// A correctness-first renderer that reconstructs the complete scene from
/// modeled terminal state. It never consumes or replays source application
/// bytes. It remains the correctness fallback for incremental presentation.
pub struct FullSceneVtRenderer {
    capabilities: RenderCapabilities,
}

impl FullSceneVtRenderer {
    pub const fn new(capabilities: RenderCapabilities) -> Self {
        Self { capabilities }
    }

    pub fn set_capabilities(&mut self, capabilities: RenderCapabilities) {
        self.capabilities = capabilities;
    }

    fn encode(
        &self,
        scene: &Scene,
        intended: &PresentedScene,
        retained_uploads: Option<&[PresentedImageUpload]>,
    ) -> Result<Vec<u8>, PresentationError> {
        let estimated_bytes = 256usize.saturating_add(
            usize::from(intended.geometry.rows)
                .saturating_mul(usize::from(intended.geometry.cols).saturating_add(32)),
        );
        let mut bytes = Vec::with_capacity(estimated_bytes);
        if self.capabilities.synchronized_output {
            bytes.extend_from_slice(b"\x1b[?2026h");
        }

        // The physical lifecycle owns one outer alternate screen for the
        // entire Lector session. `intended.screen` remains the active child
        // screen identity; changing it reconstructs that logical state here
        // without ever switching the host terminal's screen.
        // Establish a complete, capability-safe baseline. Horizontal margins
        // are reset while DECLRMM is enabled and then disabled again, avoiding
        // CSI s's save-cursor meaning outside that mode.
        bytes.extend_from_slice(b"\x1b[?6l\x1b[?7h\x1b[4l\x1b[r\x1b[?69h");
        write_csi_pair(&mut bytes, 1, usize::from(intended.geometry.cols), b's');
        bytes.extend_from_slice(b"\x1b[?69l\x1b[0m\x1b]8;;\x1b\\");
        if self.capabilities.kitty_graphics {
            if let Some(retained_uploads) = retained_uploads {
                // Placement state is rebuilt independently from the upload
                // cache. Unreferenced pixel data is explicitly released while
                // still-live pane uploads survive overlays and scene switches.
                bytes.extend_from_slice(b"\x1b_Ga=d,d=a\x1b\\");
                for stale in retained_uploads
                    .iter()
                    .filter(|upload| !intended.image_uploads.contains(upload))
                {
                    bytes.extend_from_slice(b"\x1b_Ga=d,d=I,i=");
                    push_u64(&mut bytes, u64::from(stale.image_id));
                    bytes.extend_from_slice(b"\x1b\\");
                }
            } else {
                // An uncertain physical shadow must discard unknown data as
                // well as placements before reconstructing the scene.
                bytes.extend_from_slice(b"\x1b_Ga=d,d=A\x1b\\");
            }
        }
        if retained_uploads.is_some() {
            // CSI 2 J is specified to delete intersecting Kitty resources in
            // supporting terminals. Rewriting every modeled cell provides the
            // same text reconciliation without discarding the upload cache.
            bytes.extend_from_slice(b"\x1b[H");
        } else {
            bytes.extend_from_slice(b"\x1b[2J\x1b[H");
        }

        if self.capabilities.inline_terminal_effects {
            write_terminal_string(&mut bytes, 2, intended.title.as_deref());
            write_terminal_string(&mut bytes, 7, intended.working_directory.as_deref());
        }
        write_full_rows(&mut bytes, intended);
        if self.capabilities.kitty_graphics {
            write_kitty_images(
                &mut bytes,
                scene,
                intended,
                retained_uploads.unwrap_or_default(),
            )?;
        }

        bytes.extend_from_slice(b"\x1b]8;;\x1b\\\x1b[0m");
        write_cursor(&mut bytes, intended.cursor);
        write_modes(
            &mut bytes,
            &intended.modes,
            self.capabilities.synchronized_output,
        );
        bytes.extend(std::iter::repeat_n(b'\x07', intended.bell_count));
        Ok(bytes)
    }

    fn render_composed_with_retained_uploads(
        &mut self,
        scene: &Scene,
        presented: &PresentedScene,
        intended: PresentedScene,
        retain_known_uploads: bool,
    ) -> Result<RenderBatch, PresentationError> {
        let retain_known_uploads = retain_known_uploads
            && presented.geometry == intended.geometry
            && presented.screen == intended.screen;
        let retained_uploads = retain_known_uploads.then_some(presented.image_uploads.as_slice());
        let bytes = self.encode(scene, &intended, retained_uploads)?;
        let transaction = if presented.geometry != scene.geometry {
            OutputTransaction::with_resize(scene.geometry, bytes)
        } else {
            OutputTransaction::new(bytes)
        };
        Ok(RenderBatch::new(vec![transaction], intended))
    }

    fn render_with_retained_uploads(
        &mut self,
        scene: &Scene,
        presented: &PresentedScene,
        retain_known_uploads: bool,
    ) -> Result<RenderBatch, PresentationError> {
        let mut predicted = PresentedScene::compose(scene)?;
        apply_render_capabilities(&mut predicted, self.capabilities);
        self.render_composed_with_retained_uploads(
            scene,
            presented,
            predicted,
            retain_known_uploads,
        )
    }
}

impl RendererBackend for FullSceneVtRenderer {
    fn render(
        &mut self,
        scene: &Scene,
        _damage: &SceneDamage,
        presented: &PresentedScene,
    ) -> Result<RenderBatch, PresentationError> {
        self.render_with_retained_uploads(scene, presented, false)
    }
}

fn apply_render_capabilities(presented: &mut PresentedScene, capabilities: RenderCapabilities) {
    presented.modes.kitty_keyboard_flags |= capabilities.kitty_keyboard_flags_floor;
    if !capabilities.hyperlinks
        && presented
            .rows
            .iter()
            .any(|row| row.cells.iter().any(|cell| cell.hyperlink.is_some()))
    {
        for row in Arc::make_mut(&mut presented.rows) {
            if row.cells.iter().any(|cell| cell.hyperlink.is_some()) {
                for cell in Arc::make_mut(&mut row.cells) {
                    cell.hyperlink = None;
                }
            }
        }
    }
    if !capabilities.kitty_graphics {
        presented.image_uploads.clear();
        presented.images.clear();
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RenderStrategy {
    #[default]
    Noop,
    Incremental,
    SemanticFastPath,
    FullFallback,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderStats {
    pub rows_considered: usize,
    pub cells_compared: usize,
    pub cells_emitted: usize,
    pub bytes_emitted: usize,
}

/// A physical-terminal renderer that treats Ghostty damage as a candidate
/// region, diffs only those cells against the confirmed presentation shadow,
/// and retains the full-scene renderer as its correctness fallback.
pub struct IncrementalVtRenderer {
    capabilities: RenderCapabilities,
    full: FullSceneVtRenderer,
    confirmed: Option<PresentedScene>,
    last_strategy: RenderStrategy,
    last_stats: RenderStats,
}

impl IncrementalVtRenderer {
    pub const fn new(capabilities: RenderCapabilities) -> Self {
        Self {
            capabilities,
            full: FullSceneVtRenderer::new(capabilities),
            confirmed: None,
            last_strategy: RenderStrategy::Noop,
            last_stats: RenderStats {
                rows_considered: 0,
                cells_compared: 0,
                cells_emitted: 0,
                bytes_emitted: 0,
            },
        }
    }

    pub fn set_capabilities(&mut self, capabilities: RenderCapabilities) {
        if self.capabilities != capabilities {
            self.invalidate();
        }
        self.capabilities = capabilities;
        self.full.set_capabilities(capabilities);
    }

    pub(crate) const fn capabilities(&self) -> RenderCapabilities {
        self.capabilities
    }

    /// Confirm that every byte in the preceding batch reached the physical
    /// terminal. Until confirmation, the next render uses the full fallback.
    pub fn confirm(&mut self, presented: &PresentedScene) {
        self.confirmed = Some(presented.clone());
    }

    /// Mark the physical shadow uncertain after a partial/failed write,
    /// suspend/resume, external corruption, or renderer exception.
    pub fn invalidate(&mut self) {
        self.confirmed = None;
    }

    /// Synchronizes the confirmed presentation shadow when standalone terminal
    /// effects flush independently of a cell render.
    pub(crate) fn apply_terminal_effect(&mut self, event: &TerminalEvent) {
        if let Some(confirmed) = &mut self.confirmed {
            confirmed.apply_terminal_effect(event);
        }
    }

    pub const fn last_strategy(&self) -> RenderStrategy {
        self.last_strategy
    }

    pub const fn last_stats(&self) -> RenderStats {
        self.last_stats
    }

    fn full_fallback(
        &mut self,
        scene: &Scene,
        presented: &PresentedScene,
        intended: PresentedScene,
        retain_known_uploads: bool,
    ) -> Result<RenderBatch, PresentationError> {
        self.last_strategy = RenderStrategy::FullFallback;
        let result = self.full.render_composed_with_retained_uploads(
            scene,
            presented,
            intended,
            retain_known_uploads,
        );
        match result {
            Ok(batch) => {
                self.last_stats = RenderStats {
                    rows_considered: usize::from(scene.geometry.rows),
                    cells_compared: usize::from(scene.geometry.rows)
                        .saturating_mul(usize::from(scene.geometry.cols)),
                    cells_emitted: usize::from(scene.geometry.rows)
                        .saturating_mul(usize::from(scene.geometry.cols)),
                    bytes_emitted: batch
                        .transactions
                        .iter()
                        .map(|transaction| transaction.bytes.len())
                        .sum(),
                };
                Ok(batch)
            }
            Err(error) => {
                self.invalidate();
                Err(error)
            }
        }
    }

    fn can_increment(
        &self,
        damage: &SceneDamage,
        presented: &PresentedScene,
        intended: &PresentedScene,
        confirmed_matches_presented: bool,
    ) -> bool {
        confirmed_matches_presented
            && presented.geometry == intended.geometry
            && presented.screen == intended.screen
            && presented.image_uploads == intended.image_uploads
            && presented.images == intended.images
            && !matches!(
                damage,
                SceneDamage::Full | SceneDamage::Resize { .. } | SceneDamage::Surfaces(_)
            )
    }

    fn incremental_batch(
        &mut self,
        damage: &SceneDamage,
        presented: &PresentedScene,
        intended: PresentedScene,
    ) -> IncrementalAttempt {
        let Some((transactions, stats, strategy)) =
            self.try_incremental_transactions(damage, presented, &intended)
        else {
            return IncrementalAttempt::Fallback(intended);
        };
        self.last_stats = stats;
        self.last_strategy = strategy;
        IncrementalAttempt::Batch(RenderBatch::new(transactions, intended))
    }

    fn try_incremental_transactions(
        &self,
        damage: &SceneDamage,
        presented: &PresentedScene,
        intended: &PresentedScene,
    ) -> Option<(Vec<OutputTransaction>, RenderStats, RenderStrategy)> {
        let mut row_candidates = vec![None::<(usize, usize)>; intended.rows.len()];
        let regions = match damage {
            SceneDamage::Regions(regions) | SceneDamage::Operations { regions, .. } => {
                Some(regions)
            }
            _ => None,
        };
        if let Some(regions) = regions {
            for region in regions {
                let Some(region) = clip_grid_rect(*region, intended.geometry) else {
                    continue;
                };
                let row_start = usize::try_from(region.origin.row).ok()?;
                let col_start = usize::try_from(region.origin.col).ok()?;
                let row_end = row_start.saturating_add(usize::from(region.rows));
                let col_end = col_start.saturating_add(usize::from(region.cols));
                for candidate in row_candidates.get_mut(row_start..row_end)? {
                    *candidate = Some(match *candidate {
                        Some((start, end)) => (start.min(col_start), end.max(col_end)),
                        None => (col_start, col_end),
                    });
                }
            }
        }

        let mut body = Vec::new();
        let mut stats = RenderStats::default();
        let mut wrote_cells = false;
        for (row_index, candidate) in row_candidates.into_iter().enumerate() {
            let Some((start, end)) = candidate else {
                continue;
            };
            let previous_row = presented.rows.get(row_index)?;
            let intended_row = intended.rows.get(row_index)?;
            // Wrap metadata is established by actual wrapping, not a direct VT
            // setter. A damaged wrapped row therefore uses the proven full
            // reconstruction path.
            if previous_row.wrapped || intended_row.wrapped {
                return None;
            }
            let end = end
                .min(previous_row.cells.len())
                .min(intended_row.cells.len());
            let start = start.min(end);
            stats.rows_considered = stats.rows_considered.saturating_add(1);
            stats.cells_compared = stats.cells_compared.saturating_add(end - start);
            let mut ranges = changed_cell_ranges(previous_row, intended_row, start, end);
            expand_and_merge_cell_ranges(&mut ranges, previous_row, intended_row);
            for (start, end) in ranges {
                write_incremental_run(&mut body, row_index, start, end, intended_row);
                stats.cells_emitted = stats.cells_emitted.saturating_add(end - start);
                wrote_cells = true;
            }
        }

        if self.capabilities.inline_terminal_effects {
            if !terminal_string_matches(&presented.title, &intended.title) {
                write_terminal_string(&mut body, 2, intended.title.as_deref());
            }
            if !terminal_string_matches(&presented.working_directory, &intended.working_directory) {
                write_terminal_string(&mut body, 7, intended.working_directory.as_deref());
            }
        }
        if presented.modes != intended.modes {
            write_mode_changes(&mut body, &presented.modes, &intended.modes);
        }
        if wrote_cells || presented.cursor != intended.cursor {
            write_cursor(&mut body, intended.cursor);
        }
        body.extend(std::iter::repeat_n(b'\x07', intended.bell_count));

        let bytes = if self.capabilities.synchronized_output && !body.is_empty() {
            let mut wrapped = Vec::with_capacity(body.len().saturating_add(16));
            wrapped.extend_from_slice(b"\x1b[?2026h");
            wrapped.extend_from_slice(&body);
            write_private_mode(&mut wrapped, 2026, intended.modes.synchronized_output);
            wrapped
        } else {
            body
        };
        stats.bytes_emitted = bytes.len();
        let strategy = if bytes.is_empty() {
            RenderStrategy::Noop
        } else {
            RenderStrategy::Incremental
        };
        let transactions = (!bytes.is_empty())
            .then(|| OutputTransaction::new(bytes))
            .into_iter()
            .collect();
        Some((transactions, stats, strategy))
    }

    fn semantic_batch(
        &mut self,
        scene: &Scene,
        owner: SurfaceId,
        operations: &[SceneOperation],
        presented: &PresentedScene,
        intended: PresentedScene,
    ) -> SemanticAttempt {
        if operations.is_empty()
            || scene.panes.len() != 1
            || !scene.overlays.is_empty()
            || scene.panes[0].id != owner
            || scene.panes[0].origin != GridPoint::new(0, 0)
            || scene.panes[0].snapshot.geometry != scene.geometry
            || !scene.images.is_empty()
        {
            return SemanticAttempt::NotApplicable(intended);
        }

        let mut working = presented.clone();
        let mut body = Vec::with_capacity(256);
        if self.capabilities.synchronized_output {
            body.extend_from_slice(b"\x1b[?2026h");
        }
        body.extend_from_slice(b"\x1b[?6l\x1b[?69l\x1b[0m\x1b]8;;\x1b\\");
        let mut repairs = Vec::new();
        for operation in operations {
            let result = apply_scene_operation(
                &mut working,
                &mut body,
                &mut repairs,
                operation,
                intended.geometry,
            );
            if !result {
                return SemanticAttempt::NotApplicable(intended);
            }
        }

        normalize_grid_regions(&mut repairs);
        let mut stats = RenderStats::default();
        if !repair_semantic_regions(&mut body, &mut working, &intended, &repairs, &mut stats) {
            return SemanticAttempt::Inconsistent(intended);
        }
        if !rows_physically_match(&working.rows, &intended.rows) {
            return SemanticAttempt::Inconsistent(intended);
        }

        if self.capabilities.inline_terminal_effects {
            if !terminal_string_matches(&presented.title, &intended.title) {
                write_terminal_string(&mut body, 2, intended.title.as_deref());
            }
            if !terminal_string_matches(&presented.working_directory, &intended.working_directory) {
                write_terminal_string(&mut body, 7, intended.working_directory.as_deref());
            }
        }
        if presented.modes != intended.modes {
            write_mode_changes(&mut body, &presented.modes, &intended.modes);
        }
        write_cursor(&mut body, intended.cursor);
        body.extend(std::iter::repeat_n(b'\x07', intended.bell_count));

        if self.capabilities.synchronized_output {
            write_private_mode(&mut body, 2026, intended.modes.synchronized_output);
        }
        stats.bytes_emitted = body.len();
        self.last_stats = stats;
        self.last_strategy = RenderStrategy::SemanticFastPath;
        SemanticAttempt::Batch(RenderBatch::new(
            vec![OutputTransaction::new(body)],
            intended,
        ))
    }
}

enum IncrementalAttempt {
    Batch(RenderBatch),
    Fallback(PresentedScene),
}

enum SemanticAttempt {
    Batch(RenderBatch),
    NotApplicable(PresentedScene),
    Inconsistent(PresentedScene),
}

impl RendererBackend for IncrementalVtRenderer {
    fn render(
        &mut self,
        scene: &Scene,
        damage: &SceneDamage,
        presented: &PresentedScene,
    ) -> Result<RenderBatch, PresentationError> {
        let mut intended = PresentedScene::compose(scene)?;
        apply_render_capabilities(&mut intended, self.capabilities);
        let confirmed_matches_presented = self.confirmed.as_ref().is_some_and(|confirmed| {
            confirmed.physically_matches(presented)
                && confirmed.image_uploads == presented.image_uploads
        });
        let full_damage = matches!(
            damage,
            SceneDamage::Full | SceneDamage::Resize { .. } | SceneDamage::Surfaces(_)
        );
        if confirmed_matches_presented
            && full_damage
            && presented.physically_matches(&intended)
            && presented.image_uploads == intended.image_uploads
        {
            self.last_stats = RenderStats::default();
            self.last_strategy = RenderStrategy::Noop;
            return Ok(RenderBatch::new(Vec::new(), intended));
        }
        if !self.can_increment(damage, presented, &intended, confirmed_matches_presented) {
            return self.full_fallback(scene, presented, intended, confirmed_matches_presented);
        }
        if let SceneDamage::Operations {
            owner, operations, ..
        } = damage
        {
            let only_writes = operations
                .iter()
                .all(|operation| matches!(operation, SceneOperation::WriteRun { .. }));
            let erase_and_write = operations
                .iter()
                .any(|operation| matches!(operation, SceneOperation::WriteRun { .. }))
                && operations.iter().all(|operation| {
                    matches!(
                        operation,
                        SceneOperation::WriteRun { .. } | SceneOperation::EraseChars { .. }
                    )
                });
            if only_writes || erase_and_write {
                return match self.incremental_batch(damage, presented, intended) {
                    IncrementalAttempt::Batch(batch) => {
                        if self.last_strategy == RenderStrategy::Incremental {
                            self.last_strategy = RenderStrategy::SemanticFastPath;
                        }
                        Ok(batch)
                    }
                    IncrementalAttempt::Fallback(intended) => {
                        self.full_fallback(scene, presented, intended, confirmed_matches_presented)
                    }
                };
            }
            match self.semantic_batch(scene, *owner, operations, presented, intended) {
                SemanticAttempt::Batch(batch) => return Ok(batch),
                SemanticAttempt::NotApplicable(intended) => {
                    return match self.incremental_batch(damage, presented, intended) {
                        IncrementalAttempt::Batch(batch) => Ok(batch),
                        IncrementalAttempt::Fallback(intended) => self.full_fallback(
                            scene,
                            presented,
                            intended,
                            confirmed_matches_presented,
                        ),
                    };
                }
                SemanticAttempt::Inconsistent(intended) => {
                    return self.full_fallback(
                        scene,
                        presented,
                        intended,
                        confirmed_matches_presented,
                    );
                }
            }
        }
        match self.incremental_batch(damage, presented, intended) {
            IncrementalAttempt::Batch(batch) => Ok(batch),
            IncrementalAttempt::Fallback(intended) => {
                self.full_fallback(scene, presented, intended, confirmed_matches_presented)
            }
        }
    }
}

fn apply_scene_operation(
    working: &mut PresentedScene,
    bytes: &mut Vec<u8>,
    repairs: &mut Vec<GridRect>,
    operation: &SceneOperation,
    geometry: TerminalGeometry,
) -> bool {
    let rows = Arc::make_mut(&mut working.rows);
    match operation {
        SceneOperation::ScrollUp { region, count }
        | SceneOperation::DeleteLines { region, count } => {
            let Some((top, bottom, left, right)) = exact_region(*region, geometry) else {
                return false;
            };
            if left != 0 || right != usize::from(geometry.cols) {
                return false;
            }
            let count = usize::from(*count).min(bottom.saturating_sub(top));
            if count == 0
                || (matches!(operation, SceneOperation::DeleteLines { .. })
                    && rows[top..bottom].iter().any(|row| row.wrapped))
            {
                return false;
            }
            shift_repair_rows(repairs, top, bottom, count, true);
            write_vertical_region(bytes, top, bottom);
            if matches!(operation, SceneOperation::DeleteLines { .. }) {
                write_absolute_cursor(bytes, top, 0);
                write_csi_u(bytes, count, b'M');
            } else {
                write_csi_u(bytes, count, b'S');
            }
            reset_vertical_region(bytes);
            if matches!(operation, SceneOperation::ScrollUp { .. }) {
                // Some terminals leave a soft-wrap marker on rows introduced
                // by SU. Clear those new rows explicitly before repairing
                // their cells; rows moved by the scroll retain their markers.
                for row in bottom - count..bottom {
                    write_absolute_cursor(bytes, row, 0);
                    bytes.extend_from_slice(b"\x1b[2K");
                }
            }
            rows[top..bottom].rotate_left(count);
            for row in &mut rows[bottom - count..bottom] {
                *row = blank_row(geometry.cols);
            }
            repairs.push(GridRect::new(
                GridPoint::new((bottom - count).try_into().unwrap_or(i32::MAX), 0),
                count.try_into().unwrap_or(u16::MAX),
                geometry.cols,
            ));
            true
        }
        SceneOperation::ScrollDown { region, count }
        | SceneOperation::InsertLines { region, count } => {
            let Some((top, bottom, left, right)) = exact_region(*region, geometry) else {
                return false;
            };
            if left != 0 || right != usize::from(geometry.cols) {
                return false;
            }
            let count = usize::from(*count).min(bottom.saturating_sub(top));
            if count == 0
                || (matches!(operation, SceneOperation::InsertLines { .. })
                    && rows[top..bottom].iter().any(|row| row.wrapped))
            {
                return false;
            }
            shift_repair_rows(repairs, top, bottom, count, false);
            write_vertical_region(bytes, top, bottom);
            if matches!(operation, SceneOperation::InsertLines { .. }) {
                write_absolute_cursor(bytes, top, 0);
                write_csi_u(bytes, count, b'L');
            } else {
                write_csi_u(bytes, count, b'T');
            }
            reset_vertical_region(bytes);
            if matches!(operation, SceneOperation::ScrollDown { .. }) {
                // Match the SU path above for rows introduced by SD.
                for row in top..top + count {
                    write_absolute_cursor(bytes, row, 0);
                    bytes.extend_from_slice(b"\x1b[2K");
                }
            }
            rows[top..bottom].rotate_right(count);
            for row in &mut rows[top..top + count] {
                *row = blank_row(geometry.cols);
            }
            repairs.push(GridRect::new(
                GridPoint::new(top.try_into().unwrap_or(i32::MAX), 0),
                count.try_into().unwrap_or(u16::MAX),
                geometry.cols,
            ));
            true
        }
        SceneOperation::InsertChars { region, count }
        | SceneOperation::DeleteChars { region, count } => {
            let Some((top, bottom, left, right)) = exact_region(*region, geometry) else {
                return false;
            };
            if bottom != top + 1 || right != usize::from(geometry.cols) {
                return false;
            }
            let row = &mut rows[top];
            if row.wrapped || row.cells[left..right].iter().any(cell_is_wide) {
                return false;
            }
            let count = usize::from(*count).min(right.saturating_sub(left));
            if count == 0 {
                return false;
            }
            let cells = Arc::make_mut(&mut row.cells);
            write_absolute_cursor(bytes, top, left);
            if matches!(operation, SceneOperation::InsertChars { .. }) {
                write_csi_u(bytes, count, b'@');
                cells[left..right].rotate_right(count);
                cells[left..left + count].fill(Cell::default());
                repairs.push(GridRect::new(
                    GridPoint::new(
                        top.try_into().unwrap_or(i32::MAX),
                        left.try_into().unwrap_or(i32::MAX),
                    ),
                    1,
                    count.try_into().unwrap_or(u16::MAX),
                ));
            } else {
                write_csi_u(bytes, count, b'P');
                cells[left..right].rotate_left(count);
                cells[right - count..right].fill(Cell::default());
                repairs.push(GridRect::new(
                    GridPoint::new(
                        top.try_into().unwrap_or(i32::MAX),
                        (right - count).try_into().unwrap_or(i32::MAX),
                    ),
                    1,
                    count.try_into().unwrap_or(u16::MAX),
                ));
            }
            true
        }
        SceneOperation::EraseChars { region } => {
            let Some((top, bottom, left, right)) = exact_region(*region, geometry) else {
                return false;
            };
            if bottom != top + 1 || rows[top].wrapped {
                return false;
            }
            write_absolute_cursor(bytes, top, left);
            write_csi_u(bytes, right - left, b'X');
            Arc::make_mut(&mut rows[top].cells)[left..right].fill(Cell::default());
            repairs.push(*region);
            true
        }
        SceneOperation::WriteRun { origin, text } => {
            if !text
                .bytes()
                .all(|byte| byte.is_ascii_graphic() || byte == b' ')
                || origin.row < 0
                || origin.col < 0
            {
                return false;
            }
            let cols = text.chars().count().try_into().unwrap_or(u16::MAX);
            let region = GridRect::new(*origin, 1, cols);
            let Some((top, _bottom, left, right)) = exact_region(region, geometry) else {
                return false;
            };
            write_absolute_cursor(bytes, top, left);
            bytes.extend_from_slice(text.as_bytes());
            for (cell, byte) in Arc::make_mut(&mut rows[top].cells)[left..right]
                .iter_mut()
                .zip(text.bytes())
            {
                let grapheme = borrowed_printable_ascii(byte)
                    .map_or_else(|| Cow::Owned(String::from(char::from(byte))), Cow::Borrowed);
                *cell = Cell {
                    grapheme,
                    ..Cell::default()
                };
            }
            repairs.push(region);
            true
        }
    }
}

fn exact_region(
    region: GridRect,
    geometry: TerminalGeometry,
) -> Option<(usize, usize, usize, usize)> {
    if clip_grid_rect(region, geometry) != Some(region) {
        return None;
    }
    let top = usize::try_from(region.origin.row).ok()?;
    let left = usize::try_from(region.origin.col).ok()?;
    Some((
        top,
        top.saturating_add(usize::from(region.rows)),
        left,
        left.saturating_add(usize::from(region.cols)),
    ))
}

fn shift_repair_rows(
    repairs: &mut Vec<GridRect>,
    top: usize,
    bottom: usize,
    count: usize,
    upward: bool,
) {
    let pending = std::mem::take(repairs);
    for repair in pending {
        for offset in 0..repair.rows {
            let row = repair.origin.row.saturating_add(i32::from(offset));
            let Ok(row_index) = usize::try_from(row) else {
                continue;
            };
            let shifted = if row_index < top || row_index >= bottom {
                Some(row_index)
            } else if upward {
                (row_index >= top.saturating_add(count)).then(|| row_index - count)
            } else {
                (row_index < bottom.saturating_sub(count)).then(|| row_index + count)
            };
            let Some(row_index) = shifted else {
                continue;
            };
            repairs.push(GridRect::new(
                GridPoint::new(row_index.try_into().unwrap_or(i32::MAX), repair.origin.col),
                1,
                repair.cols,
            ));
        }
    }
}

fn blank_row(cols: u16) -> Row {
    Row {
        cells: Arc::new(vec![Cell::default(); usize::from(cols)]),
        wrapped: false,
    }
}

fn cell_is_wide(cell: &Cell) -> bool {
    cell.continuation || cell.width > 1
}

fn borrowed_printable_ascii(byte: u8) -> Option<&'static str> {
    const PRINTABLE_ASCII: &str = " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";
    let index = usize::from(byte.checked_sub(b' ')?);
    PRINTABLE_ASCII.get(index..index + 1)
}

fn push_u64(bytes: &mut Vec<u8>, mut value: u64) {
    let mut buf = [0u8; 20];
    let mut index = buf.len();
    loop {
        index -= 1;
        buf[index] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    bytes.extend_from_slice(&buf[index..]);
}

fn push_usize(bytes: &mut Vec<u8>, value: usize) {
    push_u64(bytes, u64::try_from(value).unwrap_or(u64::MAX));
}

fn push_i32(bytes: &mut Vec<u8>, value: i32) {
    if value < 0 {
        bytes.push(b'-');
    }
    push_u64(bytes, u64::from(value.unsigned_abs()));
}

fn write_csi_u(bytes: &mut Vec<u8>, count: usize, suffix: u8) {
    bytes.extend_from_slice(b"\x1b[");
    push_usize(bytes, count);
    bytes.push(suffix);
}

fn write_csi_pair(bytes: &mut Vec<u8>, first: usize, second: usize, suffix: u8) {
    bytes.extend_from_slice(b"\x1b[");
    push_usize(bytes, first);
    bytes.push(b';');
    push_usize(bytes, second);
    bytes.push(suffix);
}

fn write_kitty_keyboard_flags(bytes: &mut Vec<u8>, flags: u8) {
    bytes.extend_from_slice(b"\x1b[=");
    push_usize(bytes, usize::from(flags));
    bytes.push(b'u');
}

fn write_vertical_region(bytes: &mut Vec<u8>, top: usize, bottom: usize) {
    write_csi_pair(bytes, top + 1, bottom, b'r');
}

fn reset_vertical_region(bytes: &mut Vec<u8>) {
    bytes.extend_from_slice(b"\x1b[r");
}

fn write_absolute_cursor(bytes: &mut Vec<u8>, row: usize, col: usize) {
    write_csi_pair(bytes, row + 1, col + 1, b'H');
}

fn repair_semantic_regions(
    bytes: &mut Vec<u8>,
    working: &mut PresentedScene,
    intended: &PresentedScene,
    regions: &[GridRect],
    stats: &mut RenderStats,
) -> bool {
    let mut candidates = vec![None::<(usize, usize)>; intended.rows.len()];
    for region in regions {
        let Some((top, bottom, left, right)) = exact_region(*region, intended.geometry) else {
            return false;
        };
        for candidate in &mut candidates[top..bottom] {
            *candidate = Some(match *candidate {
                Some((start, end)) => (start.min(left), end.max(right)),
                None => (left, right),
            });
        }
    }
    let rows = Arc::make_mut(&mut working.rows);
    for (row_index, candidate) in candidates.into_iter().enumerate() {
        let Some((left, right)) = candidate else {
            continue;
        };
        let Some(previous_row) = rows.get(row_index) else {
            return false;
        };
        let Some(intended_row) = intended.rows.get(row_index) else {
            return false;
        };
        if previous_row.wrapped != intended_row.wrapped {
            return false;
        }
        stats.rows_considered = stats.rows_considered.saturating_add(1);
        stats.cells_compared = stats.cells_compared.saturating_add(right - left);
        let mut ranges = changed_cell_ranges(previous_row, intended_row, left, right);
        expand_and_merge_cell_ranges(&mut ranges, previous_row, intended_row);
        for (start, end) in ranges {
            write_incremental_run(bytes, row_index, start, end, intended_row);
            stats.cells_emitted = stats.cells_emitted.saturating_add(end - start);
            Arc::make_mut(&mut rows[row_index].cells)[start..end]
                .clone_from_slice(&intended_row.cells[start..end]);
        }
    }
    true
}

fn changed_cell_ranges(
    previous: &Row,
    intended: &Row,
    start: usize,
    end: usize,
) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if Arc::ptr_eq(&previous.cells, &intended.cells) {
        return ranges;
    }
    let mut run_start = None;
    for col in start..end {
        let changed = !cells_physically_match(&previous.cells[col], &intended.cells[col]);
        match (run_start, changed) {
            (None, true) => run_start = Some(col),
            (Some(first), false) => {
                ranges.push((first, col));
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(first) = run_start {
        ranges.push((first, end));
    }
    ranges
}

fn expand_and_merge_cell_ranges(ranges: &mut Vec<(usize, usize)>, previous: &Row, intended: &Row) {
    let cols = previous.cells.len().min(intended.cells.len());
    for (start, end) in ranges.iter_mut() {
        while *start > 0
            && (previous.cells[*start].continuation || intended.cells[*start].continuation)
        {
            *start -= 1;
        }
        loop {
            let mut expanded = *end;
            for row in [previous, intended] {
                if *start < row.cells.len() {
                    expanded = expanded
                        .max(start.saturating_add(usize::from(row.cells[*start].width.max(1))));
                }
                while expanded < cols && row.cells[expanded].continuation {
                    expanded += 1;
                }
            }
            expanded = expanded.min(cols);
            if expanded == *end {
                break;
            }
            *end = expanded;
        }
    }
    ranges.sort_unstable_by_key(|range| range.0);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for range in ranges.drain(..) {
        if let Some(previous) = merged.last_mut()
            && range.0 <= previous.1
        {
            previous.1 = previous.1.max(range.1);
        } else {
            merged.push(range);
        }
    }
    *ranges = merged;
}

fn cells_physically_match(left: &Cell, right: &Cell) -> bool {
    let left_blank = matches!(left.grapheme.as_ref(), "" | " ");
    let right_blank = matches!(right.grapheme.as_ref(), "" | " ");
    (left.grapheme == right.grapheme || left_blank && right_blank)
        && left.width == right.width
        && left.continuation == right.continuation
        && left.style == right.style
        && left.hyperlink == right.hyperlink
}

fn write_incremental_run(bytes: &mut Vec<u8>, row: usize, start: usize, end: usize, cells: &Row) {
    write_absolute_cursor(bytes, row, start);
    bytes.extend_from_slice(b"\x1b[0m\x1b]8;;\x1b\\");
    let mut active_style = Style::default();
    let mut active_link: Option<&str> = None;
    for cell in &cells.cells[start..end] {
        if cell.continuation {
            continue;
        }
        let link = cell.hyperlink.as_deref();
        if link != active_link {
            write_hyperlink(bytes, link);
            active_link = link;
        }
        if cell.style != active_style {
            write_style(bytes, &cell.style);
            active_style.clone_from(&cell.style);
        }
        if cell.grapheme.is_empty() {
            bytes.push(b' ');
        } else {
            bytes.extend_from_slice(cell.grapheme.as_bytes());
        }
    }
    if active_link.is_some() {
        write_hyperlink(bytes, None);
    }
    bytes.extend_from_slice(b"\x1b[0m");
}

fn write_mode_changes(bytes: &mut Vec<u8>, previous: &TerminalModes, intended: &TerminalModes) {
    if previous.application_keypad != intended.application_keypad {
        bytes.extend_from_slice(if intended.application_keypad {
            b"\x1b="
        } else {
            b"\x1b>"
        });
    }
    for (mode, before, after) in [
        (1, previous.application_cursor, intended.application_cursor),
        (2004, previous.bracketed_paste, intended.bracketed_paste),
        (1004, previous.focus_reporting, intended.focus_reporting),
    ] {
        if before != after {
            write_private_mode(bytes, mode, after);
        }
    }
    if previous.mouse_protocol != intended.mouse_protocol
        || previous.mouse_encoding != intended.mouse_encoding
    {
        for mode in [9, 1000, 1002, 1003, 1005, 1006] {
            write_private_mode(bytes, mode, false);
        }
        let protocol = match intended.mouse_protocol {
            crate::terminal::MouseProtocol::None => None,
            crate::terminal::MouseProtocol::Press => Some(9),
            crate::terminal::MouseProtocol::PressRelease => Some(1000),
            crate::terminal::MouseProtocol::ButtonMotion => Some(1002),
            crate::terminal::MouseProtocol::AnyMotion => Some(1003),
        };
        if let Some(mode) = protocol {
            write_private_mode(bytes, mode, true);
        }
        match intended.mouse_encoding {
            crate::terminal::MouseEncoding::Default => {}
            crate::terminal::MouseEncoding::Utf8 => write_private_mode(bytes, 1005, true),
            crate::terminal::MouseEncoding::Sgr => write_private_mode(bytes, 1006, true),
        }
    }
    if previous.kitty_keyboard_flags != intended.kitty_keyboard_flags {
        write_kitty_keyboard_flags(bytes, intended.kitty_keyboard_flags);
    }
    if previous.synchronized_output != intended.synchronized_output {
        write_private_mode(bytes, 2026, intended.synchronized_output);
    }
}

const KITTY_BASE64_CHUNK_BYTES: usize = 4096;

fn write_kitty_images(
    bytes: &mut Vec<u8>,
    scene: &Scene,
    intended: &PresentedScene,
    retained_uploads: &[PresentedImageUpload],
) -> Result<(), PresentationError> {
    if scene.image_uploads.is_empty() && scene.images.is_empty() {
        if !intended.images.is_empty() {
            return Err(PresentationError::InconsistentComposedMedia);
        }
        return Ok(());
    }
    let image_ids = outer_image_ids(scene);
    let records = compose_image_records_with_ids(scene, &image_ids);
    if records.len() != intended.images.len()
        || records
            .iter()
            .zip(&intended.images)
            .any(|(record, image)| record.image != *image)
    {
        return Err(PresentationError::InconsistentComposedMedia);
    }
    let mut uploaded = BTreeSet::new();
    for upload in &scene.image_uploads {
        let image_id = image_ids[&(upload.owner, upload.image_id, upload.data_digest)];
        if !uploaded.insert(image_id) {
            continue;
        }
        let intended_upload = PresentedImageUpload {
            image_id,
            pixel_width: upload.pixel_width,
            pixel_height: upload.pixel_height,
            format: upload.format,
            data_len: upload.data.len(),
            data_digest: upload.data_digest,
        };
        if !retained_uploads.contains(&intended_upload) {
            write_kitty_upload(bytes, image_id, upload);
        }
    }
    for record in records {
        if !scene
            .image_uploads
            .iter()
            .any(|upload| upload.owner == record.owner && upload.image_id == record.source_image_id)
        {
            return Err(PresentationError::MissingMediaUpload {
                owner: record.owner,
                image_id: record.source_image_id,
            });
        }
        write_kitty_placement(bytes, &record.image);
    }
    Ok(())
}

fn write_kitty_upload(bytes: &mut Vec<u8>, image_id: u32, upload: &SceneImageUpload) {
    let encoded = crate::base64::encode(&upload.data);
    let format = match upload.format {
        PixelFormat::Rgb | PixelFormat::Gray => b"24",
        PixelFormat::Rgba | PixelFormat::GrayAlpha => b"32",
    };
    let raw = encoded.as_bytes();
    let total_chunks = if raw.is_empty() {
        1
    } else {
        raw.len().div_ceil(KITTY_BASE64_CHUNK_BYTES)
    };
    for index in 0..total_chunks {
        let start = index * KITTY_BASE64_CHUNK_BYTES;
        let end = (start + KITTY_BASE64_CHUNK_BYTES).min(raw.len());
        let chunk = &raw[start..end];
        let more = if index + 1 < total_chunks { b'1' } else { b'0' };
        if index == 0 {
            bytes.extend_from_slice(b"\x1b_Ga=t,t=d,f=");
            bytes.extend_from_slice(format);
            bytes.extend_from_slice(b",s=");
            push_u64(bytes, u64::from(upload.pixel_width));
            bytes.extend_from_slice(b",v=");
            push_u64(bytes, u64::from(upload.pixel_height));
            bytes.extend_from_slice(b",i=");
            push_u64(bytes, u64::from(image_id));
            bytes.extend_from_slice(b",q=2,m=");
            bytes.push(more);
            bytes.push(b';');
        } else {
            bytes.extend_from_slice(b"\x1b_Gm=");
            bytes.push(more);
            bytes.push(b';');
        }
        bytes.extend_from_slice(chunk);
        bytes.extend_from_slice(b"\x1b\\");
    }
}

fn write_kitty_placement(bytes: &mut Vec<u8>, image: &PresentedImage) {
    bytes.extend_from_slice(b"\x1b[");
    push_i32(bytes, image.grid_rect.origin.row.saturating_add(1));
    bytes.push(b';');
    push_i32(bytes, image.grid_rect.origin.col.saturating_add(1));
    bytes.extend_from_slice(b"H\x1b_Ga=p,i=");
    push_u64(bytes, u64::from(image.image_id));
    bytes.extend_from_slice(b",p=");
    push_u64(bytes, u64::from(image.placement_id));
    bytes.extend_from_slice(b",x=");
    push_u64(bytes, u64::from(image.source_x));
    bytes.extend_from_slice(b",y=");
    push_u64(bytes, u64::from(image.source_y));
    bytes.extend_from_slice(b",w=");
    push_u64(bytes, u64::from(image.source_width));
    bytes.extend_from_slice(b",h=");
    push_u64(bytes, u64::from(image.source_height));
    bytes.extend_from_slice(b",X=");
    push_u64(bytes, u64::from(image.x_offset));
    bytes.extend_from_slice(b",Y=");
    push_u64(bytes, u64::from(image.y_offset));
    bytes.extend_from_slice(b",c=");
    push_u64(bytes, u64::from(image.grid_rect.cols));
    bytes.extend_from_slice(b",r=");
    push_u64(bytes, u64::from(image.grid_rect.rows));
    bytes.extend_from_slice(b",C=1,U=");
    bytes.push(if image.virtual_placement { b'1' } else { b'0' });
    bytes.extend_from_slice(b",z=");
    push_i32(bytes, image.z_index);
    bytes.extend_from_slice(b";\x1b\\");
}

fn write_terminal_string(bytes: &mut Vec<u8>, code: u8, value: Option<&str>) {
    let value = value.unwrap_or_default();
    bytes.extend_from_slice(b"\x1b]");
    push_usize(bytes, usize::from(code));
    bytes.push(b';');
    bytes.extend(value.bytes().filter(|byte| *byte >= b' ' && *byte != 0x7f));
    bytes.extend_from_slice(b"\x1b\\");
}

fn write_full_rows(bytes: &mut Vec<u8>, intended: &PresentedScene) {
    for (row_index, row) in intended.rows.iter().enumerate() {
        if !row.wrapped {
            // A hard line may legitimately occupy the final column. Disable
            // autowrap while reconstructing it so the outer terminal does not
            // invent a soft-wrap marker that is absent from the source scene.
            bytes.extend_from_slice(b"\x1b[?7l");
        }
        write_row_at(bytes, row_index, row);
        if !row.wrapped {
            bytes.extend_from_slice(b"\x1b[?7h");
        }
        // Filling the final column leaves autowrap pending. One temporary cell
        // on the following row realizes Ghostty's wrap boundary; that cell is
        // overwritten when the following row is reconstructed.
        if row.wrapped && row_index + 1 < intended.rows.len() {
            bytes.push(b' ');
        }
    }

    // A last visible row can retain a wrap marker after scroll/reflow. Create
    // that state the same way a VT does naturally: wrap from the penultimate
    // row, hard-advance at the bottom, then reconstruct the scrolled scene.
    // Printing into the new bottom row preserves its wrap metadata.
    if intended.rows.len() >= 2 && intended.rows.last().is_some_and(|row| row.wrapped) {
        let last = intended.rows.len() - 1;
        write_csi_pair(bytes, last, usize::from(intended.geometry.cols), b'H');
        bytes.extend_from_slice(b"\x1b[0mXX\r\n");
        for (row_index, row) in intended.rows.iter().enumerate() {
            write_row_at(bytes, row_index, row);
            if row.wrapped && row_index < last {
                bytes.push(b' ');
            }
        }
    }
}

fn write_row_at(bytes: &mut Vec<u8>, row_index: usize, row: &Row) {
    write_absolute_cursor(bytes, row_index, 0);
    if !row.wrapped {
        // Repainting cells does not itself clear a pre-existing soft-wrap
        // marker on several terminals. EL resets that row metadata before the
        // complete hard line is reconstructed.
        bytes.extend_from_slice(b"\x1b[2K");
    }
    bytes.extend_from_slice(b"\x1b[0m");
    let mut active_style = Style::default();
    let mut active_link: Option<&str> = None;
    for cell in row.cells.iter() {
        if cell.continuation {
            continue;
        }
        let link = cell.hyperlink.as_deref();
        if link != active_link {
            write_hyperlink(bytes, link);
            active_link = link;
        }
        if cell.style != active_style {
            write_style(bytes, &cell.style);
            active_style.clone_from(&cell.style);
        }
        if cell.grapheme.is_empty() {
            bytes.push(b' ');
        } else {
            bytes.extend_from_slice(cell.grapheme.as_bytes());
        }
    }
    if active_link.is_some() {
        write_hyperlink(bytes, None);
    }
}

fn write_hyperlink(bytes: &mut Vec<u8>, link: Option<&str>) {
    bytes.extend_from_slice(b"\x1b]8;;");
    if let Some(link) = link {
        bytes.extend(link.bytes().filter(|byte| *byte >= b' ' && *byte != 0x7f));
    }
    bytes.extend_from_slice(b"\x1b\\");
}

fn write_style(bytes: &mut Vec<u8>, style: &Style) {
    bytes.extend_from_slice(b"\x1b[0");
    for enabled in [
        (style.bold, ";1"),
        (style.dim, ";2"),
        (style.italic, ";3"),
        (style.blink, ";5"),
        (style.inverse, ";7"),
        (style.invisible, ";8"),
        (style.strikethrough, ";9"),
        (style.overline, ";53"),
    ] {
        if enabled.0 {
            bytes.extend_from_slice(enabled.1.as_bytes());
        }
    }
    match style.underline {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => bytes.extend_from_slice(b";4:1"),
        UnderlineStyle::Double => bytes.extend_from_slice(b";4:2"),
        UnderlineStyle::Curly => bytes.extend_from_slice(b";4:3"),
        UnderlineStyle::Dotted => bytes.extend_from_slice(b";4:4"),
        UnderlineStyle::Dashed => bytes.extend_from_slice(b";4:5"),
    }
    write_color(bytes, style.foreground, 38);
    write_color(bytes, style.background, 48);
    write_color(bytes, style.underline_color, 58);
    bytes.push(b'm');
}

fn write_color(bytes: &mut Vec<u8>, color: Color, selector: u8) {
    match color {
        Color::Default => {}
        Color::Indexed(index) => {
            bytes.push(b';');
            push_usize(bytes, usize::from(selector));
            bytes.extend_from_slice(b";5;");
            push_usize(bytes, usize::from(index));
        }
        Color::Rgb(red, green, blue) => {
            bytes.push(b';');
            push_usize(bytes, usize::from(selector));
            bytes.extend_from_slice(b";2;");
            push_usize(bytes, usize::from(red));
            bytes.push(b';');
            push_usize(bytes, usize::from(green));
            bytes.push(b';');
            push_usize(bytes, usize::from(blue));
        }
    }
}

fn write_cursor(bytes: &mut Vec<u8>, cursor: Cursor) {
    write_csi_pair(
        bytes,
        usize::from(cursor.row.saturating_add(1)),
        usize::from(cursor.col.saturating_add(1)),
        b'H',
    );
    bytes.extend_from_slice(match cursor.shape {
        CursorShape::Block | CursorShape::BlockHollow => b"\x1b[2 q",
        CursorShape::Underline => b"\x1b[4 q",
        CursorShape::Bar => b"\x1b[6 q",
    });
    bytes.extend_from_slice(if cursor.visible {
        b"\x1b[?25h"
    } else {
        b"\x1b[?25l"
    });
}

fn write_modes(bytes: &mut Vec<u8>, modes: &TerminalModes, synchronized_wrapper: bool) {
    bytes.extend_from_slice(if modes.application_keypad {
        b"\x1b="
    } else {
        b"\x1b>"
    });
    write_private_mode(bytes, 1, modes.application_cursor);
    write_private_mode(bytes, 2004, modes.bracketed_paste);
    write_private_mode(bytes, 1004, modes.focus_reporting);
    for mode in [9, 1000, 1002, 1003, 1005, 1006] {
        write_private_mode(bytes, mode, false);
    }
    let mouse_mode = match modes.mouse_protocol {
        crate::terminal::MouseProtocol::None => None,
        crate::terminal::MouseProtocol::Press => Some(9),
        crate::terminal::MouseProtocol::PressRelease => Some(1000),
        crate::terminal::MouseProtocol::ButtonMotion => Some(1002),
        crate::terminal::MouseProtocol::AnyMotion => Some(1003),
    };
    if let Some(mode) = mouse_mode {
        write_private_mode(bytes, mode, true);
    }
    match modes.mouse_encoding {
        crate::terminal::MouseEncoding::Default => {}
        crate::terminal::MouseEncoding::Utf8 => write_private_mode(bytes, 1005, true),
        crate::terminal::MouseEncoding::Sgr => write_private_mode(bytes, 1006, true),
    }
    write_kitty_keyboard_flags(bytes, modes.kitty_keyboard_flags);
    if modes.synchronized_output {
        write_private_mode(bytes, 2026, true);
    } else if synchronized_wrapper {
        // This is deliberately last so the complete redraw is committed as a
        // single transaction on supporting terminals.
        write_private_mode(bytes, 2026, false);
    } else {
        // This is a state reset, not a structural wrapper. Terminals without
        // mode-2026 support safely ignore the unknown private mode.
        write_private_mode(bytes, 2026, false);
    }
}

fn write_private_mode(bytes: &mut Vec<u8>, mode: u16, enabled: bool) {
    bytes.extend_from_slice(b"\x1b[?");
    push_usize(bytes, usize::from(mode));
    bytes.push(if enabled { b'h' } else { b'l' });
}

#[derive(Debug, thiserror::Error)]
pub enum PresentationError {
    #[error("Ghostty render oracle: {0}")]
    Ghostty(#[from] lector_ghostty::Error),
    #[error("render oracle artifact I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("render oracle artifact serialization: {0}")]
    Json(#[from] serde_json::Error),
    #[error("media limit exceeded for {resource}: requested {requested}, limit {limit}")]
    MediaLimitExceeded {
        resource: &'static str,
        requested: usize,
        limit: usize,
    },
    #[error("image {0} was reported with inconsistent decoded payloads")]
    InconsistentMediaUpload(u32),
    #[error("scene media composition changed while encoding")]
    InconsistentComposedMedia,
    #[error("surface {owner:?} image {image_id} has a placement but no retained upload")]
    MissingMediaUpload { owner: SurfaceId, image_id: u32 },
}

pub struct RenderOracle {
    terminal: GhosttyEngine,
}

impl RenderOracle {
    pub fn new(geometry: TerminalGeometry) -> Result<Self, PresentationError> {
        let mut terminal = GhosttyEngine::new(geometry.rows, geometry.cols)?;
        terminal.resize_with_geometry(geometry)?;
        terminal.advance(b"\x1b[?1049h")?;
        Ok(Self { terminal })
    }

    pub fn verify(
        &mut self,
        case_name: &str,
        intended: &PresentedScene,
        batch: &RenderBatch,
    ) -> Result<(), OracleFailure> {
        let (initial, initial_error) = self.capture();
        if let Some(error) = initial_error {
            return Err(self.failure(
                case_name,
                initial.clone(),
                intended,
                batch,
                initial,
                vec![format!("initial outer-state capture failed: {error}")],
            ));
        }
        let mut observed_bells = 0usize;
        for transaction in &batch.transactions {
            if let Some(geometry) = transaction.resize
                && let Err(error) = self.terminal.resize_with_geometry(geometry)
            {
                let (resulting, capture_error) = self.capture();
                let mut mismatches = vec![format!("outer resize failed: {error}")];
                if let Some(error) = capture_error {
                    mismatches.push(format!("resulting outer-state capture failed: {error}"));
                }
                return Err(
                    self.failure(case_name, initial, intended, batch, resulting, mismatches)
                );
            }
            match self.terminal.advance(&transaction.bytes) {
                Ok(update) => observed_bells = observed_bells.saturating_add(update.effects.bells),
                Err(error) => {
                    let (resulting, capture_error) = self.capture();
                    let mut mismatches = vec![format!("outer terminal advance failed: {error}")];
                    if let Some(error) = capture_error {
                        mismatches.push(format!("resulting outer-state capture failed: {error}"));
                    }
                    return Err(
                        self.failure(case_name, initial, intended, batch, resulting, mismatches)
                    );
                }
            }
        }
        let (mut resulting, capture_error) = self.capture();
        resulting.bell_count = observed_bells;
        let mut mismatches = Vec::new();
        if let Some(error) = capture_error {
            mismatches.push(format!("resulting outer-state capture failed: {error}"));
        }
        if &batch.predicted != intended {
            mismatches.push("renderer prediction differs from intended scene".to_string());
        }
        if !resulting.physically_matches_in_owned_alternate(intended) {
            mismatches.push("outer terminal state differs from intended scene".to_string());
        }
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(self.failure(case_name, initial, intended, batch, resulting, mismatches))
        }
    }

    fn capture(&self) -> (PresentedScene, Option<PresentationError>) {
        match PresentedScene::from_engine(&self.terminal) {
            Ok(scene) => (scene, None),
            Err(error) => (
                PresentedScene::from_snapshot_and_images(
                    self.terminal.normalized_snapshot(),
                    Vec::new(),
                    Vec::new(),
                ),
                Some(error),
            ),
        }
    }

    fn failure(
        &self,
        case_name: &str,
        initial: PresentedScene,
        intended: &PresentedScene,
        batch: &RenderBatch,
        resulting: PresentedScene,
        mismatches: Vec<String>,
    ) -> OracleFailure {
        let path = oracle_artifact_path(case_name);
        let artifact = OracleFailureArtifact {
            case_name: case_name.to_owned(),
            initial_outer_state: initial,
            intended_scene: intended.clone(),
            emitted_transactions: batch.transactions.clone(),
            predicted_scene: batch.predicted.clone(),
            resulting_outer_state: resulting,
            mismatches: mismatches.clone(),
        };
        let write_error = write_oracle_artifact(&path, &artifact)
            .err()
            .map(|error| error.to_string());
        OracleFailure {
            artifact_path: path,
            mismatches,
            write_error,
        }
    }
}

#[derive(Serialize)]
struct OracleFailureArtifact {
    case_name: String,
    initial_outer_state: PresentedScene,
    intended_scene: PresentedScene,
    emitted_transactions: Vec<OutputTransaction>,
    predicted_scene: PresentedScene,
    resulting_outer_state: PresentedScene,
    mismatches: Vec<String>,
}

fn oracle_artifact_path(case_name: &str) -> PathBuf {
    let safe_name: String = case_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    PathBuf::from("target")
        .join("render-oracle-failures")
        .join(format!("{safe_name}.json"))
}

fn write_oracle_artifact(
    path: &PathBuf,
    artifact: &OracleFailureArtifact,
) -> Result<(), PresentationError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let encoded = serde_json::to_vec_pretty(artifact)?;
    fs::write(path, encoded)?;
    Ok(())
}

#[derive(Debug)]
pub struct OracleFailure {
    artifact_path: PathBuf,
    mismatches: Vec<String>,
    write_error: Option<String>,
}

impl OracleFailure {
    pub fn artifact_path(&self) -> &std::path::Path {
        &self.artifact_path
    }
}

impl fmt::Display for OracleFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "render oracle mismatch: {}; artifact: {}",
            self.mismatches.join("; "),
            self.artifact_path.display()
        )?;
        if let Some(error) = &self.write_error {
            write!(formatter, "; artifact write failed: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for OracleFailure {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LifecycleState {
    Inactive,
    Active,
    Suspended,
    ShutdownFence,
    Shutdown,
}

/// The unambiguous keyboard protocol Lector requests from its physical
/// terminal. ModifyOtherKeys mode 2 is the broadly implemented fallback for
/// terminals which do not advertise Kitty's progressive protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhysicalKeyboardProtocol {
    ModifyOtherKeys,
    Kitty,
}

impl PhysicalKeyboardProtocol {
    const KITTY_FLAGS: u8 = 1 | 4;

    pub const fn for_kitty_support(kitty_keyboard: bool) -> Self {
        if kitty_keyboard {
            Self::Kitty
        } else {
            Self::ModifyOtherKeys
        }
    }

    fn enable_bytes(self) -> &'static [u8] {
        match self {
            // xterm modifyOtherKeys mode 2 disambiguates every modified key
            // which has a legacy encoding. Unsupported terminals ignore it.
            Self::ModifyOtherKeys => b"\x1b[>4;2m",
            // Push one stack frame before requesting disambiguation and shifted
            // alternate keys; child-requested flags are composed into this frame.
            Self::Kitty => b"\x1b[>5u",
        }
    }

    pub const fn kitty_flags_floor(self) -> u8 {
        match self {
            Self::ModifyOtherKeys => 0,
            Self::Kitty => Self::KITTY_FLAGS,
        }
    }

    fn disable_bytes(self) -> &'static [u8] {
        match self {
            Self::ModifyOtherKeys => b"\x1b[>4;0m",
            Self::Kitty => b"\x1b[<u",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LifecycleTransaction {
    pub bytes: Vec<u8>,
    pub damage: SceneDamage,
}

/// Owns the host terminal's alternate screen and global modes for the complete
/// active Lector session. Child primary/alternate screens remain modeled state
/// and never change this physical container.
pub struct PhysicalTerminalLifecycle {
    state: LifecycleState,
    focus_was_enabled: Option<bool>,
    keyboard_protocol: PhysicalKeyboardProtocol,
    active_keyboard_protocol: Option<PhysicalKeyboardProtocol>,
}

impl PhysicalTerminalLifecycle {
    pub const fn new(focus_was_enabled: Option<bool>) -> Self {
        Self {
            state: LifecycleState::Inactive,
            focus_was_enabled,
            keyboard_protocol: PhysicalKeyboardProtocol::ModifyOtherKeys,
            active_keyboard_protocol: None,
        }
    }

    pub fn set_keyboard_protocol(&mut self, protocol: PhysicalKeyboardProtocol) {
        self.keyboard_protocol = protocol;
    }

    /// Move an already-active physical terminal to the newly selected
    /// protocol. This is needed when the Kitty capability probe completes
    /// after the initial conservative activation.
    pub fn reconfigure_keyboard_protocol(&mut self) -> LifecycleTransaction {
        if self.state != LifecycleState::Active
            || self.active_keyboard_protocol == Some(self.keyboard_protocol)
        {
            return LifecycleTransaction::default();
        }
        let mut bytes = Vec::new();
        if let Some(active) = self.active_keyboard_protocol {
            bytes.extend_from_slice(active.disable_bytes());
        }
        bytes.extend_from_slice(self.keyboard_protocol.enable_bytes());
        self.active_keyboard_protocol = Some(self.keyboard_protocol);
        LifecycleTransaction {
            bytes,
            damage: SceneDamage::Full,
        }
    }

    pub fn activate(&mut self) -> LifecycleTransaction {
        if self.state != LifecycleState::Inactive {
            return LifecycleTransaction::default();
        }
        self.state = LifecycleState::Active;
        self.active_keyboard_protocol = Some(self.keyboard_protocol);
        let mut bytes = b"\x1b[?1049h\x1b[?1004h\x1b[?2004h".to_vec();
        bytes.extend_from_slice(self.keyboard_protocol.enable_bytes());
        LifecycleTransaction {
            bytes,
            damage: SceneDamage::Full,
        }
    }

    pub fn suspend(&mut self) -> LifecycleTransaction {
        if self.state != LifecycleState::Active {
            return LifecycleTransaction::default();
        }
        let bytes = self.cleanup_bytes();
        self.active_keyboard_protocol = None;
        self.state = LifecycleState::Suspended;
        LifecycleTransaction {
            bytes,
            damage: SceneDamage::Full,
        }
    }

    pub fn resume(&mut self) -> LifecycleTransaction {
        if self.state != LifecycleState::Suspended {
            return LifecycleTransaction::default();
        }
        self.state = LifecycleState::Active;
        self.active_keyboard_protocol = Some(self.keyboard_protocol);
        let mut bytes = b"\x1b[?1049h\x1b[?1004h\x1b[?2004h".to_vec();
        bytes.extend_from_slice(self.keyboard_protocol.enable_bytes());
        LifecycleTransaction {
            bytes,
            damage: SceneDamage::Full,
        }
    }

    pub fn shutdown(&mut self) -> LifecycleTransaction {
        if self.state == LifecycleState::Shutdown {
            return LifecycleTransaction::default();
        }
        let bytes = match self.state {
            LifecycleState::Active => self.cleanup_bytes(),
            LifecycleState::ShutdownFence => b"\x1b[?1049l".to_vec(),
            LifecycleState::Inactive | LifecycleState::Suspended | LifecycleState::Shutdown => {
                Vec::new()
            }
        };
        self.active_keyboard_protocol = None;
        self.state = LifecycleState::Shutdown;
        LifecycleTransaction {
            bytes,
            damage: SceneDamage::None,
        }
    }

    /// Reset every owned mode and place DA1 after all output which may cause a
    /// terminal reply. The alternate screen remains active until the caller
    /// has consumed that reply or reached its bounded timeout.
    pub fn begin_shutdown_fence(&mut self) -> LifecycleTransaction {
        if self.state != LifecycleState::Active {
            return LifecycleTransaction::default();
        }
        let mut bytes = self.cleanup_modes_bytes();
        self.active_keyboard_protocol = None;
        self.state = LifecycleState::ShutdownFence;
        bytes.extend_from_slice(crate::terminal_protocol::SHUTDOWN_FENCE_QUERY);
        LifecycleTransaction {
            bytes,
            damage: SceneDamage::None,
        }
    }

    /// Release the alternate screen only after the shutdown fence has
    /// completed. Nothing emitted here is allowed to request another reply.
    pub fn finish_shutdown_fence(&mut self) -> LifecycleTransaction {
        if self.state != LifecycleState::ShutdownFence {
            return LifecycleTransaction::default();
        }
        self.state = LifecycleState::Shutdown;
        LifecycleTransaction {
            bytes: b"\x1b[?1049l".to_vec(),
            damage: SceneDamage::None,
        }
    }

    fn cleanup_bytes(&self) -> Vec<u8> {
        let mut bytes = self.cleanup_modes_bytes();
        bytes.extend_from_slice(b"\x1b[?1049l");
        bytes
    }

    fn cleanup_modes_bytes(&self) -> Vec<u8> {
        let mut bytes = b"\x1b[?2026l\x1b[0m\x1b]8;;\x1b\\\x1b>\x1b[?1l\x1b[?2004l\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[=0u".to_vec();
        // Always disable the fallback: an unsupported terminal ignores it,
        // while a late or misreported Kitty capability must not leave mode 2
        // behind. Pop only when Lector owns a Kitty stack frame.
        bytes.extend_from_slice(PhysicalKeyboardProtocol::ModifyOtherKeys.disable_bytes());
        if self.active_keyboard_protocol == Some(PhysicalKeyboardProtocol::Kitty) {
            bytes.extend_from_slice(PhysicalKeyboardProtocol::Kitty.disable_bytes());
        }
        bytes.extend_from_slice(b"\x1b[?25h");
        if !matches!(self.focus_was_enabled, Some(true)) {
            bytes.extend_from_slice(b"\x1b[?1004l");
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COMPOSE_CALLS, Color, Cursor, CursorOwner, CursorShape, FullSceneVtRenderer, GhosttyEngine,
        GridPoint, GridRect, IncrementalVtRenderer, OutputTransaction, PixelFormat, PresentedImage,
        PresentedScene, RenderBatch, RenderCapabilities, RenderOracle, RenderStrategy,
        RendererBackend, Scene, SceneDamage, SceneImageUpload, SceneOperation, SceneSurface,
        SurfaceId, TerminalEvent, TerminalGeometry, apply_scene_operation,
        placement_fragment_digest, stable_digest, write_absolute_cursor, write_color, write_cursor,
        write_kitty_keyboard_flags, write_kitty_placement, write_kitty_upload, write_private_mode,
        write_terminal_string, write_vertical_region,
    };
    use std::borrow::Cow;

    fn reset_compose_calls() -> usize {
        COMPOSE_CALLS.with(|calls| calls.replace(0))
    }

    fn take_compose_calls() -> usize {
        COMPOSE_CALLS.with(|calls| calls.replace(0))
    }

    fn single_pane_scene(engine: &GhosttyEngine) -> Scene {
        let snapshot = engine.normalized_snapshot();
        let mut scene = Scene::new(snapshot.geometry);
        scene.effects.title.clone_from(&snapshot.title);
        scene
            .effects
            .working_directory
            .clone_from(&snapshot.working_directory);
        scene.panes.push(SceneSurface::new(
            SurfaceId(1),
            GridPoint::new(0, 0),
            snapshot,
        ));
        scene.cursor_owner = CursorOwner::Pane(SurfaceId(1));
        scene
    }

    #[test]
    fn standalone_title_and_cwd_effects_preserve_incremental_confirmation() {
        let geometry = TerminalGeometry::from_cells(4, 24);
        let mut source = GhosttyEngine::new(geometry.rows, geometry.cols).expect("source engine");
        source
            .resize_with_geometry(geometry)
            .expect("set source geometry");
        source.advance(b"prompt$ ").expect("prime source");

        let initial_scene = single_pane_scene(&source);
        let mut renderer = IncrementalVtRenderer::new(RenderCapabilities {
            inline_terminal_effects: false,
            ..RenderCapabilities::default()
        });
        let blank = PresentedScene::blank(geometry);
        let initial = renderer
            .render(&initial_scene, &SceneDamage::Full, &blank)
            .expect("render initial full frame");
        let mut oracle = RenderOracle::new(geometry).expect("render oracle");
        oracle
            .verify("standalone-effect-initial", &initial.predicted, &initial)
            .expect("verify initial frame");
        renderer.confirm(&initial.predicted);
        let mut presented = initial.predicted;

        source
            .advance(b"\x1b]2;work title\x07\x1b]7;file://localhost/work\x1b\\")
            .expect("advance source with standalone osc");
        for event in [
            TerminalEvent::TitleChanged("work title".into()),
            TerminalEvent::WorkingDirectoryChanged("file://localhost/work".into()),
        ] {
            presented.apply_terminal_effect(&event);
            renderer.apply_terminal_effect(&event);
        }
        let osc_scene = single_pane_scene(&source);
        let osc_intended = PresentedScene::compose(&osc_scene).expect("compose osc state");
        oracle
            .verify(
                "standalone-effect-osc",
                &osc_intended,
                &RenderBatch::new(
                    vec![OutputTransaction::new(
                        b"\x1b]2;work title\x1b\\\x1b]7;file://localhost/work\x1b\\",
                    )],
                    osc_intended.clone(),
                ),
            )
            .expect("verify standalone osc bytes");

        let update = source.advance(b"X").expect("small text edit");
        let next_scene = single_pane_scene(&source);
        let damage =
            SceneDamage::from_terminal_damage(&next_scene.panes[0], &update.damage, geometry);
        let next_batch = renderer
            .render(&next_scene, &damage, &presented)
            .expect("render small text update");
        assert_eq!(renderer.last_strategy(), RenderStrategy::Incremental);
        let next_intended = PresentedScene::compose(&next_scene).expect("compose next state");
        oracle
            .verify("standalone-effect-next-text", &next_intended, &next_batch)
            .expect("verify incremental update after standalone effects");

        // An invalidated renderer must not fabricate confirmation from effects alone.
        renderer.invalidate();
        renderer.apply_terminal_effect(&TerminalEvent::TitleChanged("unconfirmed".into()));
        assert!(renderer.confirmed.is_none());
        let fallback_batch = renderer
            .render(&next_scene, &damage, &next_batch.predicted)
            .expect("render after invalidation");
        assert_eq!(renderer.last_strategy(), RenderStrategy::FullFallback);
        assert!(!fallback_batch.transactions.is_empty());
    }

    #[test]
    fn kitty_upload_preserves_standard_base64_binary_payloads() {
        for (data, encoded) in [
            (&b""[..], ""),
            (&b"\xfb"[..], "+w=="),
            (&b"\xfb\xff"[..], "+/8="),
            (&b"\xfb\xff\x00"[..], "+/8A"),
        ] {
            let upload = SceneImageUpload {
                owner: SurfaceId(1),
                image_id: 2,
                image_number: 0,
                pixel_width: 1,
                pixel_height: 1,
                format: PixelFormat::Rgba,
                data: data.into(),
                data_digest: 0,
            };
            let mut bytes = Vec::new();
            write_kitty_upload(&mut bytes, 2, &upload);
            assert_eq!(
                bytes,
                format!("\x1b_Ga=t,t=d,f=32,s=1,v=1,i=2,q=2,m=0;{encoded}\x1b\\").as_bytes()
            );
        }
    }

    #[test]
    fn incremental_full_fallback_paths_compose_once_and_match_oracle() {
        let geometry = TerminalGeometry::from_cells(4, 8);
        let mut source = GhosttyEngine::new(geometry.rows, geometry.cols).expect("source engine");
        source
            .resize_with_geometry(geometry)
            .expect("set source geometry");
        // Write a line longer than 8 cols so row 0 becomes soft-wrapped.
        source.advance(b"abcdefghij").expect("prime wrapped line");
        let wrapped_scene = single_pane_scene(&source);

        let capabilities = RenderCapabilities::default();
        let mut renderer = IncrementalVtRenderer::new(capabilities);
        let mut full_renderer = FullSceneVtRenderer::new(capabilities);
        let blank = PresentedScene::blank(geometry);
        let mut oracle = RenderOracle::new(geometry).expect("render oracle");

        let assert_single_compose_fallback =
            |renderer: &mut IncrementalVtRenderer,
             oracle: &mut RenderOracle,
             label: &str,
             scene: &Scene,
             damage: &SceneDamage,
             presented: &PresentedScene| {
                let _ = reset_compose_calls();
                let batch = renderer
                    .render(scene, damage, presented)
                    .expect("render fallback batch");
                assert_eq!(take_compose_calls(), 1);
                assert_eq!(renderer.last_strategy(), RenderStrategy::FullFallback);
                let expected = PresentedScene::compose(scene).expect("compose expected scene");
                assert_ne!(
                    &expected, presented,
                    "{label} should exercise a visible change"
                );
                assert_eq!(batch.predicted, expected);
                oracle
                    .verify(label, &expected, &batch)
                    .expect("verify fallback batch against independent expected scene");
                renderer.confirm(&batch.predicted);
                batch.predicted
            };

        // 1) Initial unconfirmed FullFallback composes once and matches FullSceneVtRenderer.
        let _ = reset_compose_calls();
        let initial = renderer
            .render(&wrapped_scene, &SceneDamage::Full, &blank)
            .expect("render initial full fallback");
        assert_eq!(take_compose_calls(), 1);
        assert_eq!(renderer.last_strategy(), RenderStrategy::FullFallback);
        let initial_expected =
            PresentedScene::compose(&wrapped_scene).expect("compose initial expected");
        let expected_full = full_renderer
            .render(&wrapped_scene, &SceneDamage::Full, &blank)
            .expect("render full reference");
        assert_eq!(initial.transactions, expected_full.transactions);
        assert_eq!(initial.predicted, initial_expected);
        oracle
            .verify("fallback-initial", &initial_expected, &initial)
            .expect("verify initial fallback");
        renderer.confirm(&initial.predicted);
        let mut presented = initial.predicted;

        // 2) Regions damage hitting a wrapped row falls back with one compose.
        source.advance(b"\x1b[1;1HZ").expect("edit wrapped row");
        let edited_scene = single_pane_scene(&source);
        let row0_damage = SceneDamage::regions([GridRect::new(GridPoint::new(0, 0), 1, 1)]);
        presented = assert_single_compose_fallback(
            &mut renderer,
            &mut oracle,
            "fallback-wrapped-region",
            &edited_scene,
            &row0_damage,
            &presented,
        );

        // 3) Operations WriteRun hitting a wrapped row falls back with one compose.
        source
            .advance(b"\x1b[1;2HY")
            .expect("write over wrapped row");
        let write_scene = single_pane_scene(&source);
        let write_damage = SceneDamage::Operations {
            owner: SurfaceId(1),
            regions: vec![GridRect::new(GridPoint::new(0, 1), 1, 1)],
            operations: vec![SceneOperation::WriteRun {
                origin: GridPoint::new(0, 1),
                text: "Y".to_string(),
            }],
        };
        presented = assert_single_compose_fallback(
            &mut renderer,
            &mut oracle,
            "fallback-wrapped-writerun",
            &write_scene,
            &write_damage,
            &presented,
        );

        // 4) Operations NotApplicable (partial-width scroll) -> incremental fallback on wrapped row.
        source
            .advance(b"\x1b[1;3HX")
            .expect("edit wrapped row for not-applicable fallback");
        let na_scene = single_pane_scene(&source);
        let not_applicable_damage = SceneDamage::Operations {
            owner: SurfaceId(1),
            regions: vec![GridRect::new(GridPoint::new(0, 0), 1, 4)],
            operations: vec![SceneOperation::ScrollUp {
                region: GridRect::new(GridPoint::new(0, 0), 2, 4),
                count: 1,
            }],
        };
        presented = assert_single_compose_fallback(
            &mut renderer,
            &mut oracle,
            "fallback-not-applicable",
            &na_scene,
            &not_applicable_damage,
            &presented,
        );

        // 5) Operations Inconsistent (scroll op does not match intended) -> one compose fallback.
        source
            .advance(b"\x1b[1;4HW")
            .expect("edit wrapped row for inconsistent fallback");
        let inc_scene = single_pane_scene(&source);
        let inconsistent_damage = SceneDamage::Operations {
            owner: SurfaceId(1),
            regions: vec![GridRect::new(GridPoint::new(0, 0), 4, 8)],
            operations: vec![SceneOperation::ScrollUp {
                region: GridRect::new(GridPoint::new(0, 0), 4, 8),
                count: 1,
            }],
        };
        let _ = assert_single_compose_fallback(
            &mut renderer,
            &mut oracle,
            "fallback-inconsistent",
            &inc_scene,
            &inconsistent_damage,
            &presented,
        );
    }

    #[test]
    fn vt_escape_encoders_match_exact_sequences_without_format_allocations() {
        let mut bytes = Vec::new();
        write_color(&mut bytes, Color::Default, 38);
        write_color(&mut bytes, Color::Indexed(0), 38);
        write_color(&mut bytes, Color::Indexed(255), 48);
        write_color(&mut bytes, Color::Rgb(1, 23, 255), 58);
        assert_eq!(bytes, b";38;5;0;48;5;255;58;2;1;23;255");

        bytes.clear();
        for (shape, visible, row, col, expected) in [
            (
                CursorShape::Block,
                true,
                0,
                0,
                &b"\x1b[1;1H\x1b[2 q\x1b[?25h"[..],
            ),
            (
                CursorShape::BlockHollow,
                false,
                3,
                9,
                b"\x1b[4;10H\x1b[2 q\x1b[?25l",
            ),
            (
                CursorShape::Underline,
                true,
                1,
                2,
                b"\x1b[2;3H\x1b[4 q\x1b[?25h",
            ),
            (
                CursorShape::Bar,
                false,
                u16::MAX,
                u16::MAX,
                b"\x1b[65535;65535H\x1b[6 q\x1b[?25l",
            ),
        ] {
            bytes.clear();
            write_cursor(
                &mut bytes,
                Cursor {
                    row,
                    col,
                    visible,
                    shape,
                },
            );
            assert_eq!(bytes, expected);
        }

        bytes.clear();
        write_private_mode(&mut bytes, 2026, true);
        write_private_mode(&mut bytes, 1004, false);
        write_vertical_region(&mut bytes, 2, 12);
        write_absolute_cursor(&mut bytes, 0, 9);
        write_kitty_keyboard_flags(&mut bytes, 15);
        write_terminal_string(&mut bytes, 2, Some("abc\x07def"));
        assert_eq!(
            bytes,
            b"\x1b[?2026h\x1b[?1004l\x1b[3;12r\x1b[1;10H\x1b[=15u\x1b]2;abcdef\x1b\\"
        );

        let image = PresentedImage {
            image_id: 11,
            placement_id: 22,
            grid_rect: GridRect::new(GridPoint::new(2, 4), 3, 5),
            source_x: 1,
            source_y: 2,
            source_width: 30,
            source_height: 40,
            x_offset: 6,
            y_offset: 7,
            z_index: -3,
            virtual_placement: true,
            ..PresentedImage::default()
        };
        bytes.clear();
        write_kitty_placement(&mut bytes, &image);
        assert_eq!(
            bytes,
            b"\x1b[3;5H\x1b_Ga=p,i=11,p=22,x=1,y=2,w=30,h=40,X=6,Y=7,c=5,r=3,C=1,U=1,z=-3;\x1b\\"
        );

        let mut raw_digest_input = [0u8; 41];
        raw_digest_input[0..4].copy_from_slice(&image.grid_rect.origin.row.to_le_bytes());
        raw_digest_input[4..8].copy_from_slice(&image.grid_rect.origin.col.to_le_bytes());
        raw_digest_input[8..10].copy_from_slice(&image.grid_rect.rows.to_le_bytes());
        raw_digest_input[10..12].copy_from_slice(&image.grid_rect.cols.to_le_bytes());
        raw_digest_input[12..16].copy_from_slice(&image.source_x.to_le_bytes());
        raw_digest_input[16..20].copy_from_slice(&image.source_y.to_le_bytes());
        raw_digest_input[20..24].copy_from_slice(&image.source_width.to_le_bytes());
        raw_digest_input[24..28].copy_from_slice(&image.source_height.to_le_bytes());
        raw_digest_input[28..32].copy_from_slice(&image.x_offset.to_le_bytes());
        raw_digest_input[32..36].copy_from_slice(&image.y_offset.to_le_bytes());
        raw_digest_input[36..40].copy_from_slice(&image.z_index.to_le_bytes());
        raw_digest_input[40] = u8::from(image.virtual_placement);
        assert_eq!(
            placement_fragment_digest(&image),
            stable_digest(&raw_digest_input)
        );

        // Multi-chunk Kitty upload emits m=1 for first chunk and m=0 for final chunk.
        let large_upload = SceneImageUpload {
            owner: SurfaceId(1),
            image_id: 9,
            image_number: 0,
            pixel_width: 64,
            pixel_height: 32,
            format: PixelFormat::Rgb,
            data: vec![0xab; 4096].into(),
            data_digest: 0,
        };
        bytes.clear();
        write_kitty_upload(&mut bytes, 9, &large_upload);
        let text = std::str::from_utf8(&bytes).expect("kitty upload is ASCII");
        assert!(text.starts_with("\x1b_Ga=t,t=d,f=24,s=64,v=32,i=9,q=2,m=1;"));
        assert!(text.contains("\x1b\\\x1b_Gm=0;"));
        assert!(text.ends_with("\x1b\\"));

        // WriteRun stores borrowed ASCII graphemes without allocating per cell.
        let geometry = TerminalGeometry::from_cells(2, 6);
        let mut working = PresentedScene::blank(geometry);
        let mut op_bytes = Vec::new();
        let mut repairs = Vec::new();
        assert!(apply_scene_operation(
            &mut working,
            &mut op_bytes,
            &mut repairs,
            &SceneOperation::WriteRun {
                origin: GridPoint::new(0, 1),
                text: "abc".to_string(),
            },
            geometry,
        ));
        assert_eq!(op_bytes, b"\x1b[1;2Habc");
        assert!(matches!(
            working.rows[0].cells[1].grapheme,
            Cow::Borrowed("a")
        ));
        assert!(matches!(
            working.rows[0].cells[2].grapheme,
            Cow::Borrowed("b")
        ));
        assert!(matches!(
            working.rows[0].cells[3].grapheme,
            Cow::Borrowed("c")
        ));
    }
}
