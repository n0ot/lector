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
mod lua_automation;
mod paste;
mod protocol;
mod pty;
mod tmux_interaction;
mod tmux_pending;
use tmux_pending::{PendingTmuxPaneVisit, TmuxPaneVisit};
mod tmux_prefix;
mod view_stack;

use deferred_tmux_output::{DeferredTmuxOutput, EnqueueResult};
use lua_automation::LuaTask;

use protocol::{
    FOCUS_IN_EVENT, FOCUS_OUT_EVENT, ModifyOtherKeysStatus, SequenceStatus, focus_event_status,
    is_invalid_ss3_prefix, modify_other_keys_status, osc_status, timed_out_event,
};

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

#[derive(Default)]
struct TmuxGatewayOutputCoalescer {
    pending_ordinary_output: Option<crate::tmux_gateway::GatewayEvent>,
}

impl TmuxGatewayOutputCoalescer {
    /// Combines adjacent same-pane records which the gateway parser produced
    /// from one transport read. The tail is always flushed before
    /// `handle_pty` returns, so terminal mutation and replies never cross a
    /// read boundary.
    fn route_gateway_event(
        &mut self,
        event: crate::tmux_gateway::GatewayEvent,
    ) -> (
        Option<crate::tmux_gateway::GatewayEvent>,
        Option<crate::tmux_gateway::GatewayEvent>,
    ) {
        if let Some((key, incoming_len)) = ordinary_tmux_output_metadata(&event) {
            if incoming_len > TMUX_PANE_OUTPUT_COALESCE_LIMIT_BYTES {
                let pending = self.pending_ordinary_output.take();
                return if pending.is_some() {
                    (pending, Some(event))
                } else {
                    (Some(event), None)
                };
            }
            if let Some(pending) = &mut self.pending_ordinary_output {
                let (pending_key, pending_len) = ordinary_tmux_output_metadata(pending)
                    .expect("only ordinary tmux output is retained for coalescing");
                if pending_key == key
                    && pending_len.saturating_add(incoming_len)
                        <= TMUX_PANE_OUTPUT_COALESCE_LIMIT_BYTES
                {
                    append_ordinary_tmux_output(pending, event);
                    return (None, None);
                }
                let ready = self.pending_ordinary_output.replace(event);
                return (ready, None);
            }
            self.pending_ordinary_output = Some(event);
            return (None, None);
        }

        let pending = self.pending_ordinary_output.take();
        if pending.is_some() {
            (pending, Some(event))
        } else {
            (Some(event), None)
        }
    }

    fn finish(&mut self) -> Option<crate::tmux_gateway::GatewayEvent> {
        self.pending_ordinary_output.take()
    }
}

struct PendingPanePresentation {
    connection_id: u64,
    pane_id: crate::tmux_model::PaneId,
    update: UpdateSummary,
}

/// Presentation-only state for one bounded PTY drain. The direct-root and
/// first-pane paths retain their already-owned update summary without a map or
/// auxiliary heap allocation. Multiple pane sources use one insertion-ordered
/// vector which the renderer maps to surfaces in a linear pass.
#[derive(Default)]
struct PendingPresentationBatch {
    root_update: Option<UpdateSummary>,
    first_pane_update: Option<PendingPanePresentation>,
    additional_pane_updates: Vec<PendingPanePresentation>,
    bell_count: usize,
    authoritative_scene_required: bool,
}

impl PendingPresentationBatch {
    fn has_scene_work(&self) -> bool {
        self.authoritative_scene_required
            || self.root_update.is_some()
            || self.first_pane_update.is_some()
            || !self.additional_pane_updates.is_empty()
            || self.bell_count != 0
    }

    fn push_root(&mut self, update: UpdateSummary, bell_count: usize) {
        self.bell_count = self.bell_count.saturating_add(bell_count);
        if self.authoritative_scene_required {
            return;
        }
        if let Some(pending) = &mut self.root_update {
            pending.merge(update);
        } else {
            self.root_update = Some(update);
        }
    }

    fn push_pane(
        &mut self,
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
        update: UpdateSummary,
        bell_count: usize,
    ) {
        self.bell_count = self.bell_count.saturating_add(bell_count);
        if self.authoritative_scene_required {
            return;
        }
        if let Some(pending) = &mut self.first_pane_update {
            if pending.connection_id == connection_id && pending.pane_id == pane_id {
                pending.update.merge(update);
                return;
            }
        } else {
            self.first_pane_update = Some(PendingPanePresentation {
                connection_id,
                pane_id,
                update,
            });
            return;
        }
        if let Some(pending) = self
            .additional_pane_updates
            .iter_mut()
            .find(|pending| pending.connection_id == connection_id && pending.pane_id == pane_id)
        {
            pending.update.merge(update);
        } else {
            self.additional_pane_updates.push(PendingPanePresentation {
                connection_id,
                pane_id,
                update,
            });
        }
    }

    fn require_authoritative_scene(&mut self, bell_count: usize) {
        self.bell_count = self.bell_count.saturating_add(bell_count);
        self.authoritative_scene_required = true;
        self.root_update = None;
        self.first_pane_update = None;
        self.additional_pane_updates.clear();
    }

    fn pane_updates(self) -> impl Iterator<Item = PendingPanePresentation> {
        self.first_pane_update
            .into_iter()
            .chain(self.additional_pane_updates)
    }
}

fn ordinary_tmux_output_metadata(
    event: &crate::tmux_gateway::GatewayEvent,
) -> Option<((u64, u64), usize)> {
    match event {
        crate::tmux_gateway::GatewayEvent::Control {
            connection_id,
            event: crate::tmux_control::ControlEvent::Output { pane_id, bytes },
        } => Some(((*connection_id, *pane_id), bytes.len())),
        _ => None,
    }
}

fn append_ordinary_tmux_output(
    pending: &mut crate::tmux_gateway::GatewayEvent,
    incoming: crate::tmux_gateway::GatewayEvent,
) {
    let (
        crate::tmux_gateway::GatewayEvent::Control {
            connection_id: pending_connection,
            event:
                crate::tmux_control::ControlEvent::Output {
                    pane_id: pending_pane,
                    bytes: pending_bytes,
                },
        },
        crate::tmux_gateway::GatewayEvent::Control {
            connection_id: incoming_connection,
            event:
                crate::tmux_control::ControlEvent::Output {
                    pane_id: incoming_pane,
                    bytes: incoming_bytes,
                },
        },
    ) = (pending, incoming)
    else {
        unreachable!("only matching ordinary tmux output events are coalesced");
    };
    debug_assert_eq!(*pending_connection, incoming_connection);
    debug_assert_eq!(*pending_pane, incoming_pane);
    pending_bytes.extend(incoming_bytes);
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
    pending_input: VecDeque<u8>,
    pending_input_last_at: Option<u128>,
    pending_input_timeout_ms: u128,
    physical_paste: Option<paste::PhysicalPaste>,
    pending_paste: Option<paste::PendingPaste>,
    last_application_clipboard_announcement_ms: Option<u128>,
    application_replies: ApplicationReplyBroker<SurfaceId>,
    terminal_effect_policy: TerminalEffectPolicy,
    popup_responses: VecDeque<views::PopupResponse>,
    consumed_key_presses: HashSet<(KeyCode, KeyModifiers, KeyEventState)>,
    view_transition_key_presses: HashSet<(KeyCode, KeyModifiers, KeyEventState)>,
    forwarded_key_presses: HashMap<(KeyCode, KeyModifiers, KeyEventState), ForwardedKeyPress>,
    deferred_kitty_releases: VecDeque<DeferredKittyRelease>,
    kitty_ctrl_c_input_handoff: Option<KittyInputHandoff>,
    log_enabled: bool,
    lua_repl_session: Option<views::LuaReplSession>,
    bindings_session: Option<views::BindingsSession>,
    lua_task: Option<LuaTask>,
    next_lua_token: u64,
    last_stdin_update: Option<u128>,
    stabilization_profiles: HashMap<AccessibilityContext, StabilizationProfile>,
    scene_renderer: IncrementalVtRenderer,
    presented_scene: PresentedScene,
    presented_accessibility_view: Option<ViewId>,
    presented_accessibility_location: PresentedLocation,
    /// Monotonic count of bell bytes which crossed a successful physical
    /// terminal flush. Input receipts use this event sequence without making
    /// a bell part of persistent screen state.
    presented_bell_count: u64,
    pending_view_announcement: bool,
    pending_tmux_location_announcement: Option<u64>,
    pending_active_view_read: Option<ViewId>,
    physical_profile: PhysicalTerminalProfile,
    startup_probe_broker: Option<StartupProbeBroker>,
    output_scheduler: Option<OutputScheduler>,
    /// A DEC 2026 watchdog has abandoned the application's atomicity promise,
    /// but accessibility has not yet rebased ordinary stabilization on the
    /// exact fail-open render receipt.
    pending_synchronization_timeout_stabilization: bool,
    /// Exact scheduler bypass generation which owns a still-pending logical
    /// compositor transition. A receipt for an older generation must not
    /// clear a newer overlay/session handoff.
    compositor_transition_bypass_owner: Option<(u64, views::CompositorTransitionToken)>,
    /// A transition render rejected only because older physical bytes still
    /// consume the scheduler budget. Retried once after those bytes drain.
    compositor_transition_retry: Option<views::CompositorTransitionToken>,
    /// Marks the one retry while it is being enqueued so another capacity
    /// rejection cannot re-arm itself into a busy loop.
    compositor_transition_retry_attempt: Option<views::CompositorTransitionToken>,
    physical_lifecycle: PhysicalTerminalLifecycle,
    tmux_gateway: TmuxGatewayRouter,
    tmux_termination_deadline_ms: Option<u128>,
    nested_tmux_gateways: BTreeMap<(u64, u64), NestedTmuxGatewayState>,
    tmux_hierarchy: ConnectionHierarchy,
    tmux_connections: BTreeMap<u64, TmuxConnectionState>,
    pending_tmux_commands: VecDeque<PendingTmuxCommand>,
    waiting_tmux_bootstraps: VecDeque<PendingTmuxCommand>,
    tmux_carrier_leases: BTreeMap<
        (
            u64,
            crate::tmux_model::SessionId,
            crate::tmux_model::WindowId,
        ),
        TmuxCarrierLease,
    >,
    pending_tmux_session_switches: BTreeMap<u64, PendingTmuxSessionSwitch>,
    pending_tmux_pane_visit: Option<PendingTmuxPaneVisit>,
    tmux_pane_visit_serial: u64,
    last_presented_tmux_pane: Option<crate::tmux_model::TmuxPaneIdentity>,
    rejected_tmux_carrier_indices: BTreeMap<
        (
            u64,
            crate::tmux_model::SessionId,
            crate::tmux_model::WindowId,
        ),
        BTreeSet<u32>,
    >,
    active_tmux_connection: Option<u64>,
    pending_confirmation: Option<PendingConfirmation>,
    pending_direct_gateway_input: VecDeque<PendingDirectGatewayInput>,
    pending_graceful_teardown: Option<PendingGracefulTeardown>,
    pending_force_abandon: Option<PendingForceAbandon>,
    last_tmux_bell_source: Option<TmuxBellSource>,
    recent_tmux_bells: BTreeMap<(u64, crate::tmux_model::PaneId), u128>,
    tmux_background_bell_windows: BTreeSet<(u64, crate::tmux_model::WindowId)>,
    pending_tmux_background_output: DeferredTmuxOutput,
    tmux_hidden_output_bytes_this_turn: usize,
    pending_presentation_batch: Option<PendingPresentationBatch>,
    clock: Box<dyn Clock>,
}

struct NestedTmuxGatewayState {
    router: TmuxGatewayRouter,
    active_local_connection_id: Option<u64>,
    active_global_connection_id: Option<u64>,
    termination_deadline_ms: Option<u128>,
}

impl NestedTmuxGatewayState {
    fn new() -> Self {
        Self {
            router: TmuxGatewayRouter::new(),
            active_local_connection_id: None,
            active_global_connection_id: None,
            termination_deadline_ms: None,
        }
    }
}

struct TmuxConnectionState {
    id: u64,
    topology: Arc<TmuxTopology>,
    initial_command_seen: bool,
    inventory_replies_remaining: usize,
    pending_inventory: Vec<Vec<u8>>,
    pending_inventory_bytes: usize,
    pending_inventory_lines: usize,
    inventory_failed: bool,
    inventory_failure_detail: Option<String>,
    /// A topology notification arrived while this inventory generation was in
    /// flight. Its multi-command snapshot may straddle that change and must be
    /// drained for reply correlation but never published.
    inventory_invalidated: bool,
    inventory_phase: TmuxInventoryPhase,
    expected_replies: VecDeque<ExpectedTmuxReply>,
    has_inventory: bool,
    inventory_retry_count: u8,
    command_history: Vec<String>,
    prefix_state: Option<TmuxPrefixState>,
    key_table_override: Option<String>,
    pane_flow: BTreeMap<crate::tmux_model::PaneId, TmuxPaneFlowState>,
    pending_pane_captures: BTreeMap<crate::tmux_model::PaneId, PendingTmuxPaneCapture>,
    bootstrap_geometry_retries: BTreeSet<crate::tmux_model::PaneId>,
    flow_control_policy_accepted: Option<bool>,
    flow_control_verified: Option<bool>,
    flow_control_warning_announced: bool,
    capture_line_flags_supported: Option<bool>,
    capture_mode_unavailable: bool,
    last_announced_location: Option<crate::tmux_model::TmuxLocation>,
    preferred_location: Option<crate::tmux_model::TmuxLocation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TmuxCarrierLease {
    parent_connection_id: u64,
    session_id: crate::tmux_model::SessionId,
    window_id: crate::tmux_model::WindowId,
    index: u32,
    verified: bool,
}

struct PendingTmuxSessionSwitch {
    destination_session_id: crate::tmux_model::SessionId,
    following_commands: Vec<String>,
    pane_visit: Option<TmuxPaneVisit>,
    rejected_indices: BTreeSet<u32>,
    stage: TmuxSessionSwitchStage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TmuxSessionSwitchStage {
    Planning,
    Creating {
        window_id: crate::tmux_model::WindowId,
        index: u32,
    },
    Verifying {
        window_id: crate::tmux_model::WindowId,
        index: u32,
    },
    Switching {
        source_session_id: Option<crate::tmux_model::SessionId>,
        command_succeeded: bool,
        notification_observed: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TmuxSessionChange {
    NotApplicable,
    Target(crate::tmux_model::SessionId),
    Detach,
    Unsafe,
}

struct PendingTmuxPaneCapture {
    metadata: crate::tmux_model::PaneCaptureMetadata,
    output: Option<Vec<Vec<u8>>>,
    pending_escape: Vec<u8>,
    line_flags: bool,
    parser_continuation_available: bool,
    failed: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum BootstrapCaptureStage {
    TerminalState,
    PendingEscape,
    ScreenSelector,
    Screen,
}

#[derive(Clone)]
struct PendingTmuxBootstrap {
    pane_id: crate::tmux_model::PaneId,
    line_flags: bool,
    stage: BootstrapCaptureStage,
    selects_mode: bool,
    geometry_retried: bool,
    recovered: crate::tmux_panes::BootstrapTerminalState,
}

struct TmuxBootstrapRequest {
    pane_id: crate::tmux_model::PaneId,
    line_flags: bool,
    sample_terminal_state: bool,
    geometry_retried: bool,
}

enum TmuxPaneResyncResult {
    Success(
        crate::tmux_model::PaneCaptureMetadata,
        Vec<Vec<u8>>,
        Vec<u8>,
        bool,
        bool,
    ),
    Raced(crate::tmux_model::PaneId),
    Failure(crate::tmux_model::PaneId),
}

enum TmuxCarrierReply {
    Create(
        crate::tmux_model::SessionId,
        crate::tmux_model::WindowId,
        u32,
        bool,
    ),
    Verify(
        crate::tmux_model::SessionId,
        crate::tmux_model::WindowId,
        u32,
        bool,
        Vec<Vec<u8>>,
    ),
    Unlink(
        crate::tmux_model::SessionId,
        crate::tmux_model::WindowId,
        u32,
        bool,
    ),
    SessionSwitch(crate::tmux_model::SessionId, bool),
    Move(
        crate::tmux_model::SessionId,
        crate::tmux_model::WindowId,
        u32,
        u32,
        bool,
    ),
    MoveVerify(
        crate::tmux_model::SessionId,
        crate::tmux_model::WindowId,
        u32,
        u32,
        bool,
        Vec<Vec<u8>>,
    ),
}

struct TmuxTreeReply {
    view_id: ViewId,
    kind: views::TmuxTreeQuery,
    status: crate::tmux_control::CommandStatus,
    output: Vec<Vec<u8>>,
}

/// Deferred effects of one connection transition, applied in App's fixed order.
/// Independent topology data can accompany a reply; see the co-occurrence audit.
#[derive(Default)]
struct TmuxControlStep {
    pane_resync_result: Option<TmuxPaneResyncResult>,
    carrier_reply: Option<TmuxCarrierReply>,
    tree_reply: Option<TmuxTreeReply>,
    pane_visit_reply: Option<(TmuxPaneVisit, bool)>,
    request_resync: bool,
    sync_topology: bool,
    render_topology: bool,
    bootstrap_reply: Option<(
        PendingTmuxBootstrap,
        crate::tmux_control::CommandStatus,
        Vec<Vec<u8>>,
    )>,
    bootstrap_retries: Vec<TmuxBootstrapRequest>,
    bootstrap_status_sampled: Option<crate::tmux_model::PaneId>,
    pane_resync_probe: Option<crate::tmux_model::PaneCaptureMetadata>,
    pane_resync_request: Option<crate::tmux_model::PaneId>,
    pane_resume_request: Option<crate::tmux_model::PaneId>,
    pane_output: Option<(crate::tmux_model::PaneId, Vec<u8>)>,
    user_command_result: Option<(
        crate::tmux_control::CommandStatus,
        String,
        Vec<Vec<u8>>,
        bool,
    )>,
    notification_popup: Option<(bool, String)>,
    inventory_terminal_failure: Option<(bool, String)>,
    lost_gateway_carrier: Option<crate::tmux_model::PaneId>,
    inventory_applied: bool,
    location_changed: bool,
    attached_session_changed: bool,
    destroyed_gateway_panes: Vec<crate::tmux_model::PaneId>,
    destroyed_gateway_windows: Vec<crate::tmux_model::WindowId>,
    native_copy_mode_panes: Vec<crate::tmux_model::PaneId>,
    open_review_for_native_copy_mode: bool,
}

impl TmuxConnectionState {
    /// Connection-local event/reply transition; see docs/internals/tmux/transitions.md.
    /// None preserves the initial-command early exit without consuming a reply.
    fn step_control(
        &mut self,
        event: crate::tmux_control::ControlEvent,
        now_ms: u128,
        connection_is_presented: bool,
        active_gateway_path: &[(u64, crate::tmux_model::PaneId)],
    ) -> Result<Option<TmuxControlStep>> {
        let connection_id = self.id;
        let connection = self;
        let mut step = TmuxControlStep::default();
        let had_inventory = connection.has_inventory;
        let previous_attached_session = connection.topology.attached_session();
        let previous_location = connection.topology.attached_location();
        match event {
            crate::tmux_control::ControlEvent::Command { status, output, .. } => {
                if !connection.initial_command_seen {
                    connection.initial_command_seen = true;
                    return Ok(None);
                }
                match connection.expected_replies.pop_front() {
                    Some(ExpectedTmuxReply::Inventory) => {
                        connection.inventory_replies_remaining =
                            connection.inventory_replies_remaining.saturating_sub(1);
                        if status == crate::tmux_control::CommandStatus::Success {
                            connection.append_inventory(output);
                        } else {
                            connection.record_inventory_error(&output);
                        }
                        if connection.inventory_replies_remaining == 0 {
                            connection.inventory_phase = TmuxInventoryPhase::Idle;
                            let inventory = connection.take_inventory();
                            let inventory_invalidated =
                                std::mem::take(&mut connection.inventory_invalidated);
                            let previous_panes = connection
                                .topology
                                .panes()
                                .keys()
                                .copied()
                                .collect::<Vec<_>>();
                            let previous_windows = connection
                                .topology
                                .windows()
                                .keys()
                                .copied()
                                .collect::<Vec<_>>();
                            let inventory_error = if inventory_invalidated {
                                None
                            } else if connection.inventory_failed {
                                Some(connection.inventory_failure_detail.clone().unwrap_or_else(
                                    || "tmux inventory transaction failed".to_owned(),
                                ))
                            } else if let Some(topology) = Arc::get_mut(&mut connection.topology) {
                                topology
                                    .replace_inventory(&inventory)
                                    .err()
                                    .map(|error| error.to_string())
                            } else {
                                match connection.topology.replaced_inventory(&inventory) {
                                    Ok(next) => {
                                        connection.topology = Arc::new(next);
                                        None
                                    }
                                    Err(error) => Some(error.to_string()),
                                }
                            };
                            if inventory_invalidated {
                                // Inventory is a sequence of independent
                                // tmux commands. A topology notification
                                // between their replies proves this
                                // generation may be a mixed snapshot. Drain
                                // it, retain the last valid model, and begin
                                // a fresh generation after the notification.
                                if !connection.topology.needs_resync() {
                                    Arc::make_mut(&mut connection.topology).mark_resync_required();
                                }
                                connection.inventory_retry_count = 0;
                                step.request_resync = true;
                            } else if let Some(detail) = inventory_error {
                                if !connection.topology.needs_resync() {
                                    Arc::make_mut(&mut connection.topology).mark_resync_required();
                                }
                                if connection.inventory_retry_count == 0 {
                                    connection.inventory_retry_count = 1;
                                    step.request_resync = true;
                                } else {
                                    step.inventory_terminal_failure =
                                        Some((connection.has_inventory, detail));
                                }
                            } else {
                                connection.key_table_override = None;
                                let active_pane = connection.topology.attached_active_pane();
                                step.native_copy_mode_panes.extend(
                                    connection
                                        .topology
                                        .panes()
                                        .values()
                                        .filter(|pane| pane.mode == "copy-mode")
                                        .map(|pane| pane.id),
                                );
                                step.open_review_for_native_copy_mode = connection_is_presented
                                    && active_pane.is_some_and(|active| {
                                        step.native_copy_mode_panes.contains(&active)
                                    });
                                if !step.native_copy_mode_panes.is_empty() {
                                    let topology = Arc::make_mut(&mut connection.topology);
                                    for pane_id in &step.native_copy_mode_panes {
                                        topology.clear_native_copy_mode(*pane_id);
                                    }
                                }
                                step.destroyed_gateway_panes.extend(
                                    previous_panes.into_iter().filter(|pane_id| {
                                        connection.topology.pane(*pane_id).is_none()
                                    }),
                                );
                                step.destroyed_gateway_windows.extend(
                                    previous_windows.into_iter().filter(|window_id| {
                                        connection.topology.window(*window_id).is_none()
                                    }),
                                );
                                connection.has_inventory = true;
                                connection.inventory_retry_count = 0;
                                step.inventory_applied = true;
                                step.sync_topology = true;
                                step.render_topology = true;
                                if connection.flow_control_verified == Some(false)
                                    && !connection.flow_control_warning_announced
                                {
                                    connection.flow_control_warning_announced = true;
                                    step.notification_popup = Some((
                                        true,
                                        "tmux did not retain the pause-after=1 control-client flag; automatic loss-bounded pane recovery is unavailable in this tmux version"
                                            .to_owned(),
                                    ));
                                }
                            }
                            if !step.request_resync {
                                connection.reset_inventory_attempt();
                            }
                        }
                    }
                    Some(ExpectedTmuxReply::FlowControlPolicy) => {
                        connection.flow_control_policy_accepted =
                            Some(status == crate::tmux_control::CommandStatus::Success);
                    }
                    Some(ExpectedTmuxReply::FlowControlVerification) => {
                        let retained = status == crate::tmux_control::CommandStatus::Success
                            && output.iter().any(|line| {
                                line.split(|byte| *byte == b',')
                                    .any(|flag| flag == b"pause-after=1")
                            });
                        connection.flow_control_verified =
                            Some(connection.flow_control_policy_accepted == Some(true) && retained);
                    }
                    Some(ExpectedTmuxReply::Bootstrap(mut capture)) => {
                        use crate::tmux_control::CommandStatus;

                        let pane_id = capture.pane_id;
                        let line_flags_unavailable = capture.line_flags
                            && Self::tmux_capture_flag_unsupported(status, &output, b"-F");
                        let mode_unavailable = capture.selects_mode
                            && Self::tmux_capture_flag_unsupported(status, &output, b"-M");
                        if status == CommandStatus::Success
                            && capture.stage != BootstrapCaptureStage::Screen
                        {
                            match capture.stage {
                                BootstrapCaptureStage::TerminalState => {
                                    capture.recovered.metadata = match output.as_slice() {
                                        [line] => crate::tmux_model::parse_pane_capture_metadata(
                                            line, pane_id,
                                        )
                                        .ok(),
                                        _ => None,
                                    };
                                    capture.stage = BootstrapCaptureStage::PendingEscape;
                                    step.bootstrap_status_sampled = Some(pane_id);
                                }
                                BootstrapCaptureStage::PendingEscape => {
                                    capture.recovered.pending_escape =
                                        join_tmux_command_output(&output);
                                    capture.stage = if capture.selects_mode {
                                        BootstrapCaptureStage::ScreenSelector
                                    } else {
                                        BootstrapCaptureStage::Screen
                                    };
                                }
                                BootstrapCaptureStage::ScreenSelector => {
                                    capture.stage = BootstrapCaptureStage::Screen;
                                }
                                BootstrapCaptureStage::Screen => unreachable!(),
                            }
                            // This is still the same parsed command sequence.
                            // Keep one bounded reply-queue slot until it ends.
                            connection
                                .expected_replies
                                .push_front(ExpectedTmuxReply::Bootstrap(capture));
                        } else if (line_flags_unavailable || mode_unavailable)
                            && connection.topology.pane(pane_id).is_some()
                        {
                            if line_flags_unavailable {
                                connection.capture_line_flags_supported = Some(false);
                            }
                            connection.capture_mode_unavailable |= mode_unavailable;
                            step.bootstrap_retries.push(TmuxBootstrapRequest {
                                pane_id,
                                line_flags: connection.capture_line_flags_supported != Some(false),
                                sample_terminal_state: connection
                                    .topology
                                    .bootstrap_samples_terminal_state(),
                                geometry_retried: capture.geometry_retried,
                            });
                        } else if connection.topology.pane(pane_id).is_some() {
                            // A parse error can abort the rest of the batch.
                            if capture.line_flags && status == CommandStatus::Success {
                                connection.capture_line_flags_supported = Some(true);
                            }
                            let mut status = status;
                            if status == CommandStatus::Success
                                && let Some(metadata) = &capture.recovered.metadata
                            {
                                if connection.topology.capture_matches_pane_layout(metadata) {
                                    // A layout notification can arrive before the corresponding
                                    // inventory. Keep reconciliation at the accepted capture size.
                                    step.sync_topology = connection
                                        .topology
                                        .needs_pane_capture_size_update(metadata)
                                        && Arc::make_mut(&mut connection.topology)
                                            .update_pane_capture_size(metadata);
                                } else if !capture.geometry_retried {
                                    step.request_resync = true;
                                    connection.bootstrap_geometry_retries.insert(pane_id);
                                    return Ok(Some(step));
                                } else {
                                    // We still have no layout for these cells. Publish only the
                                    // live output buffered during bootstrap.
                                    status = CommandStatus::Error;
                                }
                            }
                            step.bootstrap_reply = Some((capture, status, output));
                        }
                    }
                    Some(ExpectedTmuxReply::PaneResyncProbe(pane_id)) => {
                        if let Some(flow) = connection.pane_flow.get_mut(&pane_id) {
                            flow.resync_in_flight = false;
                        }
                        let metadata = (status == crate::tmux_control::CommandStatus::Success
                            && output.len() == 1)
                            .then(|| {
                                crate::tmux_model::parse_pane_capture_metadata(&output[0], pane_id)
                                    .ok()
                            })
                            .flatten();
                        if let Some(metadata) = metadata {
                            connection.pending_pane_captures.insert(
                                pane_id,
                                PendingTmuxPaneCapture {
                                    metadata: metadata.clone(),
                                    output: None,
                                    pending_escape: Vec::new(),
                                    line_flags: connection.capture_line_flags_supported
                                        != Some(false),
                                    parser_continuation_available: false,
                                    failed: false,
                                },
                            );
                            step.pane_resync_probe = Some(metadata);
                        } else {
                            connection.pending_pane_captures.remove(&pane_id);
                            step.pane_resync_result = Some(TmuxPaneResyncResult::Failure(pane_id));
                        }
                    }
                    Some(ExpectedTmuxReply::PaneResyncContinue(pane_id)) => {
                        let flow = connection.pane_flow.entry(pane_id).or_default();
                        flow.pause_requested = false;
                        flow.resume_requested = false;
                        if status == crate::tmux_control::CommandStatus::Success {
                            flow.is_paused = false;
                        } else if let Some(capture) =
                            connection.pending_pane_captures.get_mut(&pane_id)
                        {
                            // The capture commands later in this batch will
                            // still run. Reject their snapshot: a failed
                            // continue did not establish a clean boundary
                            // with subsequent pane output.
                            capture.failed = true;
                        }
                    }
                    Some(ExpectedTmuxReply::PaneResyncCapture(pane_id)) => {
                        if let Some(capture) = connection.pending_pane_captures.get_mut(&pane_id) {
                            if status == crate::tmux_control::CommandStatus::Success {
                                capture.output = Some(output);
                            } else {
                                capture.failed = true;
                            }
                        }
                    }
                    Some(ExpectedTmuxReply::PaneResyncPendingEscape(pane_id)) => {
                        if let Some(capture) = connection.pending_pane_captures.get_mut(&pane_id)
                            && status == crate::tmux_control::CommandStatus::Success
                        {
                            capture.pending_escape = join_tmux_command_output(&output);
                            capture.parser_continuation_available = true;
                        }
                    }
                    Some(ExpectedTmuxReply::PaneResyncVerify(pane_id)) => {
                        if let Some(flow) = connection.pane_flow.get_mut(&pane_id) {
                            flow.resync_in_flight = false;
                        }
                        let post_metadata = (status == crate::tmux_control::CommandStatus::Success
                            && output.len() == 1)
                            .then(|| {
                                crate::tmux_model::parse_pane_capture_metadata(&output[0], pane_id)
                                    .ok()
                            })
                            .flatten();
                        let capture = connection.pending_pane_captures.remove(&pane_id);
                        match (capture, post_metadata) {
                            (Some(capture), Some(post_metadata))
                                if !capture.failed
                                    && capture.output.is_some()
                                    && capture.metadata.capture_basis_matches(&post_metadata) =>
                            {
                                let metadata_ok = match connection
                                    .topology
                                    .pane(post_metadata.pane_id)
                                    .map(|pane| pane.matches_capture_metadata(&post_metadata))
                                {
                                    Some(true) => true,
                                    Some(false) => Arc::make_mut(&mut connection.topology)
                                        .update_pane_capture_metadata(&post_metadata)
                                        .is_ok(),
                                    None => false,
                                };
                                if metadata_ok {
                                    step.pane_resync_result = Some(TmuxPaneResyncResult::Success(
                                        post_metadata,
                                        capture.output.expect("capture output checked above"),
                                        capture.pending_escape,
                                        capture.line_flags,
                                        capture.parser_continuation_available,
                                    ));
                                } else {
                                    step.pane_resync_result =
                                        Some(TmuxPaneResyncResult::Failure(pane_id));
                                }
                            }
                            (Some(capture), Some(_))
                                if !capture.failed && capture.output.is_some() =>
                            {
                                step.pane_resync_result =
                                    Some(TmuxPaneResyncResult::Raced(pane_id));
                            }
                            _ => {
                                step.pane_resync_result =
                                    Some(TmuxPaneResyncResult::Failure(pane_id))
                            }
                        }
                    }
                    Some(ExpectedTmuxReply::PanePause(pane_id)) => {
                        let pane_is_presented = Self::tmux_pane_is_presented(
                            connection,
                            connection_is_presented,
                            active_gateway_path,
                            pane_id,
                        );
                        let flow = connection.pane_flow.entry(pane_id).or_default();
                        flow.pause_requested = false;
                        if status == crate::tmux_control::CommandStatus::Error {
                            flow.is_paused = false;
                            if flow.final_resync_requested {
                                flow.final_resync_requested = false;
                                flow.status = TmuxFlowStatus::ResyncFailed;
                                flow.consecutive_resync_failures =
                                    flow.consecutive_resync_failures.saturating_add(1);
                                flow.resync_failures = flow.resync_failures.saturating_add(1);
                                let retry_delay = Self::tmux_flow_retry_delay_ms(
                                    flow.consecutive_resync_failures,
                                );
                                flow.resync_after_ms =
                                    pane_is_presented.then_some(now_ms.saturating_add(retry_delay));
                            } else if flow.status != TmuxFlowStatus::Running {
                                Self::mark_tmux_pane_capture_required(flow);
                                if pane_is_presented && !flow.resync_requested {
                                    step.pane_resync_request = Some(pane_id);
                                }
                            }
                        } else {
                            flow.is_paused = true;
                            if flow.final_resync_requested
                                && pane_is_presented
                                && !flow.resync_requested
                            {
                                step.pane_resync_request = Some(pane_id);
                            }
                        }
                    }
                    Some(ExpectedTmuxReply::PaneContinue(pane_id)) => {
                        let pane_is_presented = Self::tmux_pane_is_presented(
                            connection,
                            connection_is_presented,
                            active_gateway_path,
                            pane_id,
                        );
                        let flow = connection.pane_flow.entry(pane_id).or_default();
                        flow.resume_requested = false;
                        flow.pause_requested = false;
                        if status == crate::tmux_control::CommandStatus::Success {
                            let capture_preceded_resume = flow.resync_requested;
                            flow.is_paused = false;
                            if flow.status != TmuxFlowStatus::Running {
                                Self::mark_tmux_pane_capture_required(flow);
                                if capture_preceded_resume {
                                    Self::schedule_tmux_pane_recapture(flow, now_ms);
                                } else if pane_is_presented {
                                    step.pane_resync_request = Some(pane_id);
                                }
                            }
                        } else if (flow.is_paused || flow.pause_requested)
                            && flow.status != TmuxFlowStatus::Running
                        {
                            Self::mark_tmux_pane_capture_required(flow);
                            flow.consecutive_resync_failures =
                                flow.consecutive_resync_failures.saturating_add(1);
                            flow.resync_failures = flow.resync_failures.saturating_add(1);
                            let retry_delay =
                                Self::tmux_flow_retry_delay_ms(flow.consecutive_resync_failures);
                            flow.resync_after_ms =
                                pane_is_presented.then_some(now_ms.saturating_add(retry_delay));
                        }
                    }
                    Some(ExpectedTmuxReply::CarrierLeaseCreate {
                        session_id,
                        window_id,
                        index,
                    }) => {
                        step.carrier_reply = Some(TmuxCarrierReply::Create(
                            session_id,
                            window_id,
                            index,
                            status == crate::tmux_control::CommandStatus::Success,
                        ));
                    }
                    Some(ExpectedTmuxReply::CarrierLeaseVerify {
                        session_id,
                        window_id,
                        index,
                    }) => {
                        step.carrier_reply = Some(TmuxCarrierReply::Verify(
                            session_id,
                            window_id,
                            index,
                            status == crate::tmux_control::CommandStatus::Success,
                            output,
                        ));
                    }
                    Some(ExpectedTmuxReply::CarrierLeaseUnlink {
                        session_id,
                        window_id,
                        index,
                    }) => {
                        step.carrier_reply = Some(TmuxCarrierReply::Unlink(
                            session_id,
                            window_id,
                            index,
                            status == crate::tmux_control::CommandStatus::Success,
                        ));
                    }
                    Some(ExpectedTmuxReply::CarrierSessionSwitch { session_id }) => {
                        step.carrier_reply = Some(TmuxCarrierReply::SessionSwitch(
                            session_id,
                            status == crate::tmux_control::CommandStatus::Success,
                        ));
                    }
                    Some(ExpectedTmuxReply::CarrierLeaseMove {
                        session_id,
                        window_id,
                        old_index,
                        new_index,
                    }) => {
                        step.carrier_reply = Some(TmuxCarrierReply::Move(
                            session_id,
                            window_id,
                            old_index,
                            new_index,
                            status == crate::tmux_control::CommandStatus::Success,
                        ));
                    }
                    Some(ExpectedTmuxReply::CarrierLeaseMoveVerify {
                        session_id,
                        window_id,
                        old_index,
                        new_index,
                    }) => {
                        step.carrier_reply = Some(TmuxCarrierReply::MoveVerify(
                            session_id,
                            window_id,
                            old_index,
                            new_index,
                            status == crate::tmux_control::CommandStatus::Success,
                            output,
                        ));
                    }
                    Some(ExpectedTmuxReply::TreeChooser { view_id, kind }) => {
                        step.tree_reply = Some(TmuxTreeReply {
                            view_id,
                            kind,
                            status,
                            output,
                        });
                    }
                    Some(ExpectedTmuxReply::PaneVisit(visit)) => {
                        step.pane_visit_reply =
                            Some((visit, status == crate::tmux_control::CommandStatus::Success));
                    }
                    Some(ExpectedTmuxReply::Ignored) => {}
                    Some(ExpectedTmuxReply::UserCommand {
                        description,
                        show_success,
                    }) => {
                        if crate::tmux_prefix::command_may_change_key_configuration(&description)
                            && connection.inventory_phase == TmuxInventoryPhase::Idle
                        {
                            if !connection.topology.needs_resync() {
                                Arc::make_mut(&mut connection.topology).mark_resync_required();
                            }
                            connection.inventory_retry_count = 0;
                            step.request_resync = true;
                        }
                        if status == crate::tmux_control::CommandStatus::Error
                            || show_success
                            || !output.is_empty()
                        {
                            step.user_command_result =
                                Some((status, description, output, show_success));
                        }
                    }
                    None => {}
                }
            }
            crate::tmux_control::ControlEvent::Output { pane_id, bytes } => {
                let pane_id = crate::tmux_model::PaneId(pane_id);
                connection.pane_flow.entry(pane_id).or_default();
                step.pane_output = Some((pane_id, bytes));
            }
            crate::tmux_control::ControlEvent::ExtendedOutput {
                pane_id,
                age_ms,
                bytes,
                ..
            } => {
                let pane_id = crate::tmux_model::PaneId(pane_id);
                let flow = connection.pane_flow.entry(pane_id).or_default();
                flow.last_extended_output_age_ms = Some(age_ms);
                step.pane_output = Some((pane_id, bytes));
            }
            crate::tmux_control::ControlEvent::Pause { pane_id } => {
                let pane_id = crate::tmux_model::PaneId(pane_id);
                if active_gateway_path.contains(&(connection_id, pane_id)) {
                    // tmux's control-mode pause notification means bytes
                    // for this client were discarded. A pane capture can
                    // repair an ordinary terminal, but never a nested
                    // control protocol stream.
                    step.lost_gateway_carrier = Some(pane_id);
                } else {
                    let pane_is_presented = Self::tmux_pane_is_presented(
                        connection,
                        connection_is_presented,
                        active_gateway_path,
                        pane_id,
                    );
                    let flow = connection.pane_flow.entry(pane_id).or_default();
                    flow.pause_requested = false;
                    flow.is_paused = true;
                    if !flow.final_resync_requested {
                        Self::mark_tmux_pane_capture_required(flow);
                    }
                    if pane_is_presented && !flow.final_resync_requested && !flow.resume_requested {
                        flow.resume_requested = true;
                        step.pane_resume_request = Some(pane_id);
                    }
                }
            }
            crate::tmux_control::ControlEvent::Continue { pane_id } => {
                let pane_id = crate::tmux_model::PaneId(pane_id);
                let pane_is_presented = Self::tmux_pane_is_presented(
                    connection,
                    connection_is_presented,
                    active_gateway_path,
                    pane_id,
                );
                let flow = connection.pane_flow.entry(pane_id).or_default();
                if flow.final_resync_requested && flow.resync_requested {
                    // This continue is the first command in the final
                    // continue-and-capture batch. Keep recovery active;
                    // the capture reply establishes the stream boundary.
                    flow.pause_requested = false;
                    flow.is_paused = false;
                    flow.resume_requested = false;
                } else {
                    let capture_preceded_resume = flow.resync_requested;
                    flow.pause_requested = false;
                    flow.is_paused = false;
                    flow.resume_requested = false;
                    if flow.status != TmuxFlowStatus::Running {
                        Self::mark_tmux_pane_capture_required(flow);
                        if capture_preceded_resume {
                            Self::schedule_tmux_pane_recapture(flow, now_ms);
                        } else if pane_is_presented {
                            step.pane_resync_request = Some(pane_id);
                        }
                    }
                }
            }
            crate::tmux_control::ControlEvent::Notification { name, arguments } => {
                if matches!(name.as_slice(), b"message" | b"config-error") {
                    step.notification_popup = Some((
                        name == b"config-error",
                        String::from_utf8_lossy(&arguments).into_owned(),
                    ));
                } else {
                    let inventory_phase = connection.inventory_phase;
                    let outcome = if let Some(outcome) =
                        connection.topology.notification_noop_outcome(&name)
                    {
                        outcome
                    } else {
                        let previous_panes = connection
                            .topology
                            .panes()
                            .keys()
                            .copied()
                            .collect::<Vec<_>>();
                        let previous_windows = connection
                            .topology
                            .windows()
                            .keys()
                            .copied()
                            .collect::<Vec<_>>();
                        let outcome = Arc::make_mut(&mut connection.topology)
                            .apply_notification(&name, &arguments)?;
                        if outcome == crate::tmux_model::ReconcileOutcome::Applied {
                            step.destroyed_gateway_panes.extend(
                                previous_panes
                                    .into_iter()
                                    .filter(|pane_id| connection.topology.pane(*pane_id).is_none()),
                            );
                            step.destroyed_gateway_windows.extend(
                                previous_windows.into_iter().filter(|window_id| {
                                    connection.topology.window(*window_id).is_none()
                                }),
                            );
                        }
                        outcome
                    };
                    if inventory_phase == TmuxInventoryPhase::InFlight
                        && outcome != crate::tmux_model::ReconcileOutcome::Ignored
                    {
                        // Even an incrementally applicable notification is
                        // newer than some unknown subset of the current
                        // multi-command inventory. Do not let that older
                        // generation overwrite the applied rename, focus,
                        // pane exit, or other topology change.
                        connection.inventory_invalidated = true;
                    }
                    if outcome == crate::tmux_model::ReconcileOutcome::ResyncRequired
                        && inventory_phase == TmuxInventoryPhase::Idle
                    {
                        connection.inventory_retry_count = 0;
                        step.request_resync = true;
                    }
                    step.sync_topology = connection.has_inventory
                        && outcome == crate::tmux_model::ReconcileOutcome::Applied;
                    step.render_topology = step.sync_topology;
                }
            }
            _ => {}
        }
        if step.inventory_applied || step.inventory_terminal_failure.is_some() {
            // Drain any invalidated generation first. A recapture needs the
            // layout from its successor, or the last layout after terminal failure.
            for pane_id in std::mem::take(&mut connection.bootstrap_geometry_retries) {
                if connection.topology.pane(pane_id).is_some() {
                    step.bootstrap_retries.push(TmuxBootstrapRequest {
                        pane_id,
                        line_flags: connection.capture_line_flags_supported != Some(false),
                        sample_terminal_state: true,
                        geometry_retried: true,
                    });
                }
            }
        }
        step.location_changed =
            step.sync_topology && previous_location != connection.topology.attached_location();
        step.attached_session_changed = had_inventory
            && step.sync_topology
            && previous_attached_session != connection.topology.attached_session();
        if step.attached_session_changed {
            // A control client receives pane output only for its attached
            // session. Every pane in the session being entered may
            // therefore have advanced since Lector last observed it.
            // Mark the complete session stale: sync_tmux_panes queues an
            // authoritative capture for its visible panes now and leaves
            // hidden windows to be captured when they are presented.
            let attached_windows = connection
                .topology
                .attached_session()
                .and_then(|session_id| connection.topology.session(session_id))
                .map(|session| session.windows.values().copied().collect::<BTreeSet<_>>())
                .unwrap_or_default();
            let stale_panes = connection
                .topology
                .panes()
                .values()
                .filter(|pane| attached_windows.contains(&pane.window_id))
                .filter(|pane| !active_gateway_path.contains(&(connection_id, pane.id)))
                .map(|pane| pane.id)
                .collect::<Vec<_>>();
            for pane_id in stale_panes {
                let flow = connection.pane_flow.entry(pane_id).or_default();
                Self::mark_tmux_pane_capture_required(flow);
            }
        }
        Ok(Some(step))
    }

    fn mark_tmux_pane_capture_required(flow: &mut TmuxPaneFlowState) {
        flow.status = TmuxFlowStatus::Resynchronizing;
        flow.final_resync_requested = false;
        flow.resync_after_ms = None;
        flow.recapture_hard_deadline_ms = None;
        flow.limitations.extend([
            TmuxResyncLimitation::KittyImages,
            TmuxResyncLimitation::SemanticMetadata,
        ]);
    }

    /// Coalesces output which races an authoritative capture without waiting
    /// forever for a continuously active pane to become quiet. The first
    /// raced byte starts a hard deadline; later bytes may move the soft quiet
    /// deadline only up to that fixed boundary.
    fn schedule_tmux_pane_recapture(flow: &mut TmuxPaneFlowState, now_ms: u128) {
        if flow.final_resync_requested {
            return;
        }
        let hard_deadline = *flow
            .recapture_hard_deadline_ms
            .get_or_insert_with(|| now_ms.saturating_add(TMUX_RECOVERY_HARD_DEADLINE_MS));
        flow.resync_after_ms = Some(
            now_ms
                .saturating_add(TMUX_RECOVERY_QUIET_MS)
                .min(hard_deadline),
        );
    }

    fn tmux_flow_retry_delay_ms(consecutive_failures: u32) -> u128 {
        let exponent = consecutive_failures.saturating_sub(1).min(5);
        TMUX_FLOW_RETRY_BASE_MS
            .saturating_mul(1_u128 << exponent)
            .min(TMUX_FLOW_RETRY_MAX_MS)
    }

    fn tmux_capture_flag_unsupported(
        status: crate::tmux_control::CommandStatus,
        output: &[Vec<u8>],
        flag: &[u8],
    ) -> bool {
        status == crate::tmux_control::CommandStatus::Error
            && output.iter().any(|line| {
                line.trim_ascii_end()
                    .strip_suffix(flag)
                    .is_some_and(|prefix| prefix.ends_with(b"unknown flag "))
            })
    }

    fn complete_tmux_pane_resync(flow: &mut TmuxPaneFlowState) {
        flow.status = TmuxFlowStatus::Running;
        flow.is_paused = false;
        flow.pause_requested = false;
        flow.resume_requested = false;
        flow.resync_requested = false;
        flow.resync_in_flight = false;
        flow.final_resync_requested = false;
        flow.resync_after_ms = None;
        flow.recapture_hard_deadline_ms = None;
        flow.resync_count = flow.resync_count.saturating_add(1);
        flow.consecutive_resync_failures = 0;
        flow.resync_failure_announced = false;
    }

    fn tmux_pane_is_presented(
        connection: &TmuxConnectionState,
        connection_is_presented: bool,
        active_gateway_path: &[(u64, crate::tmux_model::PaneId)],
        pane_id: crate::tmux_model::PaneId,
    ) -> bool {
        let attached_window = connection
            .topology
            .attached_session()
            .and_then(|session_id| connection.topology.session(session_id))
            .and_then(|session| session.active_window);
        (connection_is_presented
            && connection
                .topology
                .pane(pane_id)
                .is_some_and(|pane| Some(pane.window_id) == attached_window))
            || active_gateway_path.contains(&(connection.id, pane_id))
    }

    fn append_inventory(&mut self, output: Vec<Vec<u8>>) {
        if self.inventory_failed {
            return;
        }
        let added_bytes = output.iter().map(Vec::len).sum::<usize>();
        let next_bytes = self.pending_inventory_bytes.checked_add(added_bytes);
        let next_lines = self.pending_inventory_lines.checked_add(output.len());
        if next_bytes.is_none_or(|bytes| bytes > TMUX_INVENTORY_LIMIT_BYTES)
            || next_lines.is_none_or(|lines| lines > TMUX_INVENTORY_LIMIT_LINES)
        {
            self.inventory_failed = true;
            self.inventory_failure_detail =
                Some("tmux inventory exceeded Lector's bounded transaction limits".to_owned());
            self.clear_inventory();
            return;
        }
        self.pending_inventory_bytes = next_bytes.expect("inventory byte total checked");
        self.pending_inventory_lines = next_lines.expect("inventory line total checked");
        self.pending_inventory.extend(output);
    }

    fn take_inventory(&mut self) -> Vec<Vec<u8>> {
        self.pending_inventory_bytes = 0;
        self.pending_inventory_lines = 0;
        std::mem::take(&mut self.pending_inventory)
    }

    fn clear_inventory(&mut self) {
        self.pending_inventory.clear();
        self.pending_inventory_bytes = 0;
        self.pending_inventory_lines = 0;
    }

    fn record_inventory_error(&mut self, output: &[Vec<u8>]) {
        self.inventory_failed = true;
        self.clear_inventory();
        if self.inventory_failure_detail.is_some() {
            return;
        }
        let detail = output
            .iter()
            .take(8)
            .map(|line| String::from_utf8_lossy(line))
            .collect::<Vec<_>>()
            .join("\n");
        self.inventory_failure_detail = Some(if detail.is_empty() {
            "tmux rejected an inventory command without an error message".to_owned()
        } else {
            detail.chars().take(4_096).collect()
        });
    }

    fn reset_inventory_attempt(&mut self) {
        self.clear_inventory();
        self.inventory_failed = false;
        self.inventory_failure_detail = None;
    }

    fn begin_inventory_attempt(&mut self) -> bool {
        if self.inventory_phase != TmuxInventoryPhase::Idle {
            return false;
        }
        self.inventory_phase = TmuxInventoryPhase::Queued;
        self.inventory_replies_remaining = crate::tmux_model::INVENTORY_REPLY_COUNT;
        self.inventory_invalidated = false;
        self.reset_inventory_attempt();
        true
    }
}

fn join_tmux_command_output(lines: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index != 0 {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(line);
    }
    bytes
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TmuxInventoryPhase {
    Idle,
    Queued,
    InFlight,
}

#[derive(Clone)]
enum ExpectedTmuxReply {
    PaneVisit(TmuxPaneVisit),
    Inventory,
    FlowControlPolicy,
    FlowControlVerification,
    Bootstrap(PendingTmuxBootstrap),
    PaneResyncProbe(crate::tmux_model::PaneId),
    PaneResyncCapture(crate::tmux_model::PaneId),
    PaneResyncPendingEscape(crate::tmux_model::PaneId),
    PaneResyncVerify(crate::tmux_model::PaneId),
    PaneResyncContinue(crate::tmux_model::PaneId),
    PanePause(crate::tmux_model::PaneId),
    PaneContinue(crate::tmux_model::PaneId),
    CarrierLeaseCreate {
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        index: u32,
    },
    CarrierLeaseVerify {
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        index: u32,
    },
    CarrierLeaseUnlink {
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        index: u32,
    },
    CarrierLeaseMove {
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        old_index: u32,
        new_index: u32,
    },
    CarrierLeaseMoveVerify {
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        old_index: u32,
        new_index: u32,
    },
    CarrierSessionSwitch {
        session_id: crate::tmux_model::SessionId,
    },
    TreeChooser {
        view_id: ViewId,
        kind: views::TmuxTreeQuery,
    },
    Ignored,
    UserCommand {
        description: String,
        show_success: bool,
    },
}

#[derive(Clone)]
struct PendingTmuxCommand {
    connection_id: u64,
    bytes: Vec<u8>,
    expected_replies: Vec<ExpectedTmuxReply>,
    kind: PendingTmuxCommandKind,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PendingTmuxCommandKind {
    Ordinary,
    Resize,
    Input(crate::tmux_model::PaneId),
    ColorReport(crate::tmux_model::PaneId),
}

struct TmuxPrefixState {
    phase: TmuxPrefixPhase,
}

#[derive(Clone, Eq, PartialEq)]
enum TmuxPrefixPhase {
    Awaiting { table: String },
    Repeating { table: String, expires_at_ms: u128 },
}

enum PendingConfirmation {
    Command(PendingTmuxConfirmation),
    Gateway(PendingGatewayConfirmation),
}

impl PendingConfirmation {
    fn connection_id(&self) -> u64 {
        match self {
            Self::Command(confirmation) => confirmation.connection_id,
            Self::Gateway(confirmation) => confirmation.connection_id,
        }
    }
}

struct PendingTmuxConfirmation {
    connection_id: u64,
    command: String,
    target: TmuxConfirmationTarget,
}

struct PendingGatewayConfirmation {
    connection_id: u64,
    action: crate::tmux_lifecycle::GatewayControlAction,
}

struct PendingDirectGatewayInput {
    connection_id: u64,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ForwardedInputTarget {
    RootPty,
    TmuxPane {
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
    },
}

#[derive(Clone, Copy)]
struct ForwardedKeyPress {
    target: ForwardedInputTarget,
    kitty_keyboard_flags: u8,
}

struct DeferredKittyRelease {
    target: ForwardedInputTarget,
    kitty_keyboard_flags: u8,
    bytes: Vec<u8>,
    release_at_ms: u128,
}

#[derive(Clone, Copy)]
struct KittyInputHandoff {
    target: ForwardedInputTarget,
    deadline_ms: u128,
}

struct PendingGracefulTeardown {
    remaining: VecDeque<u64>,
    awaiting: Option<u64>,
    awaiting_deadline_ms: Option<u128>,
    mode: GracefulTeardownMode,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum GracefulTeardownMode {
    Interactive,
    Shutdown,
}

struct PendingForceAbandon {
    connection_id: u64,
    deadline_ms: u128,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TmuxConfirmationTarget {
    Pane(crate::tmux_model::PaneId),
    Window(crate::tmux_model::WindowId),
}

impl App {
    pub fn new(view_stack: views::ViewStack) -> Result<Self> {
        Self::new_with_clock(view_stack, Box::new(StdClock::new()))
    }

    pub fn new_with_clock(mut view_stack: views::ViewStack, clock: Box<dyn Clock>) -> Result<Self> {
        let geometry = view_stack.root_mut().model().live_screen().geometry;
        let physical_profile = PhysicalTerminalProfile::conservative(geometry);
        let presented_accessibility_location = view_stack.active_accessibility_location(true);
        let mut app = Self {
            url_opener: crate::review::links::UrlOpener::default(),
            view_stack,
            pending_input: VecDeque::new(),
            pending_input_last_at: None,
            pending_input_timeout_ms: DEFAULT_LEGACY_ESCAPE_TIMEOUT_MS,
            physical_paste: None,
            pending_paste: None,
            last_application_clipboard_announcement_ms: None,
            application_replies: ApplicationReplyBroker::default(),
            terminal_effect_policy: TerminalEffectPolicy::secure_default(),
            popup_responses: VecDeque::new(),
            consumed_key_presses: HashSet::new(),
            view_transition_key_presses: HashSet::new(),
            forwarded_key_presses: HashMap::new(),
            deferred_kitty_releases: VecDeque::new(),
            kitty_ctrl_c_input_handoff: None,
            log_enabled: false,
            lua_repl_session: None,
            bindings_session: None,
            lua_task: None,
            next_lua_token: 1,
            last_stdin_update: None,
            stabilization_profiles: HashMap::new(),
            scene_renderer: IncrementalVtRenderer::new(RenderCapabilities {
                synchronized_output: false,
                hyperlinks: physical_profile.hyperlinks,
                kitty_graphics: physical_profile.kitty_graphics,
                kitty_keyboard_flags_floor: 0,
                inline_terminal_effects: true,
            }),
            presented_scene: PresentedScene::blank(geometry),
            presented_accessibility_view: None,
            presented_accessibility_location,
            presented_bell_count: 0,
            pending_view_announcement: false,
            pending_tmux_location_announcement: None,
            pending_active_view_read: None,
            physical_profile,
            startup_probe_broker: None,
            output_scheduler: None,
            pending_synchronization_timeout_stabilization: false,
            compositor_transition_bypass_owner: None,
            compositor_transition_retry: None,
            compositor_transition_retry_attempt: None,
            physical_lifecycle: PhysicalTerminalLifecycle::new(None),
            tmux_gateway: TmuxGatewayRouter::new(),
            tmux_termination_deadline_ms: None,
            nested_tmux_gateways: BTreeMap::new(),
            tmux_hierarchy: ConnectionHierarchy::new(),
            tmux_connections: BTreeMap::new(),
            pending_tmux_commands: VecDeque::new(),
            waiting_tmux_bootstraps: VecDeque::new(),
            tmux_carrier_leases: BTreeMap::new(),
            pending_tmux_session_switches: BTreeMap::new(),
            pending_tmux_pane_visit: None,
            tmux_pane_visit_serial: 0,
            last_presented_tmux_pane: None,
            rejected_tmux_carrier_indices: BTreeMap::new(),
            active_tmux_connection: None,
            pending_confirmation: None,
            pending_direct_gateway_input: VecDeque::new(),
            pending_graceful_teardown: None,
            pending_force_abandon: None,
            last_tmux_bell_source: None,
            recent_tmux_bells: BTreeMap::new(),
            tmux_background_bell_windows: BTreeSet::new(),
            pending_tmux_background_output: DeferredTmuxOutput::default(),
            tmux_hidden_output_bytes_this_turn: 0,
            pending_presentation_batch: None,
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
        self.last_tmux_bell_source.as_ref()
    }

    #[must_use]
    pub fn debug_tmux_pane_flow_state(
        &self,
        connection_id: u64,
        pane_id: u64,
    ) -> Option<&TmuxPaneFlowState> {
        self.tmux_connections
            .get(&connection_id)?
            .pane_flow
            .get(&crate::tmux_model::PaneId(pane_id))
    }

    #[must_use]
    pub fn debug_tmux_background_pending_bytes(&self) -> usize {
        self.pending_tmux_background_output.len_bytes()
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
        self.output_scheduler
            .as_ref()
            .map_or(0, OutputScheduler::pending_bytes)
    }

    #[must_use]
    pub const fn debug_compositor_transition_retry_pending(&self) -> bool {
        self.compositor_transition_retry.is_some()
    }

    #[must_use]
    pub fn debug_tmux_pending_command_bytes(&self) -> usize {
        self.pending_tmux_commands
            .iter()
            .chain(&self.waiting_tmux_bootstraps)
            .map(|command| command.bytes.len())
            .sum()
    }

    #[must_use]
    pub fn debug_pending_terminal_input_bytes(&self) -> usize {
        self.pending_input.len()
    }

    #[must_use]
    pub fn debug_tmux_expected_reply_count(&self, connection_id: u64) -> Option<usize> {
        self.tmux_connections
            .get(&connection_id)
            .map(|connection| connection.expected_replies.len())
    }

    fn tmux_bell_source(
        &self,
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
    ) -> Option<TmuxBellSource> {
        let topology = &self.tmux_connections.get(&connection_id)?.topology;
        let session_id = topology.attached_session()?;
        let session = topology.session(session_id)?;
        let pane = topology.pane(pane_id)?;
        if !session
            .windows
            .values()
            .any(|window_id| *window_id == pane.window_id)
        {
            // A control client does not normally receive this stream. Keep the
            // boundary explicit if a synthetic or future source supplies it.
            return None;
        }
        let window = topology.window(pane.window_id)?;
        Some(TmuxBellSource {
            connection_id,
            connection_label: topology.label().to_owned(),
            session_id,
            session_name: session.name.clone(),
            window_id: window.id,
            window_name: window.name.clone(),
            pane_id,
            pane_title: pane.title.clone(),
        })
    }

    fn tmux_bell_concise_announcement(&self, source: &TmuxBellSource) -> Option<String> {
        let topology = &self.tmux_connections.get(&source.connection_id)?.topology;
        let session = topology.session(source.session_id)?;
        let window_index = session
            .windows
            .iter()
            .find_map(|(index, window_id)| (*window_id == source.window_id).then_some(*index))?;
        let pane = topology.pane(source.pane_id)?;
        let pane_count = topology
            .panes()
            .values()
            .filter(|candidate| candidate.window_id == source.window_id)
            .count();
        Some(if pane_count > 1 {
            format!("bell in pane {window_index}.{}", pane.index)
        } else {
            format!("bell in window {window_index}")
        })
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
        let Some(source) = self.tmux_bell_source(connection_id, pane_id) else {
            return Ok(0);
        };
        let now_ms = self.clock.now_ms();
        let key = (connection_id, pane_id);
        if self
            .recent_tmux_bells
            .get(&key)
            .is_some_and(|previous| now_ms.saturating_sub(*previous) < TMUX_BELL_COALESCE_MS)
        {
            return Ok(0);
        }
        let window_is_background = self
            .tmux_connections
            .get(&connection_id)
            .and_then(|connection| connection.topology.session(source.session_id))
            .is_some_and(|session| session.active_window != Some(source.window_id));
        if window_is_background
            && !self
                .tmux_background_bell_windows
                .insert((connection_id, source.window_id))
        {
            return Ok(0);
        }
        self.recent_tmux_bells.insert(key, now_ms);
        self.last_tmux_bell_source = Some(source.clone());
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
                    && let Some(announcement) = self.tmux_bell_concise_announcement(&source)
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
        let colors = profile.virtual_terminal_colors();
        if colors != self.physical_profile.virtual_terminal_colors()
            && let Some(colors) = colors
        {
            self.view_stack.set_virtual_terminal_colors(colors);
        }
        let keyboard_protocol = PhysicalKeyboardProtocol::for_kitty_support(profile.kitty_keyboard);
        let capabilities = RenderCapabilities {
            synchronized_output: self.output_scheduler.is_none() && profile.synchronized_output,
            hyperlinks: profile.hyperlinks,
            kitty_graphics: profile.kitty_graphics,
            kitty_keyboard_flags_floor: keyboard_protocol.kitty_flags_floor(),
            inline_terminal_effects: self.output_scheduler.is_none(),
        };
        if let Some(scheduler) = &mut self.output_scheduler {
            scheduler.set_synchronized_output_supported(profile.synchronized_output);
        }
        self.scene_renderer.set_capabilities(capabilities);
        self.physical_lifecycle
            .set_keyboard_protocol(keyboard_protocol);
        self.physical_profile = profile;
    }

    pub fn enable_output_scheduler(&mut self, config: OutputSchedulerConfig) {
        let keyboard_protocol =
            PhysicalKeyboardProtocol::for_kitty_support(self.physical_profile.kitty_keyboard);
        self.scene_renderer.set_capabilities(RenderCapabilities {
            synchronized_output: false,
            hyperlinks: self.physical_profile.hyperlinks,
            kitty_graphics: self.physical_profile.kitty_graphics,
            kitty_keyboard_flags_floor: keyboard_protocol.kitty_flags_floor(),
            inline_terminal_effects: false,
        });
        self.output_scheduler = Some(OutputScheduler::new(
            config,
            self.physical_profile.synchronized_output,
        ));
        self.pending_synchronization_timeout_stabilization = false;
        self.compositor_transition_bypass_owner = None;
        self.compositor_transition_retry = None;
        self.compositor_transition_retry_attempt = None;
        self.view_stack.enable_presentation_tracking();
        self.presented_accessibility_view = Some(self.view_stack.logical_active_view_id());
    }

    fn presented_accessibility_model_mut(&mut self) -> &mut View {
        if let Some(view_id) = self.presented_accessibility_view
            && self.view_stack.contains_view_id(view_id)
        {
            return self
                .view_stack
                .model_by_id_mut(view_id)
                .expect("a checked presented accessibility view must remain addressable");
        }
        self.view_stack.active_mut().model()
    }

    fn active_presented_update_status(&mut self) -> PresentedUpdateStatus {
        if self.output_scheduler.is_none() || self.view_stack.has_overlay() {
            return PresentedUpdateStatus::default();
        }
        let logical_view = self.view_stack.logical_active_view_id();
        if self.presented_accessibility_view != Some(logical_view) {
            return PresentedUpdateStatus::default();
        }
        let Some(view) = self.view_stack.model_by_id_mut(logical_view) else {
            return PresentedUpdateStatus::default();
        };
        if !view.accessibility_has_unfinalized_presentation() {
            return PresentedUpdateStatus::default();
        }
        let update = view.accessibility_update_summary();
        let parser_continuation = update.parser_continuation;
        let adaptive_quiet_trainable = adaptive_quiet_is_trainable(update);
        PresentedUpdateStatus {
            context: Some(AccessibilityContext {
                view_id: logical_view,
                screen: view.screen().screen,
            }),
            finalization_pending: true,
            application_transaction_open: view.screen().modes.synchronized_output,
            synchronized_output_closed: view
                .accessibility_presentation_synchronized_output_closed(),
            completes_linear_output_record: view.accessibility_completes_linear_output_record(),
            parser_continuation,
            adaptive_quiet_trainable,
        }
    }

    /// A live DEC 2026 mode blocks accessibility only while the compositor is
    /// still honoring that transaction. Once the shared watchdog abandons the
    /// epoch, review and speech must not be frozen by the stale parser mode.
    fn application_transaction_blocks_stabilization(&self, transaction_open: bool) -> bool {
        transaction_open
            && self
                .output_scheduler
                .as_ref()
                .is_none_or(|scheduler| !scheduler.application_synchronization_is_ignored())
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
        let profile = self.stabilization_profiles.entry(context).or_default();
        profile.observe_output(now_ms, self.last_stdin_update, adaptive_quiet_trainable);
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
        let mut retained = self
            .output_scheduler
            .as_ref()
            .map_or_else(Vec::new, OutputScheduler::retained_accessibility_view_ids);
        if let Some(presented) = self.presented_accessibility_view {
            retained.push(presented);
        }
        retained.sort_unstable();
        retained.dedup();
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
        self.physical_lifecycle = PhysicalTerminalLifecycle::new(focus_was_enabled);
        self.physical_lifecycle
            .set_keyboard_protocol(PhysicalKeyboardProtocol::for_kitty_support(
                self.physical_profile.kitty_keyboard,
            ));
    }

    pub fn activate_physical_terminal(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let transaction = self.physical_lifecycle.activate();
        self.apply_lifecycle_transaction(term_out, transaction, true)
    }

    pub fn suspend_physical_terminal(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let transaction = self.physical_lifecycle.suspend();
        self.apply_lifecycle_transaction(term_out, transaction, false)
    }

    pub fn resume_physical_terminal(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let transaction = self.physical_lifecycle.resume();
        self.apply_lifecycle_transaction(term_out, transaction, true)
    }

    pub fn shutdown_physical_terminal(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let transaction = self.physical_lifecycle.shutdown();
        self.apply_lifecycle_transaction(term_out, transaction, false)
    }

    pub fn begin_physical_terminal_shutdown_fence(
        &mut self,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let transaction = self.physical_lifecycle.begin_shutdown_fence();
        self.apply_lifecycle_transaction(term_out, transaction, false)
    }

    pub fn finish_physical_terminal_shutdown_fence(
        &mut self,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let transaction = self.physical_lifecycle.finish_shutdown_fence();
        self.apply_lifecycle_transaction(term_out, transaction, false)
    }

    pub fn outstanding_startup_primary_device_attributes_replies(&self) -> usize {
        self.startup_probe_broker.as_ref().map_or(0, |broker| {
            broker.outstanding_primary_device_attributes_replies()
        })
    }

    fn apply_lifecycle_transaction(
        &mut self,
        term_out: &mut dyn Write,
        transaction: crate::presentation::LifecycleTransaction,
        reconstruct: bool,
    ) -> Result<()> {
        if matches!(transaction.damage, SceneDamage::Full) {
            self.scene_renderer.invalidate();
        }
        if !reconstruct
            && !transaction.bytes.is_empty()
            && let Some(scheduler) = &mut self.output_scheduler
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
        let Some(scheduler) = &mut self.output_scheduler else {
            return Ok(DrainReport::default());
        };
        let report = match scheduler.drain_ready(self.clock.now_ms(), force, term_out) {
            Ok(report) => report,
            Err(error) => {
                self.scene_renderer.invalidate();
                return Err(error).context("drain scheduled terminal output");
            }
        };
        if report.synchronization_timed_out {
            self.pending_synchronization_timeout_stabilization = true;
        }
        let preserve_flushed_effects = !self.scene_renderer.capabilities().inline_terminal_effects;
        for completed in &report.completed_renders {
            let mut predicted = completed.predicted.clone();
            if preserve_flushed_effects {
                predicted.preserve_terminal_effects_from(&self.presented_scene);
            }
            self.scene_renderer.confirm(&predicted);
            self.presented_scene = predicted;
            self.view_stack
                .apply_presented_bundle(&completed.accessibility);
            self.confirm_presented_tmux_pane(completed.accessibility.active_tmux_pane);
            if let Some(active_view) = completed.accessibility.active_view {
                self.presented_accessibility_view = Some(active_view);
            }
            if let Some(location) = &completed.accessibility.active_location {
                self.presented_accessibility_location.clone_from(location);
            }
            self.log_latency_stage("presentation-flushed", || {
                let revision = completed
                    .accessibility
                    .frames
                    .iter()
                    .find(|frame| Some(frame.view_id) == completed.accessibility.active_view)
                    .map_or(0, |frame| frame.revision.0);
                format!(
                    "active_view={:?} revision={revision}",
                    completed.accessibility.active_view
                )
            });
        }
        self.presented_bell_count = self
            .presented_bell_count
            .saturating_add(u64::try_from(report.completed_bells).unwrap_or(u64::MAX));
        for (index, completed) in report.completed_effects.iter().enumerate() {
            // Scheduled renders disable inline OSC 2/7 emissions, so every
            // completed effect reflects physical write order and must update
            // both presentation shadows together.
            self.presented_scene.apply_terminal_effect(&completed.event);
            self.scene_renderer.apply_terminal_effect(&completed.event);
            if index >= report.effects_before_last_render
                && let PresentedLocation::Terminal { view_id, title, .. } =
                    &mut self.presented_accessibility_location
                && completed.originating_view == Some(*view_id)
                && let crate::terminal::TerminalEvent::TitleChanged(updated) = &completed.event
            {
                title.clone_from(updated);
            }
            if matches!(completed.event, crate::terminal::TerminalEvent::Bell) {
                self.presented_bell_count = self.presented_bell_count.saturating_add(1);
            }
        }
        let application_synchronization_ignored = self
            .output_scheduler
            .as_ref()
            .is_some_and(OutputScheduler::application_synchronization_is_ignored);
        if !application_synchronization_ignored {
            self.pending_synchronization_timeout_stabilization = false;
        } else if self.pending_synchronization_timeout_stabilization
            && !report.completed_renders.is_empty()
            && !self.view_stack.has_overlay()
        {
            // The watchdog releases pixels and accessibility together. Begin
            // the ordinary quiet/hard fallback at that receipt rather than at
            // the much older hidden PTY output, which would otherwise speak a
            // partial frame immediately upon fail-open.
            let update = self.active_presented_update_status();
            if let Some(context) = update.context.filter(|_| update.finalization_pending) {
                self.rebase_stabilization_burst_deadline(context, self.clock.now_ms());
                self.pending_synchronization_timeout_stabilization = false;
                self.log_latency_stage("synchronization-timeout-presented", || {
                    format!("view_id={}", context.view_id.0)
                });
            }
        }
        if let Some(completed_generation) = report.application_synchronization_bypass_completed
            && self
                .compositor_transition_bypass_owner
                .is_some_and(|(generation, _)| generation == completed_generation)
        {
            let (_, transition) = self
                .compositor_transition_bypass_owner
                .take()
                .expect("a matched compositor bypass owner exists");
            self.view_stack.complete_compositor_transition(transition);
        }
        if self.compositor_transition_retry.is_some()
            && self.compositor_transition_retry != self.view_stack.compositor_transition()
        {
            self.compositor_transition_retry = None;
        }
        let compositor_transition_retry_ready = self.compositor_transition_retry.is_some()
            && self
                .output_scheduler
                .as_ref()
                .is_none_or(|scheduler| !scheduler.has_render_work());
        let timed_out_application_needs_render = report.synchronization_timed_out
            && !self.view_stack.has_overlay()
            && self
                .output_scheduler
                .as_ref()
                .is_none_or(|scheduler| !scheduler.has_render_work());
        if compositor_transition_retry_ready || timed_out_application_needs_render {
            // A compositor bypass may have replaced the held working render
            // with an overlay or committed underlay. Once the application's
            // synchronization epoch times out, publish a fresh live scene so
            // the timeout still has its documented fail-open behavior.
            // A capacity-rejected transition takes the same authoritative
            // path once the older retained bytes have drained. Consume the
            // retry before enqueueing so an individually oversized scene
            // cannot spin forever.
            self.compositor_transition_retry_attempt = self.compositor_transition_retry.take();
            self.scene_renderer.invalidate();
            let render_result = self.render_active_view(term_out);
            self.compositor_transition_retry_attempt = None;
            render_result?;
        }
        self.prune_retired_accessibility_views();
        Ok(report)
    }

    /// Reports an application atomic draw which deliberately has no physical
    /// compositor boundary yet.
    pub fn application_synchronization_holds_output(&self) -> bool {
        self.output_scheduler
            .as_ref()
            .is_some_and(OutputScheduler::application_synchronization_holds_output)
    }

    fn next_wake_deadline_ms(&mut self, now_ms: u128) -> Option<u128> {
        let presented_transition_ready = (self.pending_view_announcement
            || self.pending_tmux_location_announcement.is_some())
            && self.accessibility_announcement_ready();
        let pending_read_ready = self.pending_active_view_read.is_some()
            && self.pending_active_view_read == self.presented_accessibility_view
            && self.logical_accessibility_view_is_presented();
        let color_wait_pending = self
            .startup_probe_broker
            .as_ref()
            .is_some_and(|broker| broker.color_wait_pending(now_ms));
        let pending_tmux_command_ready = if color_wait_pending {
            self.pending_tmux_commands
                .iter()
                .take_while(|command| {
                    !matches!(command.kind, PendingTmuxCommandKind::ColorReport(_))
                })
                .next()
                .is_some()
        } else {
            !self.pending_tmux_commands.is_empty()
        };
        if presented_transition_ready
            || pending_read_ready
            || pending_tmux_command_ready
            || !self.pending_tmux_background_output.is_empty()
            || self.view_stack.active_mut().wants_tick()
            || !self.pending_direct_gateway_input.is_empty()
        {
            return Some(0);
        }

        let output_deadline = self
            .output_scheduler
            .as_ref()
            .and_then(OutputScheduler::next_deadline_ms);
        let gateway_deadline = self
            .tmux_termination_deadline_ms
            .into_iter()
            .chain(
                self.nested_tmux_gateways
                    .values()
                    .filter_map(|gateway| gateway.termination_deadline_ms),
            )
            .min();
        let pane_resync_deadline = self
            .tmux_connections
            .values()
            .flat_map(|connection| connection.pane_flow.values())
            .filter(|flow| !flow.resync_requested)
            .filter_map(|flow| flow.resync_after_ms)
            .min();
        let pending_input_deadline = self
            .pending_input_last_at
            .map(|last_at| last_at.saturating_add(self.pending_input_timeout_ms));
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
        output_deadline
            .into_iter()
            .chain(gateway_deadline)
            .chain(pane_resync_deadline)
            .chain(pending_input_deadline)
            .chain(lua_automation_deadline)
            .chain(self.url_opener.next_poll_ms())
            .chain(accessibility_deadline)
            .chain(
                self.pending_force_abandon
                    .as_ref()
                    .map(|pending| pending.deadline_ms),
            )
            .chain(
                self.pending_graceful_teardown
                    .as_ref()
                    .and_then(|pending| pending.awaiting_deadline_ms),
            )
            .chain(
                self.startup_probe_broker
                    .as_ref()
                    .and_then(StartupProbeBroker::next_deadline_ms),
            )
            .chain(
                self.startup_probe_broker
                    .as_ref()
                    .and_then(StartupProbeBroker::color_wait_deadline_ms)
                    .filter(|deadline| *deadline > now_ms),
            )
            .chain(
                self.deferred_kitty_releases
                    .iter()
                    .map(|release| release.release_at_ms)
                    .min(),
            )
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
        if let Some(scheduler) = &mut self.output_scheduler {
            scheduler.notify_writable();
        }
    }

    pub fn physical_profile(&self) -> &PhysicalTerminalProfile {
        &self.physical_profile
    }

    pub fn presented_scene(&self) -> &PresentedScene {
        &self.presented_scene
    }

    pub fn take_popup_response(&mut self) -> Option<views::PopupResponse> {
        self.popup_responses.pop_front()
    }

    pub fn start_capability_probes(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let mut broker = StartupProbeBroker::new(
            self.physical_profile.clone(),
            ProbePolicy::safe(),
            self.clock.now_ms(),
        );
        let queries = broker.startup_queries();
        self.emit_physical_bytes(
            term_out,
            ScheduledOutputClass::Control,
            &queries,
            "write physical terminal capability probes",
        )?;
        self.startup_probe_broker = Some(broker);
        Ok(())
    }

    pub(super) fn emit_physical_bytes(
        &mut self,
        term_out: &mut dyn Write,
        class: ScheduledOutputClass,
        bytes: &[u8],
        context: &'static str,
    ) -> Result<()> {
        if let Some(scheduler) = &mut self.output_scheduler {
            scheduler.enqueue_bytes(class, bytes.to_vec(), self.clock.now_ms());
            return Ok(());
        }
        term_out.write_all(bytes).with_context(|| context)?;
        term_out.flush().with_context(|| context)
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
        if let Some(scheduler) = &mut self.output_scheduler {
            scheduler.enqueue_bell(count, self.clock.now_ms());
            return Ok(());
        }
        let bells = vec![b'\x07'; count];
        term_out.write_all(&bells).context("write bell")?;
        term_out.flush().context("flush bell")?;
        self.presented_bell_count = self
            .presented_bell_count
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        Ok(())
    }

    fn refresh_probed_profile(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let Some(profile) = self
            .startup_probe_broker
            .as_ref()
            .map(|broker| broker.profile().clone())
        else {
            return Ok(());
        };
        let keyboard_protocol_changed =
            profile.kitty_keyboard != self.physical_profile.kitty_keyboard;
        self.set_physical_profile(profile);
        if keyboard_protocol_changed {
            let transaction = self.physical_lifecycle.reconfigure_keyboard_protocol();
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
        self.tmux_connections.len()
    }

    #[must_use]
    pub fn active_tmux_connection(&self) -> Option<u64> {
        self.active_tmux_connection
    }

    pub fn show_tmux_gateway(
        &mut self,
        connection_id: u64,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        if !self.tmux_connections.contains_key(&connection_id) {
            return Ok(false);
        }
        if let Some(GatewayOrigin::Pane {
            parent_connection_id,
            ..
        }) = self.tmux_hierarchy.origin(connection_id)
        {
            if !self
                .view_stack
                .activate_tmux_connection(parent_connection_id)
            {
                return Ok(false);
            }
            self.active_tmux_connection = Some(parent_connection_id);
            self.cancel_stabilization_bursts();
            if let Some(connection) = self.tmux_connections.get_mut(&connection_id) {
                connection.prefix_state = None;
            }
            self.pending_confirmation = None;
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
        self.active_tmux_connection = Some(connection_id);
        self.cancel_stabilization_bursts();
        if let Some(connection) = self.tmux_connections.get_mut(&connection_id) {
            connection.prefix_state = None;
        }
        self.pending_confirmation = None;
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
        self.pending_confirmation = None;
        self.active_tmux_connection = Some(connection_id);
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
        self.tmux_connections
            .get(&connection_id)
            .map(|connection| connection.topology.debug_dump())
    }

    #[must_use]
    pub fn debug_tmux_gateway_origin(&self, connection_id: u64) -> Option<GatewayOrigin> {
        self.tmux_hierarchy.origin(connection_id)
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
        self.nested_tmux_gateways.len()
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
            let view = if self.output_scheduler.is_some() {
                self.presented_accessibility_model_mut()
            } else {
                self.view_stack.active_mut().model()
            };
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
        if let Some(connection_id) = self.active_tmux_connection
            && self.view_stack.tmux_connection_mut(connection_id).is_some()
        {
            self.queue_tmux_resize(connection_id, geometry);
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
        App, Clock, DeferredKittyRelease, ExpectedTmuxReply, ForwardedInputTarget,
        GracefulTeardownMode, PendingDirectGatewayInput, PendingForceAbandon,
        PendingGracefulTeardown, PendingTmuxCommand, PendingTmuxCommandKind,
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
        app.pending_input_last_at = Some(100);
        app.pending_input_timeout_ms = 30;
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(30)));
        now_ms.set(129);
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(1)));
        now_ms.set(130);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        now_ms.set(135);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.pending_input_last_at = None;
        assert_wake_agreement(&mut app, &reads, None);

        // Immediate tmux background output overrides future deadlines and stays at ZERO.
        app.pending_force_abandon = Some(PendingForceAbandon {
            connection_id: 1,
            deadline_ms: 200,
        });
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(65)));
        app.pending_tmux_background_output
            .enqueue((1, PaneId(1)), b"bg");
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.pending_tmux_background_output.drain_next(1024);
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(65)));
        now_ms.set(200);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.pending_force_abandon = None;
        assert_wake_agreement(&mut app, &reads, None);

        // Pending direct gateway input wakes immediately even when idle otherwise.
        app.pending_direct_gateway_input
            .push_back(PendingDirectGatewayInput {
                connection_id: 1,
                bytes: b"x".to_vec(),
            });
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.pending_direct_gateway_input.clear();

        // Pending view announcement and deferred Kitty release agree across boundary.
        app.pending_view_announcement = true;
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.pending_view_announcement = false;
        app.deferred_kitty_releases.push_back(DeferredKittyRelease {
            target: ForwardedInputTarget::RootPty,
            kitty_keyboard_flags: 1,
            bytes: b"\x1b[97;1:3u".to_vec(),
            release_at_ms: 250,
        });
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(50)));
        now_ms.set(250);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.deferred_kitty_releases.clear();

        // Graceful teardown and tmux termination deadlines agree.
        app.pending_graceful_teardown = Some(PendingGracefulTeardown {
            remaining: Default::default(),
            awaiting: Some(1),
            awaiting_deadline_ms: Some(300),
            mode: GracefulTeardownMode::Interactive,
        });
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(50)));
        now_ms.set(300);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.pending_graceful_teardown = None;

        app.tmux_termination_deadline_ms = Some(340);
        assert_wake_agreement(&mut app, &reads, Some(Duration::from_millis(40)));
        now_ms.set(340);
        assert_wake_agreement(&mut app, &reads, Some(Duration::ZERO));
        app.tmux_termination_deadline_ms = None;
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
        app.presented_accessibility_view = Some(view_id);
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
            app.physical_profile.clone(),
            ProbePolicy::safe(),
            now_ms.get(),
        );
        let _ = broker.startup_queries();
        let color_deadline = broker
            .color_wait_deadline_ms()
            .expect("color wait deadline armed");
        app.startup_probe_broker = Some(broker);
        app.pending_tmux_commands.push_back(PendingTmuxCommand {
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
            app.physical_profile.clone(),
            ProbePolicy::safe(),
            broker_now,
        );
        let _ = fresh_broker.startup_queries();
        app.startup_probe_broker = Some(fresh_broker);
        app.pending_tmux_commands.clear();
        app.pending_tmux_commands.push_back(PendingTmuxCommand {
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
