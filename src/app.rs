use crate::{
    application_accessibility::ApplicationAccessibilityPolicy,
    commands,
    keymap::Binding,
    output_scheduler::{DrainReport, OutputScheduler, OutputSchedulerConfig, ScheduledOutputClass},
    presentation::{
        CursorOwner, GridPoint, IncrementalVtRenderer, PhysicalKeyboardProtocol,
        PhysicalTerminalLifecycle, PresentedLocation, PresentedScene, RenderCapabilities,
        RendererBackend, Scene, SceneDamage, SceneOverlay, SceneSurface, SurfaceId, ViewId,
        ViewRevision,
    },
    screen_reader::{ScreenReader, TmuxBellMode},
    terminal::{ScreenIdentity, TerminalGeometry, UpdateSummary},
    terminal_input::KeyInput,
    terminal_protocol::{
        ApplicationReplyBroker, PhysicalTerminalProfile, ProbePolicy, StartupProbeBroker,
        TerminalEffectPolicy,
    },
    tmux_gateway::TmuxGatewayRouter,
    tmux_lifecycle::{ConnectionHierarchy, GatewayOrigin},
    tmux_model::TmuxTopology,
    view::View,
    views,
};
use anyhow::{Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    io::Write,
    sync::{Arc, LazyLock},
    time,
};
use terminput::{Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

mod deferred_tmux_output;
mod input;
mod input_pipeline;
use input_pipeline::*;
mod lua_automation;
mod paste;
mod presentation_coordinator;
use presentation_coordinator::*;
mod protocol;
mod pty;
mod tmux_coordinator;
use tmux_coordinator::*;
mod tmux_interaction;
mod tmux_pending;
use tmux_pending::{PendingTmuxPaneVisit, TmuxPaneVisit};
mod tmux_prefix;
mod view_stack;

use deferred_tmux_output::{DeferredTmuxOutput, EnqueueResult};
use lua_automation::LuaTask;

const ROOT_SOURCE: SurfaceId = SurfaceId(1);
const MAX_NESTED_TMUX_GATEWAYS: usize = 4_096;
const TMUX_TERMINATOR_TIMEOUT_MS: u128 = 1_000;
const TMUX_FORCE_ABANDON_GRACE_MS: u128 = 750;
const TMUX_SHUTDOWN_DETACH_TIMEOUT_MS: u128 = 200;
const TMUX_BELL_COALESCE_MS: u128 = 250;
const TMUX_RECOVERY_QUIET_MS: u128 = 100;
const TMUX_RECOVERY_HARD_DEADLINE_MS: u128 = 1_000;
const TMUX_FLOW_RETRY_BASE_MS: u128 = 100;
const TMUX_FLOW_RETRY_MAX_MS: u128 = 2_000;
const TMUX_HIDDEN_IMMEDIATE_BUDGET_BYTES: usize = 4 * 1024;
const TMUX_BACKGROUND_DRAIN_BUDGET_BYTES: usize = 4 * 1024;
const TMUX_BACKGROUND_PAUSE_THRESHOLD_BYTES: usize = 16 * 1024;
const TMUX_PANE_OUTPUT_COALESCE_LIMIT_BYTES: usize = 64 * 1024;
const TMUX_EXPECTED_REPLY_LIMIT: usize = 512;
const TMUX_ROUTED_COMMAND_LIMIT_BYTES: usize = 1024 * 1024;
const TMUX_ROUTED_COMMAND_LIMIT_COUNT: usize = 4_096;
const TMUX_INVENTORY_LIMIT_BYTES: usize = 8 * 1024 * 1024;
const TMUX_INVENTORY_LIMIT_LINES: usize = 65_536;
const TMUX_CARRIER_INDEX_BASE: u32 = 1_000_000;
const TMUX_CARRIER_INDEX_LIMIT: u32 = TMUX_CARRIER_INDEX_BASE + 4_095;
const KITTY_CTRL_C_RELEASE_HANDOFF_MS: u128 = 100;
const KITTY_CTRL_C_INPUT_HANDOFF_MS: u128 = 500;
const MAX_DEFERRED_KITTY_RELEASES: usize = 64;
pub const TMUX_FLOW_CONTROL_COMMAND: &[u8] = b"refresh-client -f pause-after=1\n";
pub const TMUX_FLOW_CONTROL_VERIFY_COMMAND: &[u8] = b"display-message -p -F '#{client_flags}'\n";
pub const MAX_PENDING_TERMINAL_INPUT_BYTES: usize = 64 * 1024;

pub const DIFF_DELAY: u16 = 30;
pub const MAX_DIFF_DELAY: u16 = 300;
const MIN_ADAPTIVE_DIFF_DELAY: u16 = 8;
const MAX_ADAPTIVE_DIFF_DELAY: u16 = 60;
const ADAPTIVE_DIFF_MARGIN: u16 = 4;
const ADAPTIVE_DIFF_DECAY: u16 = 2;
const ADAPTIVE_DIFF_CLEAN_BURSTS: u8 = 3;
const LATE_CONTINUATION_WINDOW_MS: u128 = 100;
const DEFAULT_LEGACY_ESCAPE_TIMEOUT_MS: u128 = 30;
static ANSI_CSI_RE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"^\x1B\[[\x30-\x3F]*[\x20-\x2F]*[\x40-\x7E--[A-D~]]$")
        .expect("ANSI CSI pattern must be valid")
});

fn synchronize_pending_review_cursor(sr: &mut ScreenReader, view: &mut View) -> Result<()> {
    if sr.review_follows_screen_cursor() && view.review_cursor_follow_pending() {
        let old = view.review_cursor_position();
        view.follow_application_cursor();
        sr.hook_on_review_cursor_move(old, view.review_cursor_position())?;
    }
    Ok(())
}

fn prepare_review_cursor_for_active_context(sr: &mut ScreenReader, view: &mut View) -> Result<()> {
    let (old, new) = view.prepare_review_cursor_for_activation();
    if old != new {
        sr.hook_on_review_cursor_move(old, new)?;
    }
    Ok(())
}

fn announce_application_accessibility(sr: &mut ScreenReader, view: &mut View) -> Result<()> {
    if sr.terminal_focused() && view.take_application_accessibility_announcement() {
        sr.speak(
            crate::application_accessibility::ENABLED_ANNOUNCEMENT,
            false,
        )?;
    }
    Ok(())
}

fn consume_application_accessibility(
    sr: &mut ScreenReader,
    view: &mut View,
    allow_speech: bool,
) -> Result<ApplicationAccessibilityPolicy> {
    if allow_speech {
        announce_application_accessibility(sr, view)?;
    }
    let policy = view.application_accessibility_policy();
    let messages = view.take_presented_application_speech();
    if policy.suppress_cursor_tracking {
        // A delete intent may have been captured before the application's
        // suppression reached the physical presentation boundary.
        sr.clear_pending_delete();
    }
    let speak = allow_speech && (sr.auto_read_enabled() || view.has_internal_accessibility());
    for message in messages {
        let indentation_changed = message
            .indentation
            .is_some_and(|level| view.application_semantic_indentation_changed(level));
        if speak {
            if let Some(level) = message
                .indentation
                .filter(|_| indentation_changed && sr.indentation_reporting_enabled())
            {
                sr.speak(&format!("indent {level}"), false)?;
            }
            // `speak` applies the outer-terminal focus policy. Unfocused
            // messages are consumed here and are never replayed later.
            if let Some(cue) = message.cue
                && !view.has_internal_accessibility()
            {
                sr.speak_application_cue(cue, &message.text)?;
            } else if message.cue == Some(crate::speech::protocol::SoundCue::LinkExit) {
                sr.speak_review_character(&message.text, &message.links, message.cue)?;
            } else if let Some(cue) = message.cue {
                sr.speak_linked_review_cue(cue, !message.links.is_empty())?;
            } else {
                sr.speak_with_links(&message.text, &message.links, false)?;
            }
        }
    }
    Ok(policy)
}

fn speak_application_cursor_line(sr: &mut ScreenReader, view: &View) -> Result<()> {
    sr.speak_application_cursor_line(view)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct AccessibilityContext {
    view_id: ViewId,
    screen: ScreenIdentity,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PresentedUpdateStatus {
    context: Option<AccessibilityContext>,
    finalization_pending: bool,
    application_transaction_open: bool,
    synchronized_output_closed: bool,
    completes_linear_output_record: bool,
    parser_continuation: bool,
    adaptive_quiet_trainable: bool,
}

fn adaptive_quiet_is_trainable(update: &UpdateSummary) -> bool {
    !update.output_report_structural
        && !update.parser_continuation
        && update.screen_before == update.screen_after
        && !update.changed_rows.is_empty()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct StabilizationBurst {
    first_output_ms: u128,
    last_output_ms: u128,
    delay_ms: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StabilizationCommitReason {
    SynchronizedOutput,
    LinearOutputRecord,
    QuietWindow,
    HardDeadline,
}

impl StabilizationCommitReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::SynchronizedOutput => "synchronized-output",
            Self::LinearOutputRecord => "linear-output-record",
            Self::QuietWindow => "quiet-window",
            Self::HardDeadline => "hard-deadline",
        }
    }

    const fn trains_adaptive_quiet(self, update: PresentedUpdateStatus) -> bool {
        matches!(self, Self::QuietWindow) && update.adaptive_quiet_trainable
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StabilizationDecision {
    BlockedByApplicationTransaction,
    WaitUntil(u128),
    Commit(StabilizationCommitReason),
}

impl StabilizationDecision {
    const fn deadline_ms(self, now_ms: u128) -> Option<u128> {
        match self {
            Self::BlockedByApplicationTransaction => None,
            Self::WaitUntil(deadline_ms) => Some(deadline_ms),
            Self::Commit(_) => Some(now_ms),
        }
    }
}

fn stabilization_input_is_recent(now_ms: u128, last_input_ms: Option<u128>) -> bool {
    last_input_ms
        .is_some_and(|input_ms| now_ms.saturating_sub(input_ms) <= u128::from(MAX_DIFF_DELAY))
}

fn stabilization_decision(
    now_ms: u128,
    burst: StabilizationBurst,
    update: PresentedUpdateStatus,
    application_transaction_open: bool,
) -> StabilizationDecision {
    if application_transaction_open {
        return StabilizationDecision::BlockedByApplicationTransaction;
    }

    let hard_deadline = burst
        .first_output_ms
        .saturating_add(u128::from(MAX_DIFF_DELAY));
    if update.synchronized_output_closed {
        return StabilizationDecision::Commit(StabilizationCommitReason::SynchronizedOutput);
    }
    if update.completes_linear_output_record {
        return StabilizationDecision::Commit(StabilizationCommitReason::LinearOutputRecord);
    }
    if update.parser_continuation {
        return if now_ms >= hard_deadline {
            StabilizationDecision::Commit(StabilizationCommitReason::HardDeadline)
        } else {
            StabilizationDecision::WaitUntil(hard_deadline)
        };
    }

    let quiet_deadline = burst
        .last_output_ms
        .saturating_add(u128::from(burst.delay_ms));
    if now_ms >= quiet_deadline {
        StabilizationDecision::Commit(StabilizationCommitReason::QuietWindow)
    } else if now_ms >= hard_deadline {
        StabilizationDecision::Commit(StabilizationCommitReason::HardDeadline)
    } else {
        StabilizationDecision::WaitUntil(quiet_deadline.min(hard_deadline))
    }
}

#[derive(Clone, Copy, Debug)]
struct BurstOutputTimes {
    first_ms: u128,
    last_ms: u128,
}

#[derive(Clone, Debug)]
struct StabilizationProfile {
    delay_ms: u16,
    learned_floor_ms: u16,
    maximum_gap_ms: u16,
    clean_bursts: u8,
    burst_adaptive_quiet_trainable: bool,
    late_raise_checkpoint: Option<(u16, u16)>,
    burst_output: Option<BurstOutputTimes>,
    last_ordinary_finalized_ms: Option<u128>,
    last_ordinary_output_ms: Option<u128>,
}

impl Default for StabilizationProfile {
    fn default() -> Self {
        Self {
            delay_ms: DIFF_DELAY,
            learned_floor_ms: MIN_ADAPTIVE_DIFF_DELAY,
            maximum_gap_ms: 0,
            clean_bursts: 0,
            burst_adaptive_quiet_trainable: true,
            late_raise_checkpoint: None,
            burst_output: None,
            last_ordinary_finalized_ms: None,
            last_ordinary_output_ms: None,
        }
    }
}

impl StabilizationProfile {
    fn observe_output(
        &mut self,
        now_ms: u128,
        last_input_ms: Option<u128>,
        adaptive_quiet_trainable: bool,
    ) {
        if self.burst_output.is_none() {
            self.burst_adaptive_quiet_trainable = adaptive_quiet_trainable;
        } else {
            self.burst_adaptive_quiet_trainable &= adaptive_quiet_trainable;
        }
        if let (Some(finalized), Some(previous_output)) = (
            self.last_ordinary_finalized_ms,
            self.last_ordinary_output_ms,
        ) && now_ms > finalized
            && now_ms.saturating_sub(finalized) <= LATE_CONTINUATION_WINDOW_MS
            && last_input_ms.is_none_or(|input| input < finalized)
            && self.burst_adaptive_quiet_trainable
        {
            let late_gap = now_ms.saturating_sub(previous_output);
            let raised = late_gap
                .saturating_add(u128::from(ADAPTIVE_DIFF_MARGIN))
                .min(u128::from(MAX_ADAPTIVE_DIFF_DELAY)) as u16;
            self.late_raise_checkpoint
                .get_or_insert((self.delay_ms, self.learned_floor_ms));
            self.delay_ms = self.delay_ms.max(raised);
            self.learned_floor_ms = self.learned_floor_ms.max(raised);
            self.clean_bursts = 0;
            self.last_ordinary_finalized_ms = None;
            self.last_ordinary_output_ms = None;
        }

        if let Some(output) = &mut self.burst_output {
            let gap = now_ms
                .saturating_sub(output.last_ms)
                .min(u128::from(MAX_ADAPTIVE_DIFF_DELAY)) as u16;
            self.maximum_gap_ms = self.maximum_gap_ms.max(gap);
            output.last_ms = now_ms;
        } else {
            self.burst_output = Some(BurstOutputTimes {
                first_ms: now_ms,
                last_ms: now_ms,
            });
        }
    }

    fn finish_burst(&mut self, now_ms: u128, last_output_ms: u128, ordinary: bool) {
        if ordinary && self.burst_adaptive_quiet_trainable {
            let observed_target = self
                .maximum_gap_ms
                .saturating_add(ADAPTIVE_DIFF_MARGIN)
                .clamp(MIN_ADAPTIVE_DIFF_DELAY, MAX_ADAPTIVE_DIFF_DELAY);
            self.learned_floor_ms = self.learned_floor_ms.max(observed_target);
            self.clean_bursts = self.clean_bursts.saturating_add(1);
            if self.clean_bursts >= ADAPTIVE_DIFF_CLEAN_BURSTS {
                if observed_target < self.learned_floor_ms {
                    self.learned_floor_ms =
                        self.learned_floor_ms.saturating_sub(1).max(observed_target);
                }
                self.delay_ms = self
                    .delay_ms
                    .saturating_sub(ADAPTIVE_DIFF_DECAY)
                    .max(self.learned_floor_ms);
                self.clean_bursts = 0;
            }
            self.last_ordinary_finalized_ms = Some(now_ms);
            self.last_ordinary_output_ms = Some(last_output_ms);
            self.late_raise_checkpoint = None;
        } else {
            if let Some((delay_ms, learned_floor_ms)) = self.late_raise_checkpoint.take() {
                self.delay_ms = delay_ms;
                self.learned_floor_ms = learned_floor_ms;
            }
            self.clean_bursts = 0;
            self.last_ordinary_finalized_ms = None;
            self.last_ordinary_output_ms = None;
        }
        self.maximum_gap_ms = 0;
        self.burst_adaptive_quiet_trainable = true;
        self.burst_output = None;
    }

    fn burst(&self) -> Option<StabilizationBurst> {
        let output = self.burst_output?;
        Some(StabilizationBurst {
            first_output_ms: output.first_ms,
            last_output_ms: output.last_ms,
            delay_ms: if self.burst_adaptive_quiet_trainable {
                self.delay_ms
            } else {
                self.delay_ms.max(DIFF_DELAY)
            },
        })
    }

    fn rebase_burst_deadline(&mut self, now_ms: u128) {
        self.burst_output = Some(BurstOutputTimes {
            first_ms: now_ms,
            last_ms: now_ms,
        });
    }

    fn cancel_burst_context(&mut self) {
        if let Some((delay_ms, learned_floor_ms)) = self.late_raise_checkpoint.take() {
            self.delay_ms = delay_ms;
            self.learned_floor_ms = learned_floor_ms;
        }
        self.maximum_gap_ms = 0;
        self.clean_bursts = 0;
        self.burst_adaptive_quiet_trainable = true;
        self.burst_output = None;
        self.last_ordinary_finalized_ms = None;
        self.last_ordinary_output_ms = None;
    }

    fn reset_context(&mut self) {
        *self = Self::default();
    }
}

pub trait Clock {
    fn now_ms(&self) -> u128;
}

/// Stable tmux topology metadata for the most recently presented pane bell.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TmuxBellSource {
    pub connection_id: u64,
    pub connection_label: String,
    pub session_id: crate::tmux_model::SessionId,
    pub session_name: String,
    pub window_id: crate::tmux_model::WindowId,
    pub window_name: String,
    pub pane_id: crate::tmux_model::PaneId,
    pub pane_title: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TmuxFlowStatus {
    #[default]
    Running,
    Resynchronizing,
    ResyncFailed,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TmuxResyncLimitation {
    KittyImages,
    ParserContinuation,
    SemanticMetadata,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TmuxPaneFlowState {
    pub status: TmuxFlowStatus,
    pub is_paused: bool,
    pub pause_requested: bool,
    pub resume_requested: bool,
    pub resync_requested: bool,
    pub resync_in_flight: bool,
    pub final_resync_requested: bool,
    pub resync_after_ms: Option<u128>,
    pub recapture_hard_deadline_ms: Option<u128>,
    pub last_extended_output_age_ms: Option<u64>,
    pub skipped_incremental_bytes: usize,
    pub resync_count: u64,
    pub resync_failures: u64,
    pub consecutive_resync_failures: u32,
    pub resync_failure_announced: bool,
    pub limitations: BTreeSet<TmuxResyncLimitation>,
}

pub struct StdClock {
    start: time::Instant,
}

impl Default for StdClock {
    fn default() -> Self {
        Self::new()
    }
}

impl StdClock {
    pub fn new() -> Self {
        Self {
            start: time::Instant::now(),
        }
    }
}

impl Clock for StdClock {
    fn now_ms(&self) -> u128 {
        self.start.elapsed().as_millis()
    }
}

pub struct App {
    url_opener: crate::review::links::UrlOpener,
    view_stack: views::ViewStack,
    input: InputPipeline,
    last_application_clipboard_announcement_ms: Option<u128>,
    application_replies: ApplicationReplyBroker<SurfaceId>,
    terminal_effect_policy: TerminalEffectPolicy,
    popup_responses: VecDeque<views::PopupResponse>,
    log_enabled: bool,
    lua_repl_session: Option<views::LuaReplSession>,
    bindings_session: Option<views::BindingsSession>,
    lua_task: Option<LuaTask>,
    next_lua_token: u64,
    stabilization_profiles: HashMap<AccessibilityContext, StabilizationProfile>,
    presentation: PresentationCoordinator,
    tmux: TmuxCoordinator,
    clock: Box<dyn Clock>,
}

impl App {
    pub fn new(view_stack: views::ViewStack) -> Result<Self> {
        Self::new_with_clock(view_stack, Box::new(StdClock::new()))
    }

    pub fn new_with_clock(mut view_stack: views::ViewStack, clock: Box<dyn Clock>) -> Result<Self> {
        let geometry = view_stack.root_mut().model().live_screen().geometry;
        let presented_accessibility_location = view_stack.active_accessibility_location(true);
        let mut app = Self {
            url_opener: crate::review::links::UrlOpener::default(),
            view_stack,
            input: InputPipeline::new(),
            last_application_clipboard_announcement_ms: None,
            application_replies: ApplicationReplyBroker::default(),
            terminal_effect_policy: TerminalEffectPolicy::secure_default(),
            popup_responses: VecDeque::new(),
            log_enabled: false,
            lua_repl_session: None,
            bindings_session: None,
            lua_task: None,
            next_lua_token: 1,
            stabilization_profiles: HashMap::new(),
            presentation: PresentationCoordinator::new(geometry, presented_accessibility_location),
            tmux: TmuxCoordinator::new(),
            clock,
        };
        let now_ms = app.clock.now_ms();
        app.view_stack
            .active_mut()
            .model()
            .set_previous_screen_time(now_ms);
        Ok(app)
    }

    pub fn set_logging(&mut self, enabled: bool) {
        self.log_enabled = enabled;
    }

    /// Returns enough stable topology state to find the last presented bell source.
    #[must_use]
    pub fn last_tmux_bell_source(&self) -> Option<&TmuxBellSource> {
        self.tmux.last_bell_source.as_ref()
    }

    #[must_use]
    pub fn debug_tmux_pane_flow_state(
        &self,
        connection_id: u64,
        pane_id: u64,
    ) -> Option<&TmuxPaneFlowState> {
        self.tmux
            .connections
            .get(&connection_id)?
            .pane_flow
            .get(&crate::tmux_model::PaneId(pane_id))
    }

    #[must_use]
    pub fn debug_tmux_background_pending_bytes(&self) -> usize {
        self.tmux.pending_background_output.len_bytes()
    }

    pub fn debug_tmux_resource_usage(
        &mut self,
        connection_id: u64,
    ) -> Option<crate::tmux_panes::TmuxResourceUsage> {
        self.view_stack
            .tmux_connection_mut(connection_id)?
            .resource_usage()
            .ok()
    }

    #[must_use]
    pub fn debug_scheduled_output_pending_bytes(&self) -> usize {
        self.presentation.scheduled_output_pending_bytes()
    }

    #[must_use]
    pub const fn debug_compositor_transition_retry_pending(&self) -> bool {
        self.presentation.compositor_transition_retry_pending()
    }

    #[must_use]
    pub fn debug_tmux_pending_command_bytes(&self) -> usize {
        self.tmux.pending_command_bytes()
    }

    #[must_use]
    pub fn debug_pending_terminal_input_bytes(&self) -> usize {
        self.input.pending_input_len()
    }

    #[must_use]
    pub fn debug_tmux_expected_reply_count(&self, connection_id: u64) -> Option<usize> {
        self.tmux
            .connections
            .get(&connection_id)
            .map(|connection| connection.expected_replies.len())
    }

    fn present_tmux_bell(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
        pane_is_visible: bool,
        term_out: &mut dyn Write,
    ) -> Result<usize> {
        let mode = sr.tmux_bell_mode();
        if mode == TmuxBellMode::Off {
            return Ok(0);
        }
        let now_ms = self.clock.now_ms();
        let Some((source, window_is_background)) =
            self.tmux.record_bell(connection_id, pane_id, now_ms)
        else {
            return Ok(0);
        };
        match mode {
            TmuxBellMode::Off => Ok(0),
            TmuxBellMode::Spoken => {
                sr.speak(
                    &format!(
                        "bell in tmux connection {} {}, session {} {}, window {} {}, pane {} {}",
                        source.connection_id,
                        source.connection_label,
                        source.session_id.0,
                        source.session_name,
                        source.window_id.0,
                        source.window_name,
                        source.pane_id.0,
                        source.pane_title,
                    ),
                    false,
                )?;
                Ok(0)
            }
            TmuxBellMode::Audible => {
                if window_is_background
                    && let Some(announcement) = self.tmux.bell_concise_announcement(&source)
                {
                    sr.speak(&announcement, false)?;
                }
                if pane_is_visible {
                    Ok(1)
                } else {
                    self.emit_physical_bells(term_out, 1)?;
                    Ok(0)
                }
            }
        }
    }

    pub fn set_physical_profile(&mut self, profile: PhysicalTerminalProfile) {
        self.presentation
            .set_physical_profile(profile, &mut self.view_stack);
    }

    pub fn enable_output_scheduler(&mut self, config: OutputSchedulerConfig) {
        self.presentation
            .enable_output_scheduler(config, &mut self.view_stack);
    }

    fn presented_accessibility_model_mut(&mut self) -> &mut View {
        self.presentation
            .presented_accessibility_model_mut(&mut self.view_stack)
    }

    fn active_presented_update_status(&mut self) -> PresentedUpdateStatus {
        self.presentation
            .active_presented_update_status(&mut self.view_stack)
    }

    /// A live DEC 2026 mode blocks accessibility only while the compositor is
    /// still honoring that transaction. Once the shared watchdog abandons the
    /// epoch, review and speech must not be frozen by the stale parser mode.
    fn application_transaction_blocks_stabilization(&self, transaction_open: bool) -> bool {
        self.presentation
            .application_synchronization_blocks_stabilization(transaction_open)
    }

    fn note_accessibility_update(
        &mut self,
        context: AccessibilityContext,
        now_ms: u128,
        screen_context_changed: bool,
        adaptive_quiet_trainable: bool,
    ) {
        if screen_context_changed {
            self.cancel_stabilization_bursts();
        }
        let last_stdin_update = self.input.last_stdin_update();
        let profile = self.stabilization_profiles.entry(context).or_default();
        profile.observe_output(now_ms, last_stdin_update, adaptive_quiet_trainable);
    }

    fn stabilization_burst(&self, context: AccessibilityContext) -> Option<StabilizationBurst> {
        self.stabilization_profiles
            .get(&context)
            .and_then(StabilizationProfile::burst)
    }

    fn rebase_stabilization_burst_deadline(&mut self, context: AccessibilityContext, now_ms: u128) {
        self.stabilization_profiles
            .entry(context)
            .or_default()
            .rebase_burst_deadline(now_ms);
    }

    fn cancel_stabilization_bursts(&mut self) {
        for profile in self.stabilization_profiles.values_mut() {
            profile.cancel_burst_context();
        }
    }

    fn finish_stabilization_burst(
        &mut self,
        context: AccessibilityContext,
        now_ms: u128,
        last_output_ms: u128,
        ordinary: bool,
        reset_context: bool,
    ) {
        let profile = self.stabilization_profiles.entry(context).or_default();
        if reset_context {
            profile.reset_context();
        } else {
            profile.finish_burst(now_ms, last_output_ms, ordinary);
        }
    }

    fn prune_retired_accessibility_views(&mut self) {
        let retained = self.presentation.retained_accessibility_view_ids();
        self.view_stack.retain_accessibility_views(&retained);
        let view_stack = &mut self.view_stack;
        self.stabilization_profiles
            .retain(|context, _| view_stack.contains_view_id(context.view_id));
        let maximum_reasonable_capacity =
            self.stabilization_profiles.len().saturating_mul(4).max(16);
        if self.stabilization_profiles.capacity() > maximum_reasonable_capacity {
            self.stabilization_profiles
                .shrink_to(maximum_reasonable_capacity);
        }
    }

    pub fn configure_physical_terminal(&mut self, focus_was_enabled: Option<bool>) {
        self.presentation
            .configure_physical_terminal(focus_was_enabled);
    }

    pub fn activate_physical_terminal(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let transaction = self.presentation.physical_lifecycle.activate();
        self.apply_lifecycle_transaction(term_out, transaction, true)
    }

    pub fn suspend_physical_terminal(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let transaction = self.presentation.physical_lifecycle.suspend();
        self.apply_lifecycle_transaction(term_out, transaction, false)
    }

    pub fn resume_physical_terminal(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let transaction = self.presentation.physical_lifecycle.resume();
        self.apply_lifecycle_transaction(term_out, transaction, true)
    }

    pub fn shutdown_physical_terminal(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let transaction = self.presentation.physical_lifecycle.shutdown();
        self.apply_lifecycle_transaction(term_out, transaction, false)
    }

    pub fn begin_physical_terminal_shutdown_fence(
        &mut self,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let transaction = self.presentation.physical_lifecycle.begin_shutdown_fence();
        self.apply_lifecycle_transaction(term_out, transaction, false)
    }

    pub fn finish_physical_terminal_shutdown_fence(
        &mut self,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let transaction = self.presentation.physical_lifecycle.finish_shutdown_fence();
        self.apply_lifecycle_transaction(term_out, transaction, false)
    }

    pub fn outstanding_startup_primary_device_attributes_replies(&self) -> usize {
        self.presentation
            .outstanding_startup_primary_device_attributes_replies()
    }

    fn apply_lifecycle_transaction(
        &mut self,
        term_out: &mut dyn Write,
        transaction: crate::presentation::LifecycleTransaction,
        reconstruct: bool,
    ) -> Result<()> {
        if matches!(transaction.damage, SceneDamage::Full) {
            self.presentation.scene_renderer.invalidate();
        }
        if !reconstruct
            && !transaction.bytes.is_empty()
            && let Some(scheduler) = &mut self.presentation.output_scheduler
        {
            scheduler.prepare_for_lifecycle_cleanup();
        }
        self.emit_physical_bytes(
            term_out,
            ScheduledOutputClass::Control,
            &transaction.bytes,
            "write physical terminal lifecycle transaction",
        )?;
        if reconstruct && !transaction.bytes.is_empty() {
            self.render_active_view(term_out)?;
        }
        Ok(())
    }

    pub fn drain_scheduled_output(
        &mut self,
        term_out: &mut dyn Write,
        force: bool,
    ) -> Result<DrainReport> {
        let outcome = self.presentation.drain_scheduled_output(
            &mut self.view_stack,
            &mut self.tmux,
            self.clock.now_ms(),
            force,
            self.log_enabled,
            term_out,
        )?;
        if let Some(context) = outcome.rebase_stabilization_context {
            self.rebase_stabilization_burst_deadline(context, self.clock.now_ms());
            self.log_latency_stage("synchronization-timeout-presented", || {
                format!("view_id={}", context.view_id.0)
            });
        }
        if outcome.needs_authoritative_rerender {
            // A compositor bypass may have replaced the held working render
            // with an overlay or committed underlay. Once the application's
            // synchronization epoch times out, publish a fresh live scene so
            // the timeout still has its documented fail-open behavior.
            // A capacity-rejected transition takes the same authoritative
            // path once the older retained bytes have drained. Consume the
            // retry before enqueueing so an individually oversized scene
            // cannot spin forever.
            self.presentation
                .prepare_authoritative_transition_rerender();
            let render_result = self.render_active_view(term_out);
            self.presentation.finish_authoritative_transition_rerender();
            render_result?;
        }
        self.prune_retired_accessibility_views();
        Ok(outcome.report)
    }

    /// Reports an application atomic draw which deliberately has no physical
    /// compositor boundary yet.
    pub fn application_synchronization_holds_output(&self) -> bool {
        self.presentation.application_synchronization_holds_output()
    }

    fn next_wake_deadline_ms(&mut self, now_ms: u128) -> Option<u128> {
        let presented_transition_ready = (self.presentation.pending_view_announcement
            || self
                .presentation
                .pending_tmux_location_announcement
                .is_some())
            && self.accessibility_announcement_ready();
        let pending_read_ready = self.presentation.pending_active_view_read.is_some()
            && self.presentation.pending_active_view_read
                == self.presentation.presented_accessibility_view
            && self.logical_accessibility_view_is_presented();
        let color_wait_pending = self.presentation.color_wait_pending(now_ms);
        if presented_transition_ready
            || pending_read_ready
            || self.tmux.has_immediate_work(color_wait_pending)
            || self.view_stack.active_mut().wants_tick()
        {
            return Some(0);
        }

        let presentation_deadline = self.presentation.next_deadline_ms(now_ms);
        let tmux_deadline = self.tmux.next_deadline_ms();
        let input_deadline = self.input.next_deadline_ms(now_ms);
        let lua_automation_deadline = self.lua_automation_deadline_ms();
        let presented_update = self.active_presented_update_status();
        let accessibility_blocked = self.application_transaction_blocks_stabilization(
            presented_update.application_transaction_open,
        );
        let accessibility_deadline = if presented_update.finalization_pending {
            presented_update
                .context
                .and_then(|context| self.stabilization_burst(context))
                .and_then(|burst| {
                    stabilization_decision(now_ms, burst, presented_update, accessibility_blocked)
                        .deadline_ms(now_ms)
                })
        } else {
            None
        };
        presentation_deadline
            .into_iter()
            .chain(tmux_deadline)
            .chain(input_deadline)
            .chain(lua_automation_deadline)
            .chain(self.url_opener.next_poll_ms())
            .chain(accessibility_deadline)
            .min()
    }

    pub fn scheduled_output_timeout(&mut self) -> Option<time::Duration> {
        let now_ms = self.clock.now_ms();
        let deadline = self.next_wake_deadline_ms(now_ms)?;
        let remaining = deadline.saturating_sub(now_ms);
        Some(time::Duration::from_millis(
            remaining.try_into().unwrap_or(u64::MAX),
        ))
    }

    pub fn notify_scheduled_output_writable(&mut self) {
        self.presentation.notify_scheduled_output_writable();
    }

    pub fn physical_profile(&self) -> &PhysicalTerminalProfile {
        &self.presentation.physical_profile
    }

    pub fn presented_scene(&self) -> &PresentedScene {
        &self.presentation.presented_scene
    }

    pub fn take_popup_response(&mut self) -> Option<views::PopupResponse> {
        self.popup_responses.pop_front()
    }

    pub fn start_capability_probes(&mut self, term_out: &mut dyn Write) -> Result<()> {
        self.presentation
            .start_capability_probes(term_out, self.clock.now_ms())
    }

    pub(super) fn emit_physical_bytes(
        &mut self,
        term_out: &mut dyn Write,
        class: ScheduledOutputClass,
        bytes: &[u8],
        context: &'static str,
    ) -> Result<()> {
        self.presentation
            .emit_physical_bytes(term_out, class, bytes, self.clock.now_ms(), context)
    }

    pub fn flush_pending_clipboard_writes(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        for bytes in sr.take_terminal_clipboard_writes() {
            self.emit_physical_bytes(
                term_out,
                ScheduledOutputClass::Control,
                &bytes,
                "write OSC 52 system clipboard",
            )?;
        }
        Ok(())
    }

    pub(super) fn emit_physical_bells(
        &mut self,
        term_out: &mut dyn Write,
        count: usize,
    ) -> Result<()> {
        self.presentation
            .emit_physical_bells(term_out, count, self.clock.now_ms())
    }

    fn refresh_probed_profile(&mut self, term_out: &mut dyn Write) -> Result<()> {
        if let Some(transaction) = self
            .presentation
            .refresh_probed_profile(&mut self.view_stack)
        {
            self.apply_lifecycle_transaction(term_out, transaction, true)?;
        }
        Ok(())
    }

    fn log_bytes(&self, label: &str, bytes: &[u8]) {
        if self.log_enabled {
            if bytes.len() == 1
                && matches!(
                    label,
                    "parsed terminal event bytes"
                        | "dispatching decoded key to active view"
                        | "dispatching bytes to active view"
                )
            {
                return;
            }
            crate::diagnostics::bytes("app", label, bytes);
        }
    }

    fn log_event(&self, message: &str) {
        if self.log_enabled {
            crate::diagnostics::event("app", "event", message);
        }
    }

    fn log_latency_stage(&self, stage: &str, detail: impl FnOnce() -> String) {
        if self.log_enabled {
            crate::diagnostics::event("latency", stage, &detail());
        }
    }

    pub fn wants_tick(&mut self) -> bool {
        let now_ms = self.clock.now_ms();
        self.next_wake_deadline_ms(now_ms)
            .is_some_and(|deadline| deadline <= now_ms)
    }

    pub fn has_overlay(&self) -> bool {
        self.view_stack.has_overlay()
    }

    #[must_use]
    pub fn tmux_connection_count(&self) -> usize {
        self.tmux.connections.len()
    }

    #[must_use]
    pub fn active_tmux_connection(&self) -> Option<u64> {
        self.tmux.active_connection
    }

    pub fn show_tmux_gateway(
        &mut self,
        connection_id: u64,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        if !self.tmux.connections.contains_key(&connection_id) {
            return Ok(false);
        }
        if let Some(GatewayOrigin::Pane {
            parent_connection_id,
            ..
        }) = self.tmux.hierarchy.origin(connection_id)
        {
            if !self
                .view_stack
                .activate_tmux_connection(parent_connection_id)
            {
                return Ok(false);
            }
            self.tmux.active_connection = Some(parent_connection_id);
            self.cancel_stabilization_bursts();
            if let Some(connection) = self.tmux.connections.get_mut(&connection_id) {
                connection.prefix_state = None;
            }
            self.tmux.pending_confirmation = None;
            if let Some(parent) = self.view_stack.tmux_connection_mut(parent_connection_id) {
                parent.show_connection();
            }
            self.sync_tmux_panes(parent_connection_id)?;
            self.render_active_view(term_out)?;
            self.announce_view_change(sr)?;
            return Ok(true);
        }
        if !self.view_stack.activate_tmux_connection(connection_id) {
            return Ok(false);
        }
        self.tmux.active_connection = Some(connection_id);
        self.cancel_stabilization_bursts();
        if let Some(connection) = self.tmux.connections.get_mut(&connection_id) {
            connection.prefix_state = None;
        }
        self.tmux.pending_confirmation = None;
        let Some(connection) = self.view_stack.tmux_connection_mut(connection_id) else {
            return Ok(false);
        };
        connection.show_portal();
        self.render_active_view(term_out)?;
        self.announce_view_change(sr)?;
        Ok(true)
    }

    pub fn activate_tmux_connection(
        &mut self,
        connection_id: u64,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        if self.view_stack.tmux_connection(connection_id).is_none() {
            return Ok(false);
        }
        self.queue_tmux_connection_activation(connection_id);
        self.present_tmux_connection(connection_id, sr, term_out)
    }

    fn present_tmux_connection(
        &mut self,
        connection_id: u64,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        if !self.view_stack.activate_tmux_connection(connection_id) {
            return Ok(false);
        }
        self.tmux.pending_confirmation = None;
        self.tmux.active_connection = Some(connection_id);
        self.cancel_stabilization_bursts();
        if let Some(connection) = self.view_stack.tmux_connection_mut(connection_id) {
            connection.show_connection();
        }
        self.sync_tmux_panes(connection_id)?;
        self.render_active_view(term_out)?;
        self.announce_view_change(sr)?;
        Ok(true)
    }

    #[must_use]
    pub fn debug_tmux_topology(&self, connection_id: u64) -> Option<String> {
        self.tmux
            .connections
            .get(&connection_id)
            .map(|connection| connection.topology.debug_dump())
    }

    #[must_use]
    pub fn debug_tmux_gateway_origin(&self, connection_id: u64) -> Option<GatewayOrigin> {
        self.tmux.hierarchy.origin(connection_id)
    }

    pub fn debug_tmux_pane_portal_target(
        &mut self,
        connection_id: u64,
        pane_id: u64,
    ) -> Option<u64> {
        self.view_stack
            .tmux_connection_mut(connection_id)?
            .pane_portal_target(crate::tmux_model::PaneId(pane_id))
    }

    pub fn debug_tmux_pane_contents(&mut self, connection_id: u64, pane_id: u64) -> Option<String> {
        self.view_stack
            .tmux_connection_mut(connection_id)?
            .pane_contents(crate::tmux_model::PaneId(pane_id))
    }

    pub fn debug_tmux_pane_pending_update_batch_count(
        &mut self,
        connection_id: u64,
        pane_id: u64,
    ) -> Option<usize> {
        self.view_stack
            .tmux_connection_mut(connection_id)?
            .pane_pending_update_batch_count(crate::tmux_model::PaneId(pane_id))
    }

    #[must_use]
    pub fn debug_nested_tmux_gateway_count(&self) -> usize {
        self.tmux.nested_gateways.len()
    }

    pub fn on_resize(&mut self, rows: u16, cols: u16, term_out: &mut dyn Write) -> Result<()> {
        self.on_resize_with_geometry(TerminalGeometry::from_cells(rows, cols), term_out)
    }

    pub fn on_resize_with_geometry(
        &mut self,
        geometry: TerminalGeometry,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        self.view_stack.on_resize_with_geometry(geometry);
        let context = {
            let view = self.active_accessibility_model_mut();
            AccessibilityContext {
                view_id: view.view_id(),
                screen: view.live_screen().screen,
            }
        };
        // A resize/reflow is an accessibility update even without PTY bytes.
        // Start the same presentation-aligned stabilization path used by
        // application output; auto-read will conservatively introduce the new
        // visible grid once its resized frame reaches the physical terminal.
        self.note_accessibility_update(context, self.clock.now_ms(), false, false);
        if let Some(connection_id) = self.tmux.active_connection
            && self.view_stack.tmux_connection_mut(connection_id).is_some()
        {
            self.tmux.queue_resize(connection_id, geometry);
        }
        self.render_active_view(term_out)?;
        Ok(())
    }

    pub fn show_message(
        &mut self,
        sr: &mut ScreenReader,
        title: &str,
        message: &str,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        self.view_stack.push(Box::new(views::MessageView::new(
            rows, cols, title, message,
        )));
        self.render_active_view(term_out)?;
        self.announce_view_change(sr)?;
        Ok(())
    }

    pub fn show_popup_announcement(
        &mut self,
        sr: &mut ScreenReader,
        title: &str,
        message: &str,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        self.handle_view_action(
            sr,
            views::ViewAction::Push(Box::new(views::PopupView::announcement(
                rows, cols, title, message,
            ))),
            term_out,
        )
    }

    pub fn show_popup_error(
        &mut self,
        sr: &mut ScreenReader,
        title: &str,
        message: &str,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        self.show_popup_announcement(sr, title, message, term_out)
    }

    /// Present one error whose failing owner has already restored its state.
    /// This deliberately runs from the normal event loop: if notification or
    /// overlay rendering fails, the error is no longer safely recoverable and
    /// the failure must reach terminal cleanup.
    #[doc(hidden)]
    pub fn present_pending_runtime_error(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        let Some(report) = sr.take_runtime_error() else {
            return Ok(false);
        };
        sr.hook_on_error(&report.message, report.context)?;
        self.show_popup_error(sr, report.title, &report.message, term_out)?;
        Ok(true)
    }

    pub fn show_popup_confirmation(
        &mut self,
        sr: &mut ScreenReader,
        title: &str,
        message: &str,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        self.handle_view_action(
            sr,
            views::ViewAction::Push(Box::new(views::PopupView::confirmation(
                rows, cols, title, message,
            ))),
            term_out,
        )
    }
}

#[cfg(test)]
mod stabilization_tests {
    use super::{
        App, DIFF_DELAY, MIN_ADAPTIVE_DIFF_DELAY, PresentedUpdateStatus, StabilizationBurst,
        StabilizationCommitReason, StabilizationDecision, StabilizationProfile,
        stabilization_decision, stabilization_input_is_recent,
    };
    use crate::{
        output_scheduler::OutputSchedulerConfig,
        presentation::{SurfaceId, ViewId},
        terminal::ScreenIdentity,
        views::{MessageView, PtyView, ViewStack},
    };

    fn app_with_presented_update(bytes: &[u8]) -> App {
        let stack = ViewStack::new(Box::new(PtyView::new(4, 20)));
        let mut app = App::new(stack).expect("create app");
        app.enable_output_scheduler(OutputSchedulerConfig::default());
        let view = app.view_stack.root_mut().model();
        view.process_changes(bytes);
        let frame = view.capture_live_presentation_frame(SurfaceId(1));
        assert!(view.apply_presented_frame(frame));
        app
    }

    fn burst(first_output_ms: u128, last_output_ms: u128, delay_ms: u16) -> StabilizationBurst {
        StabilizationBurst {
            first_output_ms,
            last_output_ms,
            delay_ms,
        }
    }

    #[test]
    fn desktop_opener_pending_work_uses_deadlines_and_reports_failure_after_review_closes() {
        use crate::{screen_reader::ScreenReader, speech};
        use std::{cell::RefCell, rc::Rc, sync::mpsc};
        struct Recorder(Rc<RefCell<Vec<String>>>);
        impl speech::Driver for Recorder {
            fn speak(&mut self, text: &str, _: bool) -> anyhow::Result<()> {
                self.0.borrow_mut().push(text.to_owned());
                Ok(())
            }
            fn stop(&mut self) -> anyhow::Result<()> {
                Ok(())
            }
            fn get_rate(&self) -> f32 {
                1.0
            }
            fn set_rate(&mut self, _: f32) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let mut app = App::new(ViewStack::new(Box::new(PtyView::new(4, 20)))).unwrap();
        let spoken = Rc::new(RefCell::new(Vec::new()));
        let mut sr = ScreenReader::new(speech::Speech::new(Box::new(Recorder(spoken.clone()))));
        let (release, wait) = mpsc::channel();
        let now = app.clock.now_ms();
        app.url_opener
            .open_with("https://example.test", now, move |_| {
                wait.recv().unwrap();
                Err("modeled opener failure".into())
            })
            .unwrap();
        assert!(!app.has_overlay());
        assert_eq!(app.url_opener.next_poll_ms(), Some(now + 50));
        assert!(
            app.scheduled_output_timeout()
                .is_some_and(|timeout| timeout <= std::time::Duration::from_millis(50))
        );
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app.url_opener.next_poll_ms().is_some() {
            app.handle_tick(&mut sr, &mut Vec::new(), &mut Vec::new())
                .unwrap();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(
            spoken
                .borrow()
                .iter()
                .any(|text| text.contains("modeled opener failure"))
        );
    }

    #[test]
    fn application_transaction_blocks_every_commit_reason_and_deadline() {
        let update = PresentedUpdateStatus {
            synchronized_output_closed: true,
            completes_linear_output_record: true,
            ..PresentedUpdateStatus::default()
        };
        let decision = stabilization_decision(400, burst(100, 390, 30), update, true);
        assert_eq!(
            decision,
            StabilizationDecision::BlockedByApplicationTransaction
        );
        assert_eq!(decision.deadline_ms(400), None);
    }

    #[test]
    fn synchronized_output_close_commits_immediately() {
        let update = PresentedUpdateStatus {
            synchronized_output_closed: true,
            ..PresentedUpdateStatus::default()
        };
        assert_eq!(
            stabilization_decision(100, burst(100, 100, 30), update, false),
            StabilizationDecision::Commit(StabilizationCommitReason::SynchronizedOutput)
        );
    }

    #[test]
    fn ordinary_output_uses_the_quiet_fallback() {
        let update = PresentedUpdateStatus::default();
        assert_eq!(
            stabilization_decision(129, burst(100, 100, 30), update, false),
            StabilizationDecision::WaitUntil(130)
        );
        assert_eq!(
            stabilization_decision(130, burst(100, 100, 30), update, false),
            StabilizationDecision::Commit(StabilizationCommitReason::QuietWindow)
        );
    }

    #[test]
    fn exact_commit_reasons_have_stable_precedence_over_fallback_timers() {
        let mut update = PresentedUpdateStatus {
            synchronized_output_closed: true,
            completes_linear_output_record: true,
            ..PresentedUpdateStatus::default()
        };
        let current_burst = burst(100, 190, 30);
        assert_eq!(
            stabilization_decision(200, current_burst, update, false),
            StabilizationDecision::Commit(StabilizationCommitReason::SynchronizedOutput)
        );
        update.synchronized_output_closed = false;
        assert_eq!(
            stabilization_decision(200, current_burst, update, false),
            StabilizationDecision::Commit(StabilizationCommitReason::LinearOutputRecord)
        );
        update.completes_linear_output_record = false;
        assert_eq!(
            stabilization_decision(200, current_burst, update, false),
            StabilizationDecision::WaitUntil(220)
        );
    }

    #[test]
    fn parser_continuation_ignores_quiet_and_commits_only_at_the_hard_boundary() {
        let update = PresentedUpdateStatus {
            parser_continuation: true,
            ..PresentedUpdateStatus::default()
        };
        assert_eq!(
            stabilization_decision(399, burst(100, 120, 8), update, false),
            StabilizationDecision::WaitUntil(400)
        );
        assert_eq!(
            stabilization_decision(400, burst(100, 120, 8), update, false),
            StabilizationDecision::Commit(StabilizationCommitReason::HardDeadline)
        );
    }

    #[test]
    fn ordinary_quiet_and_hard_deadlines_commit_at_their_exact_boundaries() {
        let update = PresentedUpdateStatus {
            adaptive_quiet_trainable: true,
            ..PresentedUpdateStatus::default()
        };
        let quiet_burst = burst(100, 120, 30);
        assert_eq!(
            stabilization_decision(149, quiet_burst, update, false),
            StabilizationDecision::WaitUntil(150)
        );
        let quiet = stabilization_decision(150, quiet_burst, update, false);
        assert_eq!(
            quiet,
            StabilizationDecision::Commit(StabilizationCommitReason::QuietWindow)
        );
        assert!(
            StabilizationCommitReason::QuietWindow.trains_adaptive_quiet(update),
            "only an ordinary quiet commit should train"
        );

        let hard_burst = burst(100, 395, 30);
        assert_eq!(
            stabilization_decision(399, hard_burst, update, false),
            StabilizationDecision::WaitUntil(400)
        );
        assert_eq!(
            stabilization_decision(400, hard_burst, update, false),
            StabilizationDecision::Commit(StabilizationCommitReason::HardDeadline)
        );
    }

    #[test]
    fn quiet_wins_at_a_shared_boundary_and_only_quiet_commits_train() {
        let update = PresentedUpdateStatus {
            adaptive_quiet_trainable: true,
            ..PresentedUpdateStatus::default()
        };
        assert_eq!(
            stabilization_decision(400, burst(100, 370, 30), update, false),
            StabilizationDecision::Commit(StabilizationCommitReason::QuietWindow)
        );
        assert!(!StabilizationCommitReason::SynchronizedOutput.trains_adaptive_quiet(update));
        assert!(!StabilizationCommitReason::HardDeadline.trains_adaptive_quiet(update));
        assert!(StabilizationCommitReason::QuietWindow.trains_adaptive_quiet(update));
        assert!(stabilization_input_is_recent(400, Some(100)));
        assert!(!stabilization_input_is_recent(401, Some(100)));
    }

    #[test]
    fn quiet_single_write_bursts_reduce_the_fallback_delay_gradually() {
        let mut profile = StabilizationProfile::default();
        let mut now = 0;
        for _ in 0..40 {
            profile.observe_output(now, None, true);
            profile.finish_burst(now + u128::from(profile.delay_ms), now, true);
            now += 1_000;
        }
        assert!(profile.delay_ms < DIFF_DELAY);
        assert!(profile.delay_ms >= MIN_ADAPTIVE_DIFF_DELAY);
    }

    #[test]
    fn a_late_continuation_raises_the_learned_quiet_window_immediately() {
        let mut profile = StabilizationProfile {
            delay_ms: MIN_ADAPTIVE_DIFF_DELAY,
            ..StabilizationProfile::default()
        };
        profile.observe_output(100, None, true);
        profile.finish_burst(108, 100, true);

        profile.observe_output(125, None, true);

        assert_eq!(profile.delay_ms, 29);
        assert_eq!(profile.learned_floor_ms, 29);
    }

    #[test]
    fn a_nontraining_late_burst_cannot_retain_a_provisional_delay_raise() {
        let mut profile = StabilizationProfile {
            delay_ms: MIN_ADAPTIVE_DIFF_DELAY,
            ..StabilizationProfile::default()
        };
        profile.observe_output(100, None, true);
        profile.finish_burst(108, 100, true);

        profile.observe_output(125, None, false);
        assert_eq!(profile.delay_ms, MIN_ADAPTIVE_DIFF_DELAY);
        profile.finish_burst(155, 125, false);

        // A burst may look ordinary at first and become structural later. Its
        // provisional protection applies to the in-flight burst only and is
        // rolled back when the complete classifier rejects training.
        profile.observe_output(1_000, None, true);
        profile.finish_burst(1_008, 1_000, true);
        profile.observe_output(1_025, None, true);
        assert!(profile.delay_ms > MIN_ADAPTIVE_DIFF_DELAY);
        profile.observe_output(1_026, None, false);
        profile.finish_burst(1_056, 1_026, false);
        assert_eq!(profile.delay_ms, MIN_ADAPTIVE_DIFF_DELAY);
        assert_eq!(profile.learned_floor_ms, MIN_ADAPTIVE_DIFF_DELAY);
    }

    #[test]
    fn mixed_bursts_remain_nontraining_in_either_batch_order() {
        fn seeded_profile() -> StabilizationProfile {
            let mut profile = StabilizationProfile {
                delay_ms: MIN_ADAPTIVE_DIFF_DELAY,
                ..StabilizationProfile::default()
            };
            profile.observe_output(100, None, true);
            profile.finish_burst(108, 100, true);
            profile
        }

        let mut nontraining_first = seeded_profile();
        nontraining_first.observe_output(125, None, false);
        nontraining_first.observe_output(126, None, true);
        nontraining_first.finish_burst(156, 126, true);
        assert_eq!(nontraining_first.delay_ms, MIN_ADAPTIVE_DIFF_DELAY);
        assert_eq!(nontraining_first.learned_floor_ms, MIN_ADAPTIVE_DIFF_DELAY);

        let mut nontraining_last = seeded_profile();
        nontraining_last.observe_output(125, None, true);
        assert!(nontraining_last.delay_ms > MIN_ADAPTIVE_DIFF_DELAY);
        nontraining_last.observe_output(126, None, false);
        // The cumulative presented summary can end in an ordinary-looking
        // state. Burst-local eligibility must still reject both the earlier
        // title/structural gap and the provisional late-continuation raise.
        nontraining_last.finish_burst(156, 126, true);
        assert_eq!(nontraining_last.delay_ms, MIN_ADAPTIVE_DIFF_DELAY);
        assert_eq!(nontraining_last.learned_floor_ms, MIN_ADAPTIVE_DIFF_DELAY);
    }

    #[test]
    fn a_new_input_does_not_misclassify_the_next_response_as_a_continuation() {
        let mut profile = StabilizationProfile {
            delay_ms: MIN_ADAPTIVE_DIFF_DELAY,
            ..StabilizationProfile::default()
        };
        profile.observe_output(100, Some(90), true);
        profile.finish_burst(108, 100, true);

        profile.observe_output(125, Some(120), true);

        assert_eq!(profile.delay_ms, MIN_ADAPTIVE_DIFF_DELAY);
    }

    #[test]
    fn presented_update_status_collects_each_accessibility_commit_hint() {
        let mut linear = app_with_presented_update(b"line\r\n");
        let status = linear.active_presented_update_status();
        assert!(status.context.is_some());
        assert!(status.finalization_pending);
        assert!(status.completes_linear_output_record);

        let mut explicit = app_with_presented_update(b"\x1b[?2026hworking\x1b[?2026l");
        let status = explicit.active_presented_update_status();
        assert!(status.finalization_pending);
        assert!(status.synchronized_output_closed);

        let mut prompt = app_with_presented_update(b"\x1b]133;A\x07prompt");
        let status = prompt.active_presented_update_status();
        assert!(status.finalization_pending);
        assert!(!status.synchronized_output_closed);

        let mut continuation = app_with_presented_update(b"visible\x1b[");
        let status = continuation.active_presented_update_status();
        assert!(status.finalization_pending);
        assert!(status.parser_continuation);
        assert!(!status.adaptive_quiet_trainable);
    }

    #[test]
    fn shell_semantics_do_not_hide_a_completed_linear_output_record() {
        let mut app = app_with_presented_update(
            b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07first\r\nsecond\r\n",
        );
        let status = app.active_presented_update_status();

        assert!(status.completes_linear_output_record);
    }

    #[test]
    fn fragmented_shell_semantics_do_not_hide_a_completed_linear_output_record() {
        let mut app = app_with_presented_update(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        {
            let view = app.view_stack.root_mut().model();
            view.finalize_changes(0);
            for bytes in [
                b"run\r\n\x1b[?2004l\r".as_slice(),
                b"\x01\x1b[0 q\x02\x1b]2;run\x07\x1b]133;C;\x07".as_slice(),
                b"first\r\nsecond\r\n".as_slice(),
            ] {
                view.process_changes(bytes);
                let frame = view.capture_live_presentation_frame(SurfaceId(1));
                assert!(view.apply_presented_frame(frame));
            }
        }

        let update = app
            .view_stack
            .root_mut()
            .model()
            .accessibility_update_summary();
        assert!(
            update.has_linear_output_report(),
            "fragmented semantic stream lost linear provenance: {update:?}"
        );
        assert!(
            update.completes_linear_output_record(),
            "fragmented semantic stream lost its completed record: {update:?}"
        );
        let status = app.active_presented_update_status();
        assert!(status.completes_linear_output_record);
    }

    #[test]
    fn presented_update_status_is_inactive_without_a_presented_active_base() {
        let stack = ViewStack::new(Box::new(PtyView::new(4, 20)));
        let mut unscheduled = App::new(stack).expect("create app");
        assert_eq!(
            unscheduled.active_presented_update_status(),
            PresentedUpdateStatus::default()
        );

        let mut overlay = app_with_presented_update(b"line\r\n");
        overlay
            .view_stack
            .push(Box::new(MessageView::new(4, 20, "notice", "foreground")));
        assert_eq!(
            overlay.active_presented_update_status(),
            PresentedUpdateStatus::default()
        );
    }

    #[test]
    fn nontraining_bursts_keep_the_legacy_quiet_window() {
        let mut profile = StabilizationProfile {
            delay_ms: MIN_ADAPTIVE_DIFF_DELAY,
            ..StabilizationProfile::default()
        };

        profile.observe_output(100, None, true);
        assert_eq!(
            profile.burst().expect("trainable burst").delay_ms,
            MIN_ADAPTIVE_DIFF_DELAY
        );
        profile.observe_output(101, None, false);
        assert_eq!(profile.burst().expect("mixed burst").delay_ms, DIFF_DELAY);
        profile.finish_burst(131, 101, false);

        profile.observe_output(200, None, false);
        assert_eq!(
            profile.burst().expect("structural burst").delay_ms,
            DIFF_DELAY
        );
    }

    #[test]
    fn stabilization_profile_owns_and_clears_its_burst_deadlines() {
        let mut profile = StabilizationProfile::default();
        profile.observe_output(100, None, true);
        profile.observe_output(125, None, true);

        let burst = profile.burst().expect("active burst");
        assert_eq!(burst.first_output_ms, 100);
        assert_eq!(burst.last_output_ms, 125);
        assert_eq!(burst.delay_ms, DIFF_DELAY);

        profile.finish_burst(155, 125, true);
        assert_eq!(profile.burst(), None);

        profile.rebase_burst_deadline(200);
        profile.observe_output(225, None, true);
        let burst = profile.burst().expect("rebased burst");
        assert_eq!((burst.first_output_ms, burst.last_output_ms), (200, 225));
        profile.cancel_burst_context();
        assert_eq!(profile.burst(), None);

        profile.observe_output(300, None, true);
        profile.reset_context();
        assert_eq!(profile.burst(), None);
        profile.observe_output(400, None, true);
        let burst = profile.burst().expect("new context burst");
        assert_eq!((burst.first_output_ms, burst.last_output_ms), (400, 400));
        assert_eq!(burst.delay_ms, DIFF_DELAY);
    }

    #[test]
    fn retired_profile_churn_is_pruned_before_burst_cancellation() {
        let stack = ViewStack::new(Box::new(PtyView::new(4, 20)));
        let mut app = App::new(stack).expect("create app");
        let mut retained_capacity_ceiling = None;
        let root_id = app.view_stack.root_mut().model().view_id();
        for screen in [ScreenIdentity::Primary, ScreenIdentity::Alternate] {
            let mut profile = StabilizationProfile::default();
            profile.observe_output(1, None, true);
            app.stabilization_profiles.insert(
                super::AccessibilityContext {
                    view_id: root_id,
                    screen,
                },
                profile,
            );
        }

        for generation in 0..32_u64 {
            for offset in 0..128_u64 {
                let mut profile = StabilizationProfile::default();
                profile.observe_output(generation.saturating_add(2).into(), None, true);
                app.stabilization_profiles.insert(
                    super::AccessibilityContext {
                        view_id: ViewId(
                            u64::MAX
                                .saturating_sub(generation.saturating_mul(128))
                                .saturating_sub(offset),
                        ),
                        screen: ScreenIdentity::Primary,
                    },
                    profile,
                );
            }

            let expanded_capacity = app.stabilization_profiles.capacity();
            app.prune_retired_accessibility_views();
            assert_eq!(
                app.stabilization_profiles.len(),
                2,
                "only the two live root-screen profiles may reach the cancellation scan"
            );
            let maximum_reasonable_capacity =
                app.stabilization_profiles.len().saturating_mul(4).max(16);
            assert!(
                app.stabilization_profiles.capacity()
                    <= maximum_reasonable_capacity.saturating_mul(2),
                "profile storage retained capacity {} for only {} live profiles",
                app.stabilization_profiles.capacity(),
                app.stabilization_profiles.len()
            );
            assert!(
                app.stabilization_profiles.capacity() < expanded_capacity,
                "pruning retired profiles must release their backing storage"
            );
            let ceiling =
                *retained_capacity_ceiling.get_or_insert(app.stabilization_profiles.capacity());
            assert!(
                app.stabilization_profiles.capacity() <= ceiling,
                "repeated retired-view churn must not grow retained profile storage"
            );
        }

        app.cancel_stabilization_bursts();
        assert!(
            app.stabilization_profiles
                .values()
                .all(|profile| profile.burst().is_none())
        );
    }
}

#[cfg(test)]
mod wake_deadline_tests {
    use super::{
        App, ApplicationInputOwner, Clock, DeferredKittyRelease, ExpectedTmuxReply,
        ForwardedInputTarget, ForwardedKeyPress, GracefulTeardownMode, PendingDirectGatewayInput,
        PendingForceAbandon, PendingGracefulTeardown, PendingTmuxCommand, PendingTmuxCommandKind,
    };
    use crate::{
        output_scheduler::OutputSchedulerConfig,
        presentation::SurfaceId,
        screen_reader::ScreenReader,
        speech,
        terminal_protocol::{ProbePolicy, StartupProbeBroker},
        tmux_model::PaneId,
        views::{PtyView, ViewStack},
    };
    use std::{cell::Cell, rc::Rc, sync::mpsc, time::Duration};

    struct CountingClock {
        now_ms: Rc<Cell<u128>>,
        reads: Rc<Cell<usize>>,
    }

    impl Clock for CountingClock {
        fn now_ms(&self) -> u128 {
            self.reads.set(self.reads.get().saturating_add(1));
            self.now_ms.get()
        }
    }

    struct SilentDriver;
    impl speech::Driver for SilentDriver {
        fn speak(&mut self, _: &str, _: bool) -> anyhow::Result<()> {
            Ok(())
        }
        fn stop(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn get_rate(&self) -> f32 {
            1.0
        }
        fn set_rate(&mut self, _: f32) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn make_app(initial_ms: u128) -> (App, Rc<Cell<u128>>, Rc<Cell<usize>>) {
        let now_ms = Rc::new(Cell::new(initial_ms));
        let reads = Rc::new(Cell::new(0));
        let clock = CountingClock {
            now_ms: Rc::clone(&now_ms),
            reads: Rc::clone(&reads),
        };
        let stack = ViewStack::new(Box::new(PtyView::new(4, 20)));
        let app = App::new_with_clock(stack, Box::new(clock)).expect("create app");
        (app, now_ms, reads)
    }

    fn assert_wake_agreement(
        app: &mut App,
        reads: &Cell<usize>,
        expected_timeout: Option<Duration>,
    ) {
        reads.set(0);
        let timeout = app.scheduled_output_timeout();
        assert_eq!(
            reads.get(),
            1,
            "scheduled_output_timeout must read clock once"
        );
        assert_eq!(timeout, expected_timeout);

        reads.set(0);
        let wants_tick = app.wants_tick();
        assert_eq!(reads.get(), 1, "wants_tick must read clock once");
        assert_eq!(wants_tick, timeout == Some(Duration::ZERO));
    }

    #[test]
    fn wake_helpers_agree_across_idle_future_due_and_immediate_states() {
        let (mut app, now_ms, reads) = make_app(100);

        // Idle state.
        assert_wake_agreement(&mut app, &reads, None);

        // Future pending-input deadline -> sleeps until boundary, then triggers at == and >.
        app.input.set_pending_input_deadline_for_test(Some(100), 30);
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(30)));
        now_ms.set(129);
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(1)));
        now_ms.set(130);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        now_ms.set(135);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.input.set_pending_input_deadline_for_test(None, 30);
        assert_wake_agreement(&mut app, &reads, None);

        // Immediate tmux background output overrides future deadlines and stays at ZERO.
        app.tmux.pending_force_abandon = Some(PendingForceAbandon {
            connection_id: 1,
            deadline_ms: 200,
        });
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(65)));
        app.tmux
            .pending_background_output
            .enqueue((1, PaneId(1)), b"bg");
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.tmux.pending_background_output.drain_next(1024);
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(65)));
        now_ms.set(200);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.tmux.pending_force_abandon = None;
        assert_wake_agreement(&mut app, &reads, None);

        // Pending direct gateway input wakes immediately even when idle otherwise.
        app.tmux
            .pending_direct_gateway_input
            .push_back(PendingDirectGatewayInput {
                connection_id: 1,
                bytes: b"x".to_vec(),
            });
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.tmux.pending_direct_gateway_input.clear();

        // Pending view announcement and deferred Kitty release agree across boundary.
        app.presentation.pending_view_announcement = true;
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.presentation.pending_view_announcement = false;
        app.input
            .push_deferred_kitty_release_for_test(DeferredKittyRelease {
                press: ForwardedKeyPress {
                    owner: ApplicationInputOwner {
                        route: ForwardedInputTarget::RootPty,
                        view_id: crate::presentation::ViewId(1),
                        application_context_epoch: 1,
                    },
                    kitty_keyboard_flags: 1,
                },
                bytes: b"\x1b[97;1:3u".to_vec(),
                release_at_ms: 250,
            });
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(50)));
        now_ms.set(250);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.input.clear_deferred_kitty_releases_for_test();

        // Graceful teardown and tmux termination deadlines agree.
        app.tmux.pending_graceful_teardown = Some(PendingGracefulTeardown {
            remaining: Default::default(),
            awaiting: Some(1),
            awaiting_deadline_ms: Some(300),
            mode: GracefulTeardownMode::Interactive,
        });
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(50)));
        now_ms.set(300);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.tmux.pending_graceful_teardown = None;

        app.tmux.termination_deadline_ms = Some(340);
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(40)));
        now_ms.set(340);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.tmux.termination_deadline_ms = None;
        assert_wake_agreement(&mut app, &reads, None);
    }

    #[test]
    fn wake_helpers_agree_for_stabilization_url_opener_and_color_probe_wait() {
        let (mut app, now_ms, reads) = make_app(1_000);
        app.enable_output_scheduler(OutputSchedulerConfig::default());
        let mut sr = ScreenReader::new(speech::Speech::new(Box::new(SilentDriver)));

        // Stabilization deadline: future wait until quiet boundary, then immediate at deadline.
        {
            let view = app.view_stack.root_mut().model();
            view.process_changes(b"partial");
            let frame = view.capture_live_presentation_frame(SurfaceId(1));
            assert!(view.apply_presented_frame(frame));
        }
        let view_id = app.view_stack.root_mut().model().view_id();
        let screen = app.view_stack.root_mut().model().screen().screen;
        app.presentation.presented_accessibility_view = Some(view_id);
        app.note_accessibility_update(
            super::AccessibilityContext { view_id, screen },
            1_000,
            false,
            true,
        );
        let expected_delay = u128::from(super::DIFF_DELAY);
        assert_wake_agreement(
            &mut app,
            &reads,
            Some(Duration::from_millis(
                expected_delay.try_into().expect("delay fits u64"),
            )),
        );
        now_ms.set(1_000 + expected_delay);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        assert!(app.maybe_finalize_changes(&mut sr).unwrap());
        assert_wake_agreement(&mut app, &reads, None);

        // Pending URL opener poll deadline.
        let (release, wait) = mpsc::channel();
        app.url_opener
            .open_with("https://example.test", now_ms.get(), move |_| {
                let _ = wait.recv();
                Ok(())
            })
            .unwrap();
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(50)));
        now_ms.set(now_ms.get() + 50);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        release.send(()).unwrap();
        let poll_limit = std::time::Instant::now() + Duration::from_secs(2);
        while app.url_opener.next_poll_ms().is_some() {
            app.handle_tick(&mut sr, &mut Vec::new(), &mut Vec::new())
                .unwrap();
            assert!(std::time::Instant::now() < poll_limit);
            std::thread::yield_now();
        }
        assert_wake_agreement(&mut app, &reads, None);

        // Startup probe color wait queues only ColorReport until its deadline elapses.
        let mut broker = StartupProbeBroker::new(
            app.presentation.physical_profile.clone(),
            ProbePolicy::safe(),
            now_ms.get(),
        );
        let _ = broker.startup_queries();
        let color_deadline = broker
            .color_wait_deadline_ms()
            .expect("color wait deadline armed");
        app.presentation.startup_probe_broker = Some(broker);
        app.tmux.pending_commands.push_back(PendingTmuxCommand {
            connection_id: 1,
            bytes: b"send-keys\n".to_vec(),
            expected_replies: vec![ExpectedTmuxReply::UserCommand {
                description: "send-keys".into(),
                show_success: false,
            }],
            kind: PendingTmuxCommandKind::ColorReport(PaneId(1)),
        });
        assert!(color_deadline > now_ms.get());
        assert_wake_agreement(
            &mut app,
            &reads,
            Some(Duration::from_millis(
                (color_deadline - now_ms.get())
                    .try_into()
                    .expect("color deadline fits u64"),
            )),
        );
        now_ms.set(color_deadline);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));

        // Ordinary tmux command wakes immediately even while color wait is active.
        let broker_now = now_ms.get() + 500;
        now_ms.set(broker_now);
        let mut fresh_broker = StartupProbeBroker::new(
            app.presentation.physical_profile.clone(),
            ProbePolicy::safe(),
            broker_now,
        );
        let _ = fresh_broker.startup_queries();
        app.presentation.startup_probe_broker = Some(fresh_broker);
        app.tmux.pending_commands.clear();
        app.tmux.pending_commands.push_back(PendingTmuxCommand {
            connection_id: 1,
            bytes: b"list-panes\n".to_vec(),
            expected_replies: vec![ExpectedTmuxReply::UserCommand {
                description: "list-panes".into(),
                show_success: false,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
    }
}
