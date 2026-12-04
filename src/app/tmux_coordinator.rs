use super::*;
use crate::app::tmux_pending::TmuxPaneDestination;
use crate::tmux_model::{PaneId, SessionId, TmuxLocation, TmuxPaneIdentity, WindowId};

#[derive(Default)]
pub(super) struct TmuxGatewayOutputCoalescer {
    pending_ordinary_output: Option<crate::tmux_gateway::GatewayEvent>,
}

impl TmuxGatewayOutputCoalescer {
    /// Combines adjacent same-pane records which the gateway parser produced
    /// from one transport read. The tail is always flushed before
    /// `handle_pty` returns, so terminal mutation and replies never cross a
    /// read boundary.
    pub(super) fn route_gateway_event(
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

    pub(super) fn finish(&mut self) -> Option<crate::tmux_gateway::GatewayEvent> {
        self.pending_ordinary_output.take()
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

#[derive(Clone, Copy)]
pub(super) struct TmuxGatewayHop {
    pub(super) parent_connection_id: u64,
    pub(super) window_id: WindowId,
    pub(super) pane_id: PaneId,
}

pub(super) struct NestedTmuxGatewayState {
    pub(super) router: TmuxGatewayRouter,
    pub(super) active_local_connection_id: Option<u64>,
    pub(super) active_global_connection_id: Option<u64>,
    pub(super) termination_deadline_ms: Option<u128>,
}

impl NestedTmuxGatewayState {
    pub(super) fn new() -> Self {
        Self {
            router: TmuxGatewayRouter::new(),
            active_local_connection_id: None,
            active_global_connection_id: None,
            termination_deadline_ms: None,
        }
    }
}

pub(super) struct TmuxConnectionState {
    pub(super) id: u64,
    pub(super) topology: Arc<TmuxTopology>,
    pub(super) initial_command_seen: bool,
    pub(super) inventory_replies_remaining: usize,
    pending_inventory: Vec<Vec<u8>>,
    pending_inventory_bytes: usize,
    pending_inventory_lines: usize,
    inventory_failed: bool,
    inventory_failure_detail: Option<String>,
    /// A topology notification arrived while this inventory generation was in
    /// flight. Its multi-command snapshot may straddle that change and must be
    /// drained for reply correlation but never published.
    pub(super) inventory_invalidated: bool,
    pub(super) inventory_phase: TmuxInventoryPhase,
    pub(super) expected_replies: VecDeque<ExpectedTmuxReply>,
    pub(super) has_inventory: bool,
    inventory_retry_count: u8,
    pub(super) command_history: Vec<String>,
    pub(super) prefix_state: Option<TmuxPrefixState>,
    pub(super) key_table_override: Option<String>,
    pub(super) pane_flow: BTreeMap<PaneId, TmuxPaneFlowState>,
    pub(super) pending_pane_captures: BTreeMap<PaneId, PendingTmuxPaneCapture>,
    bootstrap_geometry_retries: BTreeSet<PaneId>,
    flow_control_policy_accepted: Option<bool>,
    flow_control_verified: Option<bool>,
    flow_control_warning_announced: bool,
    pub(super) capture_line_flags_supported: Option<bool>,
    pub(super) capture_mode_unavailable: bool,
    pub(super) last_announced_location: Option<TmuxLocation>,
    pub(super) preferred_location: Option<TmuxLocation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TmuxCarrierLease {
    pub(super) parent_connection_id: u64,
    pub(super) session_id: SessionId,
    pub(super) window_id: WindowId,
    pub(super) index: u32,
    pub(super) verified: bool,
}

pub(super) struct PendingTmuxSessionSwitch {
    pub(super) destination_session_id: SessionId,
    pub(super) following_commands: Vec<String>,
    pub(super) pane_visit: Option<TmuxPaneVisit>,
    pub(super) rejected_indices: BTreeSet<u32>,
    pub(super) stage: TmuxSessionSwitchStage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TmuxSessionSwitchStage {
    Planning,
    Creating {
        window_id: WindowId,
        index: u32,
    },
    Verifying {
        window_id: WindowId,
        index: u32,
    },
    Switching {
        source_session_id: Option<SessionId>,
        command_succeeded: bool,
        notification_observed: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TmuxSessionChange {
    NotApplicable,
    Target(SessionId),
    Detach,
    Unsafe,
}

pub(super) struct PendingTmuxPaneCapture {
    pub(super) metadata: crate::tmux_model::PaneCaptureMetadata,
    pub(super) output: Option<Vec<Vec<u8>>>,
    pub(super) pending_escape: Vec<u8>,
    pub(super) line_flags: bool,
    pub(super) parser_continuation_available: bool,
    pub(super) failed: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum BootstrapCaptureStage {
    TerminalState,
    PendingEscape,
    ScreenSelector,
    Screen,
}

#[derive(Clone)]
pub(super) struct PendingTmuxBootstrap {
    pub(super) pane_id: PaneId,
    pub(super) line_flags: bool,
    pub(super) stage: BootstrapCaptureStage,
    pub(super) selects_mode: bool,
    pub(super) geometry_retried: bool,
    pub(super) recovered: crate::tmux_panes::BootstrapTerminalState,
}

pub(super) struct TmuxBootstrapRequest {
    pub(super) pane_id: PaneId,
    pub(super) line_flags: bool,
    pub(super) sample_terminal_state: bool,
    pub(super) geometry_retried: bool,
}

pub(super) enum TmuxPaneResyncResult {
    Success(
        crate::tmux_model::PaneCaptureMetadata,
        Vec<Vec<u8>>,
        Vec<u8>,
        bool,
        bool,
    ),
    Raced(PaneId),
    Failure(PaneId),
}

pub(super) enum TmuxCarrierReply {
    Create(SessionId, WindowId, u32, bool),
    Verify(SessionId, WindowId, u32, bool, Vec<Vec<u8>>),
    Unlink(SessionId, WindowId, u32, bool),
    SessionSwitch(SessionId, bool),
    Move(SessionId, WindowId, u32, u32, bool),
    MoveVerify(SessionId, WindowId, u32, u32, bool, Vec<Vec<u8>>),
}

pub(super) struct TmuxTreeReply {
    pub(super) view_id: ViewId,
    pub(super) kind: views::TmuxTreeQuery,
    pub(super) status: crate::tmux_control::CommandStatus,
    pub(super) output: Vec<Vec<u8>>,
}

/// Deferred effects of one connection transition, applied in App's fixed order.
/// Independent topology data can accompany a reply; see the co-occurrence audit.
#[derive(Default)]
pub(super) struct TmuxControlStep {
    pub(super) pane_resync_result: Option<TmuxPaneResyncResult>,
    pub(super) carrier_reply: Option<TmuxCarrierReply>,
    pub(super) tree_reply: Option<TmuxTreeReply>,
    pub(super) pane_visit_reply: Option<(TmuxPaneVisit, bool)>,
    pub(super) request_resync: bool,
    pub(super) sync_topology: bool,
    pub(super) render_topology: bool,
    pub(super) bootstrap_reply: Option<(
        PendingTmuxBootstrap,
        crate::tmux_control::CommandStatus,
        Vec<Vec<u8>>,
    )>,
    pub(super) bootstrap_retries: Vec<TmuxBootstrapRequest>,
    pub(super) bootstrap_status_sampled: Option<PaneId>,
    pub(super) pane_resync_probe: Option<crate::tmux_model::PaneCaptureMetadata>,
    pub(super) pane_resync_request: Option<PaneId>,
    pub(super) pane_resume_request: Option<PaneId>,
    pub(super) pane_output: Option<(PaneId, Vec<u8>)>,
    pub(super) user_command_result: Option<(
        crate::tmux_control::CommandStatus,
        String,
        Vec<Vec<u8>>,
        bool,
    )>,
    pub(super) notification_popup: Option<(bool, String)>,
    pub(super) inventory_terminal_failure: Option<(bool, String)>,
    pub(super) lost_gateway_carrier: Option<PaneId>,
    pub(super) inventory_applied: bool,
    pub(super) location_changed: bool,
    pub(super) attached_session_changed: bool,
    pub(super) destroyed_gateway_panes: Vec<PaneId>,
    pub(super) destroyed_gateway_windows: Vec<WindowId>,
    pub(super) native_copy_mode_panes: Vec<PaneId>,
    pub(super) open_review_for_native_copy_mode: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TmuxInventoryPhase {
    Idle,
    Queued,
    InFlight,
}

#[derive(Clone)]
pub(super) enum ExpectedTmuxReply {
    PaneVisit(TmuxPaneVisit),
    Inventory,
    FlowControlPolicy,
    FlowControlVerification,
    Bootstrap(PendingTmuxBootstrap),
    PaneResyncProbe(PaneId),
    PaneResyncCapture(PaneId),
    PaneResyncPendingEscape(PaneId),
    PaneResyncVerify(PaneId),
    PaneResyncContinue(PaneId),
    PanePause(PaneId),
    PaneContinue(PaneId),
    CarrierLeaseCreate {
        session_id: SessionId,
        window_id: WindowId,
        index: u32,
    },
    CarrierLeaseVerify {
        session_id: SessionId,
        window_id: WindowId,
        index: u32,
    },
    CarrierLeaseUnlink {
        session_id: SessionId,
        window_id: WindowId,
        index: u32,
    },
    CarrierLeaseMove {
        session_id: SessionId,
        window_id: WindowId,
        old_index: u32,
        new_index: u32,
    },
    CarrierLeaseMoveVerify {
        session_id: SessionId,
        window_id: WindowId,
        old_index: u32,
        new_index: u32,
    },
    CarrierSessionSwitch {
        session_id: SessionId,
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
pub(super) struct PendingTmuxCommand {
    pub(super) connection_id: u64,
    pub(super) bytes: Vec<u8>,
    pub(super) expected_replies: Vec<ExpectedTmuxReply>,
    pub(super) kind: PendingTmuxCommandKind,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum PendingTmuxCommandKind {
    Ordinary,
    Resize,
    Input(PaneId),
    ColorReport(PaneId),
}

pub(super) struct TmuxPrefixState {
    pub(super) phase: TmuxPrefixPhase,
}

#[derive(Clone, Eq, PartialEq)]
pub(super) enum TmuxPrefixPhase {
    Awaiting { table: String },
    Repeating { table: String, expires_at_ms: u128 },
}

pub(super) enum PendingConfirmation {
    Command(PendingTmuxConfirmation),
    Gateway(PendingGatewayConfirmation),
}

impl PendingConfirmation {
    pub(super) fn connection_id(&self) -> u64 {
        match self {
            Self::Command(confirmation) => confirmation.connection_id,
            Self::Gateway(confirmation) => confirmation.connection_id,
        }
    }
}

pub(super) struct PendingTmuxConfirmation {
    pub(super) connection_id: u64,
    pub(super) command: String,
    pub(super) target: TmuxConfirmationTarget,
}

pub(super) struct PendingGatewayConfirmation {
    pub(super) connection_id: u64,
    pub(super) action: crate::tmux_lifecycle::GatewayControlAction,
}

pub(super) struct PendingDirectGatewayInput {
    pub(super) connection_id: u64,
    pub(super) bytes: Vec<u8>,
}

pub(super) struct PendingGracefulTeardown {
    pub(super) remaining: VecDeque<u64>,
    pub(super) awaiting: Option<u64>,
    pub(super) awaiting_deadline_ms: Option<u128>,
    pub(super) mode: GracefulTeardownMode,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum GracefulTeardownMode {
    Interactive,
    Shutdown,
}

pub(super) struct PendingForceAbandon {
    pub(super) connection_id: u64,
    pub(super) deadline_ms: u128,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum TmuxConfirmationTarget {
    Pane(PaneId),
    Window(WindowId),
}

/// Coordinates all tmux control-mode connections, gateways, command routing,
/// carrier leases, flow recovery, and bell state on behalf of `App`.
pub(super) struct TmuxCoordinator {
    pub(super) gateway: TmuxGatewayRouter,
    pub(super) termination_deadline_ms: Option<u128>,
    pub(super) nested_gateways: BTreeMap<(u64, u64), NestedTmuxGatewayState>,
    pub(super) hierarchy: ConnectionHierarchy,
    pub(super) connections: BTreeMap<u64, TmuxConnectionState>,
    pub(super) pending_commands: VecDeque<PendingTmuxCommand>,
    pub(super) waiting_bootstraps: VecDeque<PendingTmuxCommand>,
    pub(super) carrier_leases: BTreeMap<(u64, SessionId, WindowId), TmuxCarrierLease>,
    pub(super) pending_session_switches: BTreeMap<u64, PendingTmuxSessionSwitch>,
    pub(super) pending_pane_visit: Option<PendingTmuxPaneVisit>,
    pub(super) pane_visit_serial: u64,
    pub(super) last_presented_pane: Option<TmuxPaneIdentity>,
    pub(super) rejected_carrier_indices: BTreeMap<(u64, SessionId, WindowId), BTreeSet<u32>>,
    pub(super) active_connection: Option<u64>,
    pub(super) pending_confirmation: Option<PendingConfirmation>,
    pub(super) pending_direct_gateway_input: VecDeque<PendingDirectGatewayInput>,
    pub(super) pending_graceful_teardown: Option<PendingGracefulTeardown>,
    pub(super) pending_force_abandon: Option<PendingForceAbandon>,
    pub(super) last_bell_source: Option<TmuxBellSource>,
    pub(super) recent_bells: BTreeMap<(u64, PaneId), u128>,
    pub(super) background_bell_windows: BTreeSet<(u64, WindowId)>,
    pub(super) pending_background_output: DeferredTmuxOutput,
    pub(super) hidden_output_bytes_this_turn: usize,
}

impl Default for TmuxCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl TmuxCoordinator {
    pub(super) fn new() -> Self {
        Self {
            gateway: TmuxGatewayRouter::new(),
            termination_deadline_ms: None,
            nested_gateways: BTreeMap::new(),
            hierarchy: ConnectionHierarchy::new(),
            connections: BTreeMap::new(),
            pending_commands: VecDeque::new(),
            waiting_bootstraps: VecDeque::new(),
            carrier_leases: BTreeMap::new(),
            pending_session_switches: BTreeMap::new(),
            pending_pane_visit: None,
            pane_visit_serial: 0,
            last_presented_pane: None,
            rejected_carrier_indices: BTreeMap::new(),
            active_connection: None,
            pending_confirmation: None,
            pending_direct_gateway_input: VecDeque::new(),
            pending_graceful_teardown: None,
            pending_force_abandon: None,
            last_bell_source: None,
            recent_bells: BTreeMap::new(),
            background_bell_windows: BTreeSet::new(),
            pending_background_output: DeferredTmuxOutput::default(),
            hidden_output_bytes_this_turn: 0,
        }
    }

    pub(super) fn has_immediate_work(&self, color_wait_pending: bool) -> bool {
        let pending_command_ready = if color_wait_pending {
            self.pending_commands
                .iter()
                .take_while(|command| {
                    !matches!(command.kind, PendingTmuxCommandKind::ColorReport(_))
                })
                .next()
                .is_some()
        } else {
            !self.pending_commands.is_empty()
        };
        pending_command_ready
            || !self.pending_background_output.is_empty()
            || !self.pending_direct_gateway_input.is_empty()
    }

    /// Aggregates the earliest pending tmux timer deadline across root/nested
    /// gateway terminators, pane recapture retries, force-abandon grace, and
    /// graceful teardown timeouts.
    pub(super) fn next_deadline_ms(&self) -> Option<u128> {
        let gateway_deadline = self
            .termination_deadline_ms
            .into_iter()
            .chain(
                self.nested_gateways
                    .values()
                    .filter_map(|gateway| gateway.termination_deadline_ms),
            )
            .min();
        let pane_resync_deadline = self
            .connections
            .values()
            .flat_map(|connection| connection.pane_flow.values())
            .filter(|flow| !flow.resync_requested)
            .filter_map(|flow| flow.resync_after_ms)
            .min();
        gateway_deadline
            .into_iter()
            .chain(pane_resync_deadline)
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
            .min()
    }

    pub(super) fn next_available_connection_id(&self) -> Result<u64> {
        let mut candidate = 1_u64;
        while self.connections.contains_key(&candidate) {
            candidate = candidate
                .checked_add(1)
                .context("tmux connection id space is exhausted")?;
        }
        Ok(candidate)
    }

    pub(super) fn pending_command_bytes(&self) -> usize {
        self.pending_commands
            .iter()
            .chain(&self.waiting_bootstraps)
            .map(|command| command.bytes.len())
            .sum()
    }

    pub(super) fn insert_new_connection(&mut self, connection_id: u64) {
        self.connections
            .insert(connection_id, TmuxConnectionState::new(connection_id));
    }

    pub(super) fn sync_root_termination_deadline(&mut self, now_ms: impl FnOnce() -> u128) {
        if self.gateway.lifecycle_state()
            == crate::tmux_gateway::GatewayLifecycleState::AwaitingTerminator
        {
            self.termination_deadline_ms
                .get_or_insert_with(|| now_ms().saturating_add(TMUX_TERMINATOR_TIMEOUT_MS));
        } else {
            self.termination_deadline_ms = None;
        }
    }

    pub(super) fn cancel_confirmation_for_connections(&mut self, connections: &[u64]) {
        if self
            .pending_confirmation
            .as_ref()
            .is_some_and(|confirmation| connections.contains(&confirmation.connection_id()))
        {
            self.pending_confirmation = None;
        }
    }

    pub(super) fn confirmation_target_exists(
        &self,
        confirmation: &PendingTmuxConfirmation,
    ) -> bool {
        let Some(topology) = self
            .connections
            .get(&confirmation.connection_id)
            .map(|connection| &connection.topology)
        else {
            return false;
        };
        match confirmation.target {
            TmuxConfirmationTarget::Pane(pane_id) => topology.pane(pane_id).is_some(),
            TmuxConfirmationTarget::Window(window_id) => topology.window(window_id).is_some(),
        }
    }

    pub(super) fn bell_source(
        &self,
        connection_id: u64,
        pane_id: PaneId,
    ) -> Option<TmuxBellSource> {
        let topology = &self.connections.get(&connection_id)?.topology;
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

    pub(super) fn bell_concise_announcement(&self, source: &TmuxBellSource) -> Option<String> {
        let topology = &self.connections.get(&source.connection_id)?.topology;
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

    pub(super) fn record_bell(
        &mut self,
        connection_id: u64,
        pane_id: PaneId,
        now_ms: u128,
    ) -> Option<(TmuxBellSource, bool)> {
        let source = self.bell_source(connection_id, pane_id)?;
        let key = (connection_id, pane_id);
        if self
            .recent_bells
            .get(&key)
            .is_some_and(|previous| now_ms.saturating_sub(*previous) < TMUX_BELL_COALESCE_MS)
        {
            return None;
        }
        let window_is_background = self
            .connections
            .get(&connection_id)
            .and_then(|connection| connection.topology.session(source.session_id))
            .is_some_and(|session| session.active_window != Some(source.window_id));
        if window_is_background
            && !self
                .background_bell_windows
                .insert((connection_id, source.window_id))
        {
            return None;
        }
        self.recent_bells.insert(key, now_ms);
        self.last_bell_source = Some(source.clone());
        Some((source, window_is_background))
    }

    pub(super) fn acknowledge_window_bell(&mut self, connection_id: u64, window_id: WindowId) {
        self.background_bell_windows
            .remove(&(connection_id, window_id));
    }

    pub(super) fn confirm_presented_pane(
        &mut self,
        view_stack: &mut views::ViewStack,
        pane: Option<TmuxPaneIdentity>,
    ) {
        let previous = std::mem::replace(&mut self.last_presented_pane, pane);
        if let Some(pane) = pane.filter(|pane| Some(*pane) != previous)
            && let Some(view) = view_stack.tmux_connection_mut(pane.connection_id)
        {
            view.acknowledge_pending(pane);
        }
    }

    pub(super) fn prune_bells_for_topology(&mut self, connection_id: u64, topology: &TmuxTopology) {
        self.recent_bells.retain(|(source_connection, pane_id), _| {
            *source_connection != connection_id || topology.pane(*pane_id).is_some()
        });
        self.background_bell_windows
            .retain(|(source_connection, window_id)| {
                *source_connection != connection_id || topology.window(*window_id).is_some()
            });
        if self.last_bell_source.as_ref().is_some_and(|source| {
            source.connection_id == connection_id && topology.pane(source.pane_id).is_none()
        }) {
            self.last_bell_source = None;
        }
    }

    pub(super) fn cleanup_nested_gateway_state(&mut self, removed_connections: &[u64]) {
        self.nested_gateways
            .retain(|(parent_connection_id, _), gateway| {
                if gateway
                    .active_global_connection_id
                    .is_some_and(|id| removed_connections.contains(&id))
                {
                    gateway.active_local_connection_id = None;
                    gateway.active_global_connection_id = None;
                }
                !removed_connections.contains(parent_connection_id)
            });
    }

    pub(super) fn reset_inactive_pane_gateway(&mut self, connection_id: u64, pane_id: PaneId) {
        let key = (connection_id, pane_id.0);
        if self
            .nested_gateways
            .get(&key)
            .is_some_and(|gateway| gateway.active_global_connection_id.is_none())
        {
            self.nested_gateways
                .insert(key, NestedTmuxGatewayState::new());
        }
    }

    pub(super) fn remove_connections_state(&mut self, removed_connections: &[u64]) {
        self.cancel_confirmation_for_connections(removed_connections);
        for id in removed_connections {
            self.connections.remove(id);
        }
        self.recent_bells
            .retain(|(connection_id, _), _| !removed_connections.contains(connection_id));
        self.background_bell_windows
            .retain(|(connection_id, _)| !removed_connections.contains(connection_id));
        if self
            .last_bell_source
            .as_ref()
            .is_some_and(|source| removed_connections.contains(&source.connection_id))
        {
            self.last_bell_source = None;
        }
        self.pending_commands
            .retain(|command| !removed_connections.contains(&command.connection_id));
        self.waiting_bootstraps
            .retain(|command| !removed_connections.contains(&command.connection_id));
        self.pending_session_switches
            .retain(|connection_id, _| !removed_connections.contains(connection_id));
        self.carrier_leases
            .retain(|(parent_connection_id, _, _), _| {
                !removed_connections.contains(parent_connection_id)
            });
        self.rejected_carrier_indices
            .retain(|(parent_connection_id, _, _), _| {
                !removed_connections.contains(parent_connection_id)
            });
        self.pending_direct_gateway_input
            .retain(|input| !removed_connections.contains(&input.connection_id));
        self.pending_background_output
            .remove_connections(removed_connections);
        self.cleanup_nested_gateway_state(removed_connections);
    }

    pub(super) fn gateway_path(&self, connection_id: u64) -> Option<Vec<TmuxGatewayHop>> {
        let mut gateway_path = Vec::new();
        let mut routed_connection_id = connection_id;
        for _ in 0..=64 {
            match self.hierarchy.origin(routed_connection_id) {
                Some(GatewayOrigin::Direct) => break,
                Some(GatewayOrigin::Pane {
                    parent_connection_id,
                    session_id: _,
                    window_id,
                    pane_id,
                }) => {
                    gateway_path.push(TmuxGatewayHop {
                        parent_connection_id,
                        window_id: WindowId(window_id),
                        pane_id: PaneId(pane_id),
                    });
                    routed_connection_id = parent_connection_id;
                }
                None => return None,
            }
        }
        gateway_path.reverse();
        Some(gateway_path)
    }

    /// Every pane which transports a live nested control connection must stay
    /// flowing, even when that connection is not selected. Pane snapshots can
    /// recover ordinary terminal output after `pause-after`; they cannot
    /// reconstruct bytes lost from a nested tmux control protocol stream.
    pub(super) fn live_gateway_carriers(&self) -> Vec<(u64, PaneId)> {
        self.connections
            .keys()
            .filter_map(|&id| match self.hierarchy.origin(id) {
                Some(GatewayOrigin::Pane {
                    parent_connection_id,
                    pane_id,
                    ..
                }) => Some((parent_connection_id, PaneId(pane_id))),
                _ => None,
            })
            .collect()
    }

    pub(super) fn is_live_gateway_carrier(
        &self,
        parent_connection_id: u64,
        pane_id: PaneId,
    ) -> bool {
        self.connections.keys().any(|&id| {
            matches!(
                self.hierarchy.origin(id),
                Some(GatewayOrigin::Pane {
                    parent_connection_id: candidate_parent,
                    pane_id: candidate_pane,
                    ..
                }) if candidate_parent == parent_connection_id && candidate_pane == pane_id.0
            )
        })
    }

    pub(super) fn live_gateway_windows(&self, parent_connection_id: u64) -> BTreeSet<WindowId> {
        self.connections
            .keys()
            .filter_map(|&id| match self.hierarchy.origin(id) {
                Some(GatewayOrigin::Pane {
                    parent_connection_id: candidate_parent,
                    window_id,
                    ..
                }) if candidate_parent == parent_connection_id => Some(WindowId(window_id)),
                _ => None,
            })
            .collect()
    }

    pub(super) fn gateway_path_is_reachable(&self, connection_id: u64) -> bool {
        self.gateway_path(connection_id).is_some_and(|path| {
            path.iter().all(|hop| {
                self.connections
                    .get(&hop.parent_connection_id)
                    .is_some_and(|parent| {
                        let topology = &parent.topology;
                        topology
                            .attached_session()
                            .and_then(|session_id| topology.session(session_id))
                            .is_some_and(|session| {
                                session.windows.values().any(|id| *id == hop.window_id)
                            })
                            && topology
                                .pane(hop.pane_id)
                                .is_some_and(|pane| pane.window_id == hop.window_id && !pane.dead)
                    })
            })
        })
    }

    pub(super) fn remember_gateway_parent_locations(&mut self, connection_id: u64) -> bool {
        let Some(gateway_path) = self.gateway_path(connection_id) else {
            return false;
        };
        for hop in &gateway_path {
            if let Some(connection) = self.connections.get_mut(&hop.parent_connection_id)
                && connection.preferred_location.is_none()
            {
                connection.preferred_location = connection.topology.attached_location();
            }
        }
        true
    }

    pub(super) fn queue_gateway_path_resumes(&mut self, connection_id: u64) -> bool {
        let Some(gateway_path) = self
            .gateway_path(connection_id)
            .filter(|_| self.gateway_path_is_reachable(connection_id))
        else {
            return false;
        };
        for hop in &gateway_path {
            let mut canceled_pause = false;
            self.pending_commands.retain(|command| {
                let is_unsent_pause = command.connection_id == hop.parent_connection_id
                    && command.expected_replies.iter().any(|reply| {
                        matches!(reply, ExpectedTmuxReply::PanePause(pane_id) if *pane_id == hop.pane_id)
                    });
                canceled_pause |= is_unsent_pause;
                !is_unsent_pause
            });
            if canceled_pause
                && let Some(flow) = self
                    .connections
                    .get_mut(&hop.parent_connection_id)
                    .and_then(|connection| connection.pane_flow.get_mut(&hop.pane_id))
            {
                flow.pause_requested = false;
            }
        }
        for hop in gateway_path {
            let parent_connection_id = hop.parent_connection_id;
            let pane_id = hop.pane_id;
            let needs_continue = self
                .connections
                .get_mut(&parent_connection_id)
                .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
                .is_some_and(|flow| {
                    let needs_continue =
                        (flow.is_paused || flow.pause_requested) && !flow.resume_requested;
                    if needs_continue {
                        flow.resume_requested = true;
                    }
                    needs_continue
                });
            if !needs_continue {
                continue;
            }
            self.pending_commands.push_back(PendingTmuxCommand {
                connection_id: parent_connection_id,
                bytes: crate::tmux_input::continue_pane_command(pane_id),
                expected_replies: vec![ExpectedTmuxReply::PaneContinue(pane_id)],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        true
    }

    pub(super) fn direct_transport_for(&self, mut connection_id: u64) -> Option<u64> {
        for _ in 0..=64 {
            match self.hierarchy.origin(connection_id)? {
                GatewayOrigin::Direct => return Some(connection_id),
                GatewayOrigin::Pane {
                    parent_connection_id,
                    ..
                } => connection_id = parent_connection_id,
            }
        }
        None
    }

    pub(super) fn connection_items(&self) -> Vec<views::TmuxConnectionItem> {
        self.connections
            .values()
            .map(|connection| views::TmuxConnectionItem {
                connection_id: connection.id,
                label: connection.topology.label().to_owned(),
                host: connection.topology.host().map(str::to_owned),
            })
            .collect()
    }

    pub(super) fn classify_session_change(
        &self,
        connection_id: u64,
        command: &str,
    ) -> TmuxSessionChange {
        if self.live_gateway_windows(connection_id).is_empty() {
            return TmuxSessionChange::NotApplicable;
        }
        let words = command
            .split_ascii_whitespace()
            .map(|word| word.trim_matches(['\'', '"']))
            .collect::<Vec<_>>();
        let Some(program) = words.first().copied() else {
            return TmuxSessionChange::NotApplicable;
        };
        if matches!(program, "detach-client" | "detach") {
            return if words.len() == 1 {
                TmuxSessionChange::Detach
            } else {
                TmuxSessionChange::Unsafe
            };
        }
        if matches!(program, "attach-session" | "attach")
            || matches!(program, "new-session" | "new") && !words.contains(&"-d")
        {
            return TmuxSessionChange::Unsafe;
        }
        if !matches!(program, "switch-client" | "switchc") {
            // tmux bindings may contain command lists. We only rewrite a
            // single, completely understood switch below; a later session
            // command in a compound list must not bypass the carrier gate.
            return if command
                .split(';')
                .skip(1)
                .filter_map(|segment| segment.split_ascii_whitespace().next())
                .map(|word| word.trim_matches(['\'', '"', '\\']))
                .any(|word| {
                    matches!(
                        word,
                        "switch-client"
                            | "switchc"
                            | "attach-session"
                            | "attach"
                            | "detach-client"
                            | "detach"
                            | "new-session"
                            | "new"
                    )
                }) {
                TmuxSessionChange::Unsafe
            } else {
                TmuxSessionChange::NotApplicable
            };
        }
        if words
            .iter()
            .any(|word| *word == "-T" || word.starts_with("-T"))
            && !words
                .iter()
                .any(|word| *word == "-t" || word.starts_with("-t"))
        {
            return TmuxSessionChange::NotApplicable;
        }
        let Some(connection) = self.connections.get(&connection_id) else {
            return TmuxSessionChange::Unsafe;
        };
        let current = connection.topology.attached_session();
        let by_name = || {
            let mut sessions = connection.topology.sessions().values().collect::<Vec<_>>();
            sessions.sort_by(|left, right| {
                left.name
                    .cmp(&right.name)
                    .then_with(|| left.id.cmp(&right.id))
            });
            sessions
        };
        if words.as_slice() == [program, "-n"] {
            let sessions = by_name();
            let Some(position) = sessions
                .iter()
                .position(|session| Some(session.id) == current)
            else {
                return TmuxSessionChange::Unsafe;
            };
            return sessions
                .get((position + 1) % sessions.len())
                .map_or(TmuxSessionChange::Unsafe, |session| {
                    TmuxSessionChange::Target(session.id)
                });
        }
        if words.as_slice() == [program, "-p"] {
            let sessions = by_name();
            let Some(position) = sessions
                .iter()
                .position(|session| Some(session.id) == current)
            else {
                return TmuxSessionChange::Unsafe;
            };
            let previous = position.checked_sub(1).unwrap_or(sessions.len() - 1);
            return TmuxSessionChange::Target(sessions[previous].id);
        }
        if words.contains(&"-l") {
            return TmuxSessionChange::Unsafe;
        }
        let simple_target = words.len() == 3 && words[1] == "-t"
            || words.len() == 2 && words[1].starts_with("-t") && words[1].len() > 2;
        if !simple_target {
            return TmuxSessionChange::Unsafe;
        }
        let target = words.iter().enumerate().find_map(|(index, word)| {
            if *word == "-t" {
                words.get(index + 1).copied()
            } else {
                word.strip_prefix("-t").filter(|target| !target.is_empty())
            }
        });
        let Some(target) = target else {
            return TmuxSessionChange::Unsafe;
        };
        let target = target.trim_prefix('=');
        if let Some(id) = target
            .strip_prefix('$')
            .and_then(|id| id.parse::<u64>().ok())
            .map(SessionId)
            .filter(|id| connection.topology.session(*id).is_some())
        {
            return TmuxSessionChange::Target(id);
        }
        let exact = connection
            .topology
            .sessions()
            .values()
            .filter(|session| session.name == target)
            .map(|session| session.id)
            .collect::<Vec<_>>();
        match exact.as_slice() {
            [session_id] => TmuxSessionChange::Target(*session_id),
            _ => TmuxSessionChange::Unsafe,
        }
    }

    pub(super) fn pane_destination_exists(
        &self,
        view_stack: &views::ViewStack,
        destination: TmuxPaneDestination,
    ) -> bool {
        let pane = destination.pane;
        self.gateway_path_is_reachable(pane.connection_id)
            && view_stack
                .tmux_connection(pane.connection_id)
                .is_some_and(|view| {
                    view.pane_identity(pane.pane_id) == Some(pane)
                        && view.pane_portal_target(pane.pane_id).is_none()
                })
            && self
                .connections
                .get(&pane.connection_id)
                .is_some_and(|connection| {
                    let topology = &connection.topology;
                    topology
                        .pane(pane.pane_id)
                        .is_some_and(|pane| pane.window_id == destination.window_id)
                        && super::tmux_pending::window_link_in_session(
                            topology,
                            destination.session_id,
                            destination.window_id,
                        )
                        .is_some()
                })
    }

    pub(super) fn pending_pane_visit_is_current(
        &self,
        view_stack: &mut views::ViewStack,
        visit: TmuxPaneVisit,
    ) -> bool {
        self.pending_pane_visit
            .as_ref()
            .is_some_and(|pending| pending.visit == visit)
            && view_stack.logical_active_view_id() == visit.chooser
            && self.pane_destination_exists(view_stack, visit.destination)
    }

    pub(super) fn queue_session_switch_to(
        &mut self,
        view_stack: &mut views::ViewStack,
        connection_id: u64,
        destination_session_id: SessionId,
        following_commands: Vec<String>,
        pane_visit: Option<TmuxPaneVisit>,
        log_enabled: bool,
    ) -> bool {
        let destination_exists = self
            .connections
            .get(&connection_id)
            .is_some_and(|connection| {
                connection
                    .topology
                    .session(destination_session_id)
                    .is_some()
            });
        if !destination_exists
            || self.pending_session_switches.contains_key(&connection_id)
            || self
                .carrier_leases
                .values()
                .any(|lease| lease.parent_connection_id == connection_id && !lease.verified)
        {
            return false;
        }
        self.pending_session_switches.insert(
            connection_id,
            PendingTmuxSessionSwitch {
                destination_session_id,
                following_commands,
                pane_visit,
                rejected_indices: BTreeSet::new(),
                stage: TmuxSessionSwitchStage::Planning,
            },
        );
        self.advance_session_switch(connection_id, view_stack, log_enabled)
    }

    fn advance_session_switch(
        &mut self,
        connection_id: u64,
        view_stack: &mut views::ViewStack,
        log_enabled: bool,
    ) -> bool {
        let Some(pending) = self.pending_session_switches.get(&connection_id) else {
            return false;
        };
        if pending.stage != TmuxSessionSwitchStage::Planning {
            return true;
        }
        let destination_session_id = pending.destination_session_id;
        let pane_visit = pending.pane_visit;
        if let Some(visit) = pane_visit
            && !self.pending_pane_visit_is_current(view_stack, visit)
        {
            self.cancel_planned_session_switch(connection_id);
            return false;
        }
        let carrier_windows = self.live_gateway_windows(connection_id);
        let Some(connection) = self.connections.get(&connection_id) else {
            self.pending_session_switches.remove(&connection_id);
            return false;
        };
        let Some(destination) = connection.topology.session(destination_session_id) else {
            self.pending_session_switches.remove(&connection_id);
            return false;
        };

        if let Some(window_id) = carrier_windows.iter().copied().find(|window_id| {
            !destination
                .windows
                .values()
                .any(|candidate| candidate == window_id)
        }) {
            let pending = self
                .pending_session_switches
                .get(&connection_id)
                .expect("session switch remains pending while choosing carrier index");
            let leased_indices = self
                .carrier_leases
                .values()
                .filter(|lease| {
                    lease.parent_connection_id == connection_id
                        && lease.session_id == destination_session_id
                })
                .map(|lease| lease.index)
                .collect::<BTreeSet<_>>();
            let candidate = (TMUX_CARRIER_INDEX_BASE..=TMUX_CARRIER_INDEX_LIMIT).find(|index| {
                !destination.windows.contains_key(index)
                    && !leased_indices.contains(index)
                    && !pending.rejected_indices.contains(index)
            });
            let Some(index) = candidate else {
                if log_enabled {
                    crate::diagnostics::event(
                        "app",
                        "event",
                        &format!(
                            "tmux carrier index band exhausted connection={connection_id} session=${}",
                            destination_session_id.0
                        ),
                    );
                }
                self.pending_session_switches.remove(&connection_id);
                return false;
            };
            self.pending_session_switches
                .get_mut(&connection_id)
                .expect("session switch remains pending while linking carrier")
                .stage = TmuxSessionSwitchStage::Creating { window_id, index };
            self.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: format!(
                    "link-window -d -s @{} -t ${}:{}\n",
                    window_id.0, destination_session_id.0, index
                )
                .into_bytes(),
                expected_replies: vec![ExpectedTmuxReply::CarrierLeaseCreate {
                    session_id: destination_session_id,
                    window_id,
                    index,
                }],
                kind: PendingTmuxCommandKind::Ordinary,
            });
            return true;
        }

        let source_session_id = connection.topology.attached_session();
        if source_session_id == Some(destination_session_id) && pane_visit.is_none() {
            self.finish_session_switch(connection_id);
            return true;
        }
        self.pending_session_switches
            .get_mut(&connection_id)
            .expect("session switch remains pending before switch-client")
            .stage = TmuxSessionSwitchStage::Switching {
            source_session_id,
            command_succeeded: false,
            notification_observed: source_session_id == Some(destination_session_id),
        };
        if let Some(visit) = pane_visit {
            self.pending_commands.push_back(visit.command());
            return true;
        }
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: format!("switch-client -t ${}\n", destination_session_id.0).into_bytes(),
            expected_replies: vec![ExpectedTmuxReply::CarrierSessionSwitch {
                session_id: destination_session_id,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
        true
    }

    pub(super) fn cancel_planned_session_switch(&mut self, connection_id: u64) {
        self.pending_session_switches.remove(&connection_id);
        if let Some(session_id) = self
            .connections
            .get(&connection_id)
            .and_then(|connection| connection.topology.attached_session())
        {
            self.queue_obsolete_carrier_unlinks(connection_id, session_id);
        }
    }

    fn finish_session_switch(&mut self, connection_id: u64) {
        let Some(pending) = self.pending_session_switches.remove(&connection_id) else {
            return;
        };
        for command in pending.following_commands {
            self.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: format!("{command}\n").into_bytes(),
                expected_replies: vec![ExpectedTmuxReply::Ignored],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        self.queue_obsolete_carrier_unlinks(connection_id, pending.destination_session_id);
    }

    pub(super) fn queue_obsolete_carrier_unlinks(
        &mut self,
        parent_connection_id: u64,
        retained_session_id: SessionId,
    ) {
        let live_windows = self.live_gateway_windows(parent_connection_id);
        let obsolete = self
            .carrier_leases
            .values()
            .copied()
            .filter(|lease| {
                lease.parent_connection_id == parent_connection_id
                    && (lease.session_id != retained_session_id
                        || !live_windows.contains(&lease.window_id))
            })
            .collect::<Vec<_>>();
        for lease in obsolete {
            self.queue_carrier_unlink(lease);
        }
    }

    fn queue_carrier_unlink(&mut self, lease: TmuxCarrierLease) {
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id: lease.parent_connection_id,
            // The format guard makes cleanup conditional on the target index
            // still naming the exact window Lector linked. A user replacement
            // at the same index is never unlinked.
            bytes: format!(
                "if-shell -F -t '${}:{}' '#{{==:#{{window_id}},@{}}}' 'unlink-window -t ${}:{}'\n",
                lease.session_id.0, lease.index, lease.window_id.0, lease.session_id.0, lease.index
            )
            .into_bytes(),
            expected_replies: vec![ExpectedTmuxReply::CarrierLeaseUnlink {
                session_id: lease.session_id,
                window_id: lease.window_id,
                index: lease.index,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
    }

    pub(super) fn handle_carrier_lease_create_reply(
        &mut self,
        view_stack: &mut views::ViewStack,
        connection_id: u64,
        target: (SessionId, WindowId, u32),
        success: bool,
        log_enabled: bool,
    ) {
        let (session_id, window_id, index) = target;
        let expected_stage = TmuxSessionSwitchStage::Creating { window_id, index };
        let Some(pending) = self.pending_session_switches.get_mut(&connection_id) else {
            return;
        };
        if pending.destination_session_id != session_id || pending.stage != expected_stage {
            return;
        }
        if !success {
            pending.rejected_indices.insert(index);
            pending.stage = TmuxSessionSwitchStage::Planning;
            self.advance_session_switch(connection_id, view_stack, log_enabled);
            return;
        }

        let lease = TmuxCarrierLease {
            parent_connection_id: connection_id,
            session_id,
            window_id,
            index,
            verified: false,
        };
        self.carrier_leases
            .insert((connection_id, session_id, window_id), lease);
        self.pending_session_switches
            .get_mut(&connection_id)
            .expect("carrier session switch remains pending after link success")
            .stage = TmuxSessionSwitchStage::Verifying { window_id, index };
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: format!(
                "list-windows -t ${} -F 'L\t#{{window_id}}\t#{{window_index}}'\n",
                session_id.0
            )
            .into_bytes(),
            expected_replies: vec![ExpectedTmuxReply::CarrierLeaseVerify {
                session_id,
                window_id,
                index,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
    }

    pub(super) fn handle_carrier_lease_verify_reply(
        &mut self,
        view_stack: &mut views::ViewStack,
        connection_id: u64,
        target: (SessionId, WindowId, u32),
        success: bool,
        output: &[Vec<u8>],
        log_enabled: bool,
    ) {
        let (session_id, window_id, index) = target;
        let expected_stage = TmuxSessionSwitchStage::Verifying { window_id, index };
        let stage_matches = self
            .pending_session_switches
            .get(&connection_id)
            .is_some_and(|pending| {
                pending.destination_session_id == session_id && pending.stage == expected_stage
            });
        if !stage_matches {
            return;
        }
        let expected = format!("L\t@{}\t{}", window_id.0, index);
        let verified = success
            && output
                .iter()
                .any(|line| line.as_slice() == expected.as_bytes());
        let key = (connection_id, session_id, window_id);
        if !verified {
            if log_enabled {
                crate::diagnostics::event(
                    "app",
                    "event",
                    &format!(
                        "tmux carrier verification failed connection={connection_id} session=${} window=@{} index={index}",
                        session_id.0, window_id.0
                    ),
                );
            }
            self.pending_session_switches.remove(&connection_id);
            if let Some(lease) = self.carrier_leases.get(&key).copied() {
                self.queue_carrier_unlink(lease);
            }
            self.queue_inventory(connection_id);
            return;
        }
        let topology_updated = self
            .connections
            .get_mut(&connection_id)
            .is_some_and(|connection| {
                Arc::make_mut(&mut connection.topology)
                    .mark_internal_window_link(session_id, index, window_id)
                    .is_ok()
            });
        if !topology_updated {
            self.pending_session_switches.remove(&connection_id);
            if let Some(lease) = self.carrier_leases.get(&key).copied() {
                self.queue_carrier_unlink(lease);
            }
            self.queue_inventory(connection_id);
            return;
        }
        if let Some(lease) = self.carrier_leases.get_mut(&key) {
            lease.verified = true;
        }
        self.pending_session_switches
            .get_mut(&connection_id)
            .expect("carrier session switch remains pending after verification")
            .stage = TmuxSessionSwitchStage::Planning;
        self.advance_session_switch(connection_id, view_stack, log_enabled);
    }

    pub(super) fn handle_carrier_session_switch_reply(
        &mut self,
        connection_id: u64,
        session_id: SessionId,
        success: bool,
    ) {
        let mut finish = false;
        let mut failed_source = None;
        let Some(pending) = self.pending_session_switches.get_mut(&connection_id) else {
            return;
        };
        if pending.destination_session_id != session_id {
            return;
        }
        let TmuxSessionSwitchStage::Switching {
            source_session_id,
            command_succeeded,
            notification_observed,
        } = &mut pending.stage
        else {
            return;
        };
        if success {
            *command_succeeded = true;
            finish = *notification_observed;
        } else {
            failed_source = *source_session_id;
        }
        if finish {
            self.finish_session_switch(connection_id);
        } else if let Some(source_session_id) = failed_source {
            self.pending_session_switches.remove(&connection_id);
            self.queue_obsolete_carrier_unlinks(connection_id, source_session_id);
        } else if !success {
            self.pending_session_switches.remove(&connection_id);
        }
    }

    pub(super) fn observe_carrier_session_change(
        &mut self,
        connection_id: u64,
        session_id: SessionId,
    ) {
        let mut finish = false;
        if let Some(pending) = self.pending_session_switches.get_mut(&connection_id)
            && pending.destination_session_id == session_id
            && let TmuxSessionSwitchStage::Switching {
                command_succeeded,
                notification_observed,
                ..
            } = &mut pending.stage
        {
            *notification_observed = true;
            finish = *command_succeeded;
        }
        if finish {
            self.finish_session_switch(connection_id);
        }
    }

    pub(super) fn handle_carrier_unlink_reply(
        &mut self,
        connection_id: u64,
        session_id: SessionId,
        window_id: WindowId,
        index: u32,
        success: bool,
    ) {
        let key = (connection_id, session_id, window_id);
        if !self
            .carrier_leases
            .get(&key)
            .is_some_and(|lease| lease.index == index)
        {
            return;
        }
        if !success {
            self.queue_inventory(connection_id);
            return;
        }
        self.carrier_leases.remove(&key);
        if let Some(connection) = self.connections.get_mut(&connection_id) {
            Arc::make_mut(&mut connection.topology)
                .forget_internal_window_link(session_id, index, window_id);
        }
        self.rejected_carrier_indices.remove(&key);
    }

    /// Reconcile lease identity by stable @window ID after every complete
    /// inventory. In particular, `renumber-windows on` may move a high carrier
    /// winlink to a low index when some unrelated window closes. The window
    /// and pane models remain the same; only the owned alias is moved back to
    /// the reserved band.
    pub(super) fn reconcile_carrier_leases(
        &mut self,
        view_stack: &mut views::ViewStack,
        connection_id: u64,
        log_enabled: bool,
    ) {
        let leases = self
            .carrier_leases
            .values()
            .copied()
            .filter(|lease| lease.parent_connection_id == connection_id)
            .collect::<Vec<_>>();
        let mut repair_attached_session = None;
        for lease in leases {
            let key = (connection_id, lease.session_id, lease.window_id);
            let (actual_index, attached_session_id) = self
                .connections
                .get(&connection_id)
                .map(|connection| {
                    (
                        connection
                            .topology
                            .session(lease.session_id)
                            .and_then(|session| {
                                session.windows.iter().find_map(|(index, window_id)| {
                                    (*window_id == lease.window_id).then_some(*index)
                                })
                            }),
                        connection.topology.attached_session(),
                    )
                })
                .unwrap_or((None, None));
            let Some(actual_index) = actual_index else {
                self.carrier_leases.remove(&key);
                self.rejected_carrier_indices.remove(&key);
                if let Some(connection) = self.connections.get_mut(&connection_id)
                    && connection.topology.is_internal_window_link(
                        lease.session_id,
                        lease.index,
                        lease.window_id,
                    )
                {
                    Arc::make_mut(&mut connection.topology).forget_internal_window_link(
                        lease.session_id,
                        lease.index,
                        lease.window_id,
                    );
                }
                if attached_session_id == Some(lease.session_id) {
                    repair_attached_session = Some(lease.session_id);
                }
                continue;
            };

            if let Some(connection) = self.connections.get_mut(&connection_id)
                && (actual_index != lease.index
                    || !connection.topology.is_internal_window_link(
                        lease.session_id,
                        actual_index,
                        lease.window_id,
                    ))
            {
                let topology = Arc::make_mut(&mut connection.topology);
                if actual_index != lease.index {
                    topology.forget_internal_window_link(
                        lease.session_id,
                        lease.index,
                        lease.window_id,
                    );
                }
                let _ = topology.mark_internal_window_link(
                    lease.session_id,
                    actual_index,
                    lease.window_id,
                );
            }
            if let Some(current) = self.carrier_leases.get_mut(&key) {
                current.index = actual_index;
                // A complete inventory is an authoritative stable-ID
                // verification even if an earlier move reply was lost or
                // ambiguous.
                current.verified = true;
            }
            if !(TMUX_CARRIER_INDEX_BASE..=TMUX_CARRIER_INDEX_LIMIT).contains(&actual_index)
                && lease.verified
                && !self.pending_session_switches.contains_key(&connection_id)
            {
                self.queue_carrier_relocation(connection_id, key, actual_index, log_enabled);
            }
        }
        if let Some(session_id) = repair_attached_session
            && !self.pending_session_switches.contains_key(&connection_id)
        {
            self.queue_session_switch_to(
                view_stack,
                connection_id,
                session_id,
                Vec::new(),
                None,
                log_enabled,
            );
        }
    }

    fn queue_carrier_relocation(
        &mut self,
        connection_id: u64,
        key: (u64, SessionId, WindowId),
        old_index: u32,
        log_enabled: bool,
    ) {
        let (_, session_id, window_id) = key;
        let Some(session) = self
            .connections
            .get(&connection_id)
            .and_then(|connection| connection.topology.session(session_id))
        else {
            return;
        };
        let rejected = self
            .rejected_carrier_indices
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let Some(new_index) = (TMUX_CARRIER_INDEX_BASE..=TMUX_CARRIER_INDEX_LIMIT)
            .find(|index| !session.windows.contains_key(index) && !rejected.contains(index))
        else {
            if log_enabled {
                crate::diagnostics::event(
                    "app",
                    "event",
                    &format!(
                        "tmux carrier relocation band exhausted connection={connection_id} session=${} window=@{}",
                        session_id.0, window_id.0
                    ),
                );
            }
            return;
        };
        if let Some(lease) = self.carrier_leases.get_mut(&key) {
            lease.verified = false;
        }
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: format!(
                "if-shell -F -t '${}:{}' '#{{==:#{{window_id}},@{}}}' 'move-window -d -s ${}:{} -t ${}:{}'\n",
                session_id.0,
                old_index,
                window_id.0,
                session_id.0,
                old_index,
                session_id.0,
                new_index
            )
            .into_bytes(),
            expected_replies: vec![ExpectedTmuxReply::CarrierLeaseMove {
                session_id,
                window_id,
                old_index,
                new_index,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
    }

    pub(super) fn handle_carrier_move_reply(
        &mut self,
        connection_id: u64,
        move_target: (SessionId, WindowId, u32, u32),
        success: bool,
    ) {
        let (session_id, window_id, old_index, new_index) = move_target;
        let key = (connection_id, session_id, window_id);
        if !success {
            self.rejected_carrier_indices
                .entry(key)
                .or_default()
                .insert(new_index);
            if let Some(lease) = self.carrier_leases.get_mut(&key) {
                lease.verified = true;
            }
            self.queue_inventory(connection_id);
            return;
        }
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: format!(
                "list-windows -t ${} -F 'L\t#{{window_id}}\t#{{window_index}}'\n",
                session_id.0
            )
            .into_bytes(),
            expected_replies: vec![ExpectedTmuxReply::CarrierLeaseMoveVerify {
                session_id,
                window_id,
                old_index,
                new_index,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
    }

    pub(super) fn handle_carrier_move_verify_reply(
        &mut self,
        connection_id: u64,
        move_target: (SessionId, WindowId, u32, u32),
        success: bool,
        output: &[Vec<u8>],
    ) {
        let (session_id, window_id, old_index, new_index) = move_target;
        let key = (connection_id, session_id, window_id);
        let expected = format!("L\t@{}\t{}", window_id.0, new_index);
        if !success
            || !output
                .iter()
                .any(|line| line.as_slice() == expected.as_bytes())
        {
            self.rejected_carrier_indices
                .entry(key)
                .or_default()
                .insert(new_index);
            self.queue_inventory(connection_id);
            return;
        }
        if let Some(connection) = self.connections.get_mut(&connection_id) {
            let topology = Arc::make_mut(&mut connection.topology);
            topology.forget_internal_window_link(session_id, old_index, window_id);
            let _ = topology.mark_internal_window_link(session_id, new_index, window_id);
        }
        if let Some(lease) = self.carrier_leases.get_mut(&key) {
            lease.index = new_index;
            lease.verified = true;
        }
        self.rejected_carrier_indices.remove(&key);
    }

    pub(super) fn queue_preferred_location(
        &mut self,
        view_stack: &mut views::ViewStack,
        connection_id: u64,
        log_enabled: bool,
    ) {
        let plan = self
            .connections
            .get(&connection_id)
            .and_then(|connection| {
                let preferred = connection.preferred_location.as_ref()?;
                let topology = &connection.topology;
                let session = topology.session(preferred.session_id)?;
                let window = topology.window(preferred.window_id)?;
                if !session
                    .windows
                    .values()
                    .any(|window_id| *window_id == preferred.window_id)
                {
                    return None;
                }
                if let Some(pane_id) = preferred.pane_id
                    && topology
                        .pane(pane_id)
                        .is_none_or(|pane| pane.window_id != preferred.window_id)
                {
                    return None;
                }

                let mut commands = Vec::new();
                if session.active_window != Some(preferred.window_id) {
                    commands.push(format!("select-window -t @{}", preferred.window_id.0));
                }
                if let Some(pane_id) = preferred.pane_id
                    && window.active_pane != Some(pane_id)
                {
                    commands.push(format!("select-pane -t %{}", pane_id.0));
                }
                Some((
                    preferred.session_id,
                    topology.attached_session() != Some(preferred.session_id),
                    commands,
                ))
            })
            .unwrap_or_else(|| (SessionId(u64::MAX), false, Vec::new()));
        let (session_id, switch_session, commands) = plan;
        if switch_session {
            self.queue_session_switch_to(
                view_stack,
                connection_id,
                session_id,
                commands,
                None,
                log_enabled,
            );
            return;
        }
        for command in commands {
            self.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: format!("{command}\n").into_bytes(),
                expected_replies: vec![ExpectedTmuxReply::Ignored],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
    }

    pub(super) fn queue_bootstrap_capture(
        &mut self,
        connection_id: u64,
        request: TmuxBootstrapRequest,
    ) {
        let TmuxBootstrapRequest {
            pane_id,
            line_flags,
            sample_terminal_state,
            geometry_retried,
        } = request;
        let Some(connection) = self.connections.get(&connection_id) else {
            return;
        };
        let selects_mode = sample_terminal_state && !connection.capture_mode_unavailable;
        let (bytes, stage) = if sample_terminal_state {
            (
                join_tmux_command_sequence(&[
                    crate::tmux_model::pane_capture_metadata_command(pane_id),
                    crate::tmux_panes::pending_escape_capture_command(pane_id),
                    crate::tmux_panes::bootstrap_screen_capture_command(
                        pane_id,
                        line_flags,
                        selects_mode,
                    ),
                ]),
                BootstrapCaptureStage::TerminalState,
            )
        } else {
            let Some(pane) = connection.topology.pane(pane_id) else {
                return;
            };
            let command = if line_flags {
                crate::tmux_panes::capture_command(pane)
            } else {
                crate::tmux_panes::portable_capture_command(pane)
            };
            (command, BootstrapCaptureStage::Screen)
        };
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes,
            expected_replies: vec![ExpectedTmuxReply::Bootstrap(PendingTmuxBootstrap {
                pane_id,
                line_flags,
                stage,
                selects_mode,
                geometry_retried,
                recovered: Default::default(),
            })],
            kind: PendingTmuxCommandKind::Ordinary,
        });
    }

    pub(super) fn queue_input(
        &mut self,
        connection_id: u64,
        pane_id: PaneId,
        input: &[u8],
    ) -> Result<()> {
        if input.is_empty() {
            return Ok(());
        }
        if let Some(command) = self.pending_commands.back_mut()
            && command.connection_id == connection_id
            && command.kind == PendingTmuxCommandKind::Input(pane_id)
        {
            command.bytes.extend_from_slice(input);
            return Ok(());
        }
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: input.to_vec(),
            expected_replies: Vec::new(),
            kind: PendingTmuxCommandKind::Input(pane_id),
        });
        Ok(())
    }

    pub(super) fn queue_pane_report_replies(
        &mut self,
        connection_id: u64,
        pane_id: PaneId,
        replies: &[u8],
    ) -> Result<()> {
        for reply in crate::application_accessibility::capability_replies(replies) {
            self.queue_input(connection_id, pane_id, reply)?;
        }
        for command in crate::tmux_input::refresh_client_report_commands(pane_id, replies) {
            self.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: command,
                expected_replies: vec![ExpectedTmuxReply::Ignored],
                kind: PendingTmuxCommandKind::ColorReport(pane_id),
            });
        }
        Ok(())
    }

    pub(super) fn queue_pane_resync(
        &mut self,
        connection_id: u64,
        pane_id: PaneId,
        now_ms: u128,
    ) -> Result<()> {
        let pane_exists = self
            .connections
            .get(&connection_id)
            .is_some_and(|connection| connection.topology.pane(pane_id).is_some());
        if !pane_exists {
            anyhow::bail!("tmux pane resync target is unavailable");
        }
        let mut pause_for_final_capture = false;
        if let Some(flow) = self
            .connections
            .get_mut(&connection_id)
            .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
        {
            let final_round = flow.final_resync_requested
                || flow
                    .recapture_hard_deadline_ms
                    .is_some_and(|deadline| deadline <= now_ms);
            flow.status = TmuxFlowStatus::Resynchronizing;
            flow.resync_in_flight = false;
            flow.final_resync_requested = final_round;
            flow.resync_after_ms = None;
            if final_round {
                flow.recapture_hard_deadline_ms = None;
            }
            if final_round && !flow.is_paused {
                flow.pause_requested = true;
                flow.resync_requested = false;
                pause_for_final_capture = true;
            } else {
                flow.resync_requested = true;
            }
        }
        if pause_for_final_capture {
            self.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: crate::tmux_input::pause_pane_command(pane_id),
                expected_replies: vec![ExpectedTmuxReply::PanePause(pane_id)],
                kind: PendingTmuxCommandKind::Ordinary,
            });
            return Ok(());
        }
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: crate::tmux_model::pane_capture_metadata_command(pane_id),
            expected_replies: vec![ExpectedTmuxReply::PaneResyncProbe(pane_id)],
            kind: PendingTmuxCommandKind::Ordinary,
        });
        Ok(())
    }

    pub(super) fn queue_inventory(&mut self, connection_id: u64) {
        let Some(connection) = self.connections.get_mut(&connection_id) else {
            return;
        };
        if !connection.begin_inventory_attempt() {
            // A request made while tmux is already producing a generation
            // cannot be satisfied by assuming that generation is new enough.
            // Invalidate it; completion will queue exactly one successor.
            if connection.inventory_phase == TmuxInventoryPhase::InFlight {
                connection.inventory_invalidated = true;
            }
            return;
        }
        for command in crate::tmux_model::INVENTORY_COMMANDS {
            self.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: command.as_bytes().to_vec(),
                expected_replies: vec![ExpectedTmuxReply::Inventory],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
    }

    pub(super) fn queue_resize(&mut self, connection_id: u64, geometry: TerminalGeometry) {
        if let Some(command) = self.pending_commands.iter_mut().find(|command| {
            command.connection_id == connection_id && command.kind == PendingTmuxCommandKind::Resize
        }) {
            command.bytes = crate::tmux_input::refresh_client_command(geometry);
            return;
        }
        self.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: crate::tmux_input::refresh_client_command(geometry),
            expected_replies: vec![ExpectedTmuxReply::Ignored],
            kind: PendingTmuxCommandKind::Resize,
        });
    }

    pub(super) fn mark_pane_for_resync(
        &mut self,
        connection_id: u64,
        pane_id: PaneId,
        skipped_bytes: usize,
    ) {
        if let Some(flow) = self
            .connections
            .get_mut(&connection_id)
            .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
        {
            flow.status = TmuxFlowStatus::Resynchronizing;
            flow.final_resync_requested = false;
            flow.resync_after_ms = None;
            flow.recapture_hard_deadline_ms = None;
            flow.skipped_incremental_bytes =
                flow.skipped_incremental_bytes.saturating_add(skipped_bytes);
            flow.limitations.extend([
                TmuxResyncLimitation::KittyImages,
                TmuxResyncLimitation::SemanticMetadata,
            ]);
        }
    }

    pub(super) fn queue_background_pause(&mut self, connection_id: u64, pane_id: PaneId) -> bool {
        let should_pause = self
            .connections
            .get_mut(&connection_id)
            .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
            .is_some_and(|flow| {
                if flow.is_paused || flow.pause_requested {
                    return false;
                }
                flow.pause_requested = true;
                TmuxConnectionState::mark_tmux_pane_capture_required(flow);
                true
            });
        if should_pause {
            self.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: crate::tmux_input::pause_pane_command(pane_id),
                expected_replies: vec![ExpectedTmuxReply::PanePause(pane_id)],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        should_pause
    }

    pub(super) fn mark_flow_commands_in_flight(
        &mut self,
        connection_id: u64,
        expected_replies: &[ExpectedTmuxReply],
    ) {
        let Some(connection) = self.connections.get_mut(&connection_id) else {
            return;
        };
        for expected in expected_replies {
            if matches!(expected, ExpectedTmuxReply::Inventory) {
                connection.inventory_phase = TmuxInventoryPhase::InFlight;
            }
            let pane_id = match expected {
                ExpectedTmuxReply::PaneResyncProbe(pane_id)
                | ExpectedTmuxReply::PaneResyncCapture(pane_id)
                | ExpectedTmuxReply::PaneResyncPendingEscape(pane_id)
                | ExpectedTmuxReply::PaneResyncVerify(pane_id) => pane_id,
                _ => continue,
            };
            if let Some(flow) = connection.pane_flow.get_mut(pane_id) {
                flow.resync_in_flight = true;
            }
        }
    }

    pub(super) fn recover_discarded_flow_command(
        &mut self,
        connection_id: u64,
        expected_replies: &[ExpectedTmuxReply],
        now_ms: u128,
    ) {
        let Some(connection) = self.connections.get_mut(&connection_id) else {
            return;
        };
        let mut actions = BTreeMap::<_, (bool, bool, bool)>::new();
        for expected in expected_replies {
            let (pane_id, pause, resume, resync) = match expected {
                ExpectedTmuxReply::PanePause(pane_id) => (*pane_id, true, false, false),
                ExpectedTmuxReply::PaneContinue(pane_id) => (*pane_id, false, true, false),
                ExpectedTmuxReply::PaneResyncContinue(pane_id) => (*pane_id, false, true, true),
                ExpectedTmuxReply::PaneResyncProbe(pane_id)
                | ExpectedTmuxReply::PaneResyncCapture(pane_id)
                | ExpectedTmuxReply::PaneResyncPendingEscape(pane_id)
                | ExpectedTmuxReply::PaneResyncVerify(pane_id) => (*pane_id, false, false, true),
                _ => continue,
            };
            let action = actions.entry(pane_id).or_default();
            action.0 |= pause;
            action.1 |= resume;
            action.2 |= resync;
        }
        for (pane_id, (pause, resume, resync)) in actions {
            if resync {
                connection.pending_pane_captures.remove(&pane_id);
            }
            let Some(flow) = connection.pane_flow.get_mut(&pane_id) else {
                continue;
            };
            if pause {
                flow.is_paused = false;
                flow.pause_requested = false;
            }
            if resume {
                flow.resume_requested = false;
            }
            if resync {
                flow.resync_requested = false;
                flow.resync_in_flight = false;
                flow.final_resync_requested = false;
            }
            if flow.status != TmuxFlowStatus::Running {
                flow.recapture_hard_deadline_ms = None;
                flow.consecutive_resync_failures =
                    flow.consecutive_resync_failures.saturating_add(1);
                flow.resync_failures = flow.resync_failures.saturating_add(1);
                let retry_delay =
                    TmuxConnectionState::tmux_flow_retry_delay_ms(flow.consecutive_resync_failures);
                flow.resync_after_ms = Some(now_ms.saturating_add(retry_delay));
            }
        }
    }

    pub(super) fn route_command(
        &mut self,
        command: PendingTmuxCommand,
        log_enabled: bool,
    ) -> Result<Option<(u64, Vec<Vec<u8>>)>> {
        let Some(connection) = self.connections.get(&command.connection_id) else {
            return Ok(None);
        };
        let bootstrap_retry =
            if let [ExpectedTmuxReply::Bootstrap(capture)] = command.expected_replies.as_slice() {
                if connection.topology.pane(capture.pane_id).is_none() {
                    return Ok(None);
                }
                Some(command.clone())
            } else {
                None
            };
        let mut connection_id = command.connection_id;
        let mut encoded = match command.kind {
            PendingTmuxCommandKind::Input(pane_id) => {
                crate::tmux_input::encode_send_keys(pane_id, &command.bytes)?
                    .into_iter()
                    .map(|bytes| (bytes, vec![ExpectedTmuxReply::Ignored]))
                    .collect::<Vec<_>>()
            }
            PendingTmuxCommandKind::Ordinary
            | PendingTmuxCommandKind::Resize
            | PendingTmuxCommandKind::ColorReport(_) => {
                vec![(command.bytes, command.expected_replies)]
            }
        };
        let route_is_bounded = |commands: &[(Vec<u8>, Vec<ExpectedTmuxReply>)]| {
            commands.len() <= TMUX_ROUTED_COMMAND_LIMIT_COUNT
                && commands
                    .iter()
                    .try_fold(0usize, |total, (bytes, _)| total.checked_add(bytes.len()))
                    .is_some_and(|total| total <= TMUX_ROUTED_COMMAND_LIMIT_BYTES)
        };
        if !route_is_bounded(&encoded) {
            if log_enabled {
                crate::diagnostics::event(
                    "app",
                    "event",
                    &format!("discarded oversized tmux command route connection={connection_id}"),
                );
            }
            return Ok(None);
        }
        let mut reply_additions = Vec::new();
        for _ in 0..=64 {
            if !self.connections.contains_key(&connection_id) {
                return Ok(None);
            }
            reply_additions.push((
                connection_id,
                encoded
                    .iter()
                    .flat_map(|(_, expected_replies)| expected_replies.iter().cloned())
                    .collect::<Vec<_>>(),
            ));
            match self.hierarchy.origin(connection_id) {
                Some(GatewayOrigin::Direct) => {
                    let reply_backlog_exceeded = reply_additions.iter().any(|(target_id, _)| {
                        let added = reply_additions
                            .iter()
                            .filter(|(candidate, _)| candidate == target_id)
                            .map(|(_, replies)| replies.len())
                            .sum::<usize>();
                        self.connections.get(target_id).is_some_and(|connection| {
                            connection.expected_replies.len().saturating_add(added)
                                > TMUX_EXPECTED_REPLY_LIMIT
                        })
                    });
                    if reply_backlog_exceeded {
                        if let Some(bootstrap) = bootstrap_retry {
                            self.waiting_bootstraps.push_back(bootstrap);
                        } else if log_enabled {
                            crate::diagnostics::event(
                                "app",
                                "event",
                                &format!(
                                    "discarded tmux command because reply backlog is saturated connection={}",
                                    command.connection_id
                                ),
                            );
                        }
                        return Ok(None);
                    }
                    for (target_id, expected_replies) in reply_additions {
                        if let Some(connection) = self.connections.get_mut(&target_id) {
                            connection.expected_replies.extend(expected_replies);
                        }
                    }
                    return Ok(Some((
                        connection_id,
                        encoded.into_iter().map(|(bytes, _)| bytes).collect(),
                    )));
                }
                Some(GatewayOrigin::Pane {
                    parent_connection_id,
                    pane_id,
                    ..
                }) => {
                    let mut parent_commands = Vec::new();
                    for (bytes, _) in encoded {
                        parent_commands.extend(
                            crate::tmux_input::encode_send_keys(PaneId(pane_id), &bytes)?
                                .into_iter()
                                .map(|bytes| (bytes, vec![ExpectedTmuxReply::Ignored])),
                        );
                    }
                    encoded = parent_commands;
                    if !route_is_bounded(&encoded) {
                        if log_enabled {
                            crate::diagnostics::event(
                                "app",
                                "event",
                                &format!(
                                    "discarded oversized nested tmux command route connection={} parent={parent_connection_id}",
                                    command.connection_id
                                ),
                            );
                        }
                        return Ok(None);
                    }
                    connection_id = parent_connection_id;
                }
                None => return Ok(None),
            }
        }
        anyhow::bail!("tmux connection routing exceeds its nesting-depth bound")
    }
}

impl TmuxConnectionState {
    fn new(connection_id: u64) -> Self {
        Self {
            id: connection_id,
            topology: Arc::new(TmuxTopology::new(connection_id)),
            initial_command_seen: false,
            inventory_replies_remaining: 0,
            pending_inventory: Vec::new(),
            pending_inventory_bytes: 0,
            pending_inventory_lines: 0,
            inventory_failed: false,
            inventory_failure_detail: None,
            inventory_invalidated: false,
            inventory_phase: TmuxInventoryPhase::Idle,
            expected_replies: VecDeque::new(),
            has_inventory: false,
            inventory_retry_count: 0,
            command_history: Vec::new(),
            prefix_state: None,
            key_table_override: None,
            pane_flow: BTreeMap::new(),
            pending_pane_captures: BTreeMap::new(),
            bootstrap_geometry_retries: BTreeSet::new(),
            flow_control_policy_accepted: None,
            flow_control_verified: None,
            flow_control_warning_announced: false,
            capture_line_flags_supported: None,
            capture_mode_unavailable: false,
            last_announced_location: None,
            preferred_location: None,
        }
    }

    /// Connection-local event/reply transition; see docs/internals/tmux/transitions.md.
    /// None preserves the initial-command early exit without consuming a reply.
    pub(super) fn step_control(
        &mut self,
        event: crate::tmux_control::ControlEvent,
        now_ms: u128,
        connection_is_presented: bool,
        active_gateway_path: &[(u64, PaneId)],
    ) -> Result<Option<TmuxControlStep>> {
        let mut step = TmuxControlStep::default();
        let had_inventory = self.has_inventory;
        let previous_attached_session = self.topology.attached_session();
        let previous_location = self.topology.attached_location();
        match event {
            crate::tmux_control::ControlEvent::Command { status, output, .. } => {
                if !self.initial_command_seen {
                    self.initial_command_seen = true;
                    return Ok(None);
                }
                if self.step_command_event(
                    &mut step,
                    status,
                    output,
                    now_ms,
                    connection_is_presented,
                    active_gateway_path,
                ) {
                    return Ok(Some(step));
                }
            }
            crate::tmux_control::ControlEvent::Output { pane_id, bytes } => {
                self.step_pane_output(&mut step, PaneId(pane_id), None, bytes);
            }
            crate::tmux_control::ControlEvent::ExtendedOutput {
                pane_id,
                age_ms,
                bytes,
                ..
            } => {
                self.step_pane_output(&mut step, PaneId(pane_id), Some(age_ms), bytes);
            }
            crate::tmux_control::ControlEvent::Pause { pane_id } => {
                self.step_pane_pause(
                    &mut step,
                    PaneId(pane_id),
                    connection_is_presented,
                    active_gateway_path,
                );
            }
            crate::tmux_control::ControlEvent::Continue { pane_id } => {
                self.step_pane_continue(
                    &mut step,
                    PaneId(pane_id),
                    now_ms,
                    connection_is_presented,
                    active_gateway_path,
                );
            }
            crate::tmux_control::ControlEvent::Notification { name, arguments } => {
                self.step_notification(&mut step, &name, &arguments)?;
            }
            _ => {}
        }
        self.finalize_step(
            &mut step,
            had_inventory,
            previous_attached_session,
            previous_location,
            active_gateway_path,
        );
        Ok(Some(step))
    }

    fn step_command_event(
        &mut self,
        step: &mut TmuxControlStep,
        status: crate::tmux_control::CommandStatus,
        output: Vec<Vec<u8>>,
        now_ms: u128,
        connection_is_presented: bool,
        active_gateway_path: &[(u64, PaneId)],
    ) -> bool {
        match self.expected_replies.pop_front() {
            Some(ExpectedTmuxReply::Inventory) => {
                self.step_inventory_reply(step, status, output, connection_is_presented);
            }
            Some(ExpectedTmuxReply::FlowControlPolicy) => {
                self.flow_control_policy_accepted =
                    Some(status == crate::tmux_control::CommandStatus::Success);
            }
            Some(ExpectedTmuxReply::FlowControlVerification) => {
                let retained = status == crate::tmux_control::CommandStatus::Success
                    && output.iter().any(|line| {
                        line.split(|byte| *byte == b',')
                            .any(|flag| flag == b"pause-after=1")
                    });
                self.flow_control_verified =
                    Some(self.flow_control_policy_accepted == Some(true) && retained);
            }
            Some(ExpectedTmuxReply::Bootstrap(capture)) => {
                return self.step_bootstrap_reply(step, capture, status, output);
            }
            Some(
                reply @ (ExpectedTmuxReply::PaneResyncProbe(_)
                | ExpectedTmuxReply::PaneResyncContinue(_)
                | ExpectedTmuxReply::PaneResyncCapture(_)
                | ExpectedTmuxReply::PaneResyncPendingEscape(_)
                | ExpectedTmuxReply::PaneResyncVerify(_)),
            ) => {
                self.step_pane_resync_reply(step, reply, status, output);
            }
            Some(
                reply @ (ExpectedTmuxReply::PanePause(_) | ExpectedTmuxReply::PaneContinue(_)),
            ) => {
                self.step_pane_flow_reply(
                    step,
                    reply,
                    status,
                    now_ms,
                    connection_is_presented,
                    active_gateway_path,
                );
            }
            Some(
                reply @ (ExpectedTmuxReply::CarrierLeaseCreate { .. }
                | ExpectedTmuxReply::CarrierLeaseVerify { .. }
                | ExpectedTmuxReply::CarrierLeaseUnlink { .. }
                | ExpectedTmuxReply::CarrierSessionSwitch { .. }
                | ExpectedTmuxReply::CarrierLeaseMove { .. }
                | ExpectedTmuxReply::CarrierLeaseMoveVerify { .. }),
            ) => {
                step.carrier_reply = Some(Self::step_carrier_reply(reply, status, output));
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
            Some(ExpectedTmuxReply::Ignored) | None => {}
            Some(ExpectedTmuxReply::UserCommand {
                description,
                show_success,
            }) => {
                self.step_user_command_reply(step, status, description, output, show_success);
            }
        }
        false
    }

    fn step_inventory_reply(
        &mut self,
        step: &mut TmuxControlStep,
        status: crate::tmux_control::CommandStatus,
        output: Vec<Vec<u8>>,
        connection_is_presented: bool,
    ) {
        self.inventory_replies_remaining = self.inventory_replies_remaining.saturating_sub(1);
        if status == crate::tmux_control::CommandStatus::Success {
            self.append_inventory(output);
        } else {
            self.record_inventory_error(&output);
        }
        if self.inventory_replies_remaining == 0 {
            self.finalize_inventory_transaction(step, connection_is_presented);
        }
    }

    fn finalize_inventory_transaction(
        &mut self,
        step: &mut TmuxControlStep,
        connection_is_presented: bool,
    ) {
        self.inventory_phase = TmuxInventoryPhase::Idle;
        let inventory = self.take_inventory();
        let inventory_invalidated = std::mem::take(&mut self.inventory_invalidated);
        let previous_panes = self.topology.panes().keys().copied().collect::<Vec<_>>();
        let previous_windows = self.topology.windows().keys().copied().collect::<Vec<_>>();
        let inventory_error = if inventory_invalidated {
            None
        } else if self.inventory_failed {
            Some(
                self.inventory_failure_detail
                    .clone()
                    .unwrap_or_else(|| "tmux inventory transaction failed".to_owned()),
            )
        } else if let Some(topology) = Arc::get_mut(&mut self.topology) {
            topology
                .replace_inventory(&inventory)
                .err()
                .map(|error| error.to_string())
        } else {
            match self.topology.replaced_inventory(&inventory) {
                Ok(next) => {
                    self.topology = Arc::new(next);
                    None
                }
                Err(error) => Some(error.to_string()),
            }
        };
        if inventory_invalidated {
            // Inventory is a sequence of independent tmux commands. A topology
            // notification between their replies proves this generation may be
            // a mixed snapshot. Drain it, retain the last valid model, and
            // begin a fresh generation after the notification.
            if !self.topology.needs_resync() {
                Arc::make_mut(&mut self.topology).mark_resync_required();
            }
            self.inventory_retry_count = 0;
            step.request_resync = true;
        } else if let Some(detail) = inventory_error {
            if !self.topology.needs_resync() {
                Arc::make_mut(&mut self.topology).mark_resync_required();
            }
            if self.inventory_retry_count == 0 {
                self.inventory_retry_count = 1;
                step.request_resync = true;
            } else {
                step.inventory_terminal_failure = Some((self.has_inventory, detail));
            }
        } else {
            self.key_table_override = None;
            let active_pane = self.topology.attached_active_pane();
            step.native_copy_mode_panes.extend(
                self.topology
                    .panes()
                    .values()
                    .filter(|pane| pane.mode == "copy-mode")
                    .map(|pane| pane.id),
            );
            step.open_review_for_native_copy_mode = connection_is_presented
                && active_pane.is_some_and(|active| step.native_copy_mode_panes.contains(&active));
            if !step.native_copy_mode_panes.is_empty() {
                let topology = Arc::make_mut(&mut self.topology);
                for pane_id in &step.native_copy_mode_panes {
                    topology.clear_native_copy_mode(*pane_id);
                }
            }
            step.destroyed_gateway_panes.extend(
                previous_panes
                    .into_iter()
                    .filter(|pane_id| self.topology.pane(*pane_id).is_none()),
            );
            step.destroyed_gateway_windows.extend(
                previous_windows
                    .into_iter()
                    .filter(|window_id| self.topology.window(*window_id).is_none()),
            );
            self.has_inventory = true;
            self.inventory_retry_count = 0;
            step.inventory_applied = true;
            step.sync_topology = true;
            step.render_topology = true;
            if self.flow_control_verified == Some(false) && !self.flow_control_warning_announced {
                self.flow_control_warning_announced = true;
                step.notification_popup = Some((
                    true,
                    "tmux did not retain the pause-after=1 control-client flag; automatic loss-bounded pane recovery is unavailable in this tmux version"
                        .to_owned(),
                ));
            }
        }
        if !step.request_resync {
            self.reset_inventory_attempt();
        }
    }

    fn step_bootstrap_reply(
        &mut self,
        step: &mut TmuxControlStep,
        mut capture: PendingTmuxBootstrap,
        status: crate::tmux_control::CommandStatus,
        output: Vec<Vec<u8>>,
    ) -> bool {
        use crate::tmux_control::CommandStatus;

        let pane_id = capture.pane_id;
        let line_flags_unavailable =
            capture.line_flags && Self::tmux_capture_flag_unsupported(status, &output, b"-F");
        let mode_unavailable =
            capture.selects_mode && Self::tmux_capture_flag_unsupported(status, &output, b"-M");
        if status == CommandStatus::Success && capture.stage != BootstrapCaptureStage::Screen {
            match capture.stage {
                BootstrapCaptureStage::TerminalState => {
                    capture.recovered.metadata = match output.as_slice() {
                        [line] => {
                            crate::tmux_model::parse_pane_capture_metadata(line, pane_id).ok()
                        }
                        _ => None,
                    };
                    capture.stage = BootstrapCaptureStage::PendingEscape;
                    step.bootstrap_status_sampled = Some(pane_id);
                }
                BootstrapCaptureStage::PendingEscape => {
                    capture.recovered.pending_escape = join_tmux_command_output(&output);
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
            self.expected_replies
                .push_front(ExpectedTmuxReply::Bootstrap(capture));
        } else if (line_flags_unavailable || mode_unavailable)
            && self.topology.pane(pane_id).is_some()
        {
            if line_flags_unavailable {
                self.capture_line_flags_supported = Some(false);
            }
            self.capture_mode_unavailable |= mode_unavailable;
            step.bootstrap_retries.push(TmuxBootstrapRequest {
                pane_id,
                line_flags: self.capture_line_flags_supported != Some(false),
                sample_terminal_state: self.topology.bootstrap_samples_terminal_state(),
                geometry_retried: capture.geometry_retried,
            });
        } else if self.topology.pane(pane_id).is_some() {
            // A parse error can abort the rest of the batch.
            if capture.line_flags && status == CommandStatus::Success {
                self.capture_line_flags_supported = Some(true);
            }
            let mut status = status;
            if status == CommandStatus::Success
                && let Some(metadata) = &capture.recovered.metadata
            {
                if self.topology.capture_matches_pane_layout(metadata) {
                    // A layout notification can arrive before the corresponding
                    // inventory. Keep reconciliation at the accepted capture size.
                    step.sync_topology = self.topology.needs_pane_capture_size_update(metadata)
                        && Arc::make_mut(&mut self.topology).update_pane_capture_size(metadata);
                } else if !capture.geometry_retried {
                    step.request_resync = true;
                    self.bootstrap_geometry_retries.insert(pane_id);
                    return true;
                } else {
                    // We still have no layout for these cells. Publish only the
                    // live output buffered during bootstrap.
                    status = CommandStatus::Error;
                }
            }
            step.bootstrap_reply = Some((capture, status, output));
        }
        false
    }

    fn step_pane_resync_reply(
        &mut self,
        step: &mut TmuxControlStep,
        reply: ExpectedTmuxReply,
        status: crate::tmux_control::CommandStatus,
        output: Vec<Vec<u8>>,
    ) {
        use crate::tmux_control::CommandStatus;

        match reply {
            ExpectedTmuxReply::PaneResyncProbe(pane_id) => {
                if let Some(flow) = self.pane_flow.get_mut(&pane_id) {
                    flow.resync_in_flight = false;
                }
                let metadata = (status == CommandStatus::Success && output.len() == 1)
                    .then(|| {
                        crate::tmux_model::parse_pane_capture_metadata(&output[0], pane_id).ok()
                    })
                    .flatten();
                if let Some(metadata) = metadata {
                    self.pending_pane_captures.insert(
                        pane_id,
                        PendingTmuxPaneCapture {
                            metadata: metadata.clone(),
                            output: None,
                            pending_escape: Vec::new(),
                            line_flags: self.capture_line_flags_supported != Some(false),
                            parser_continuation_available: false,
                            failed: false,
                        },
                    );
                    step.pane_resync_probe = Some(metadata);
                } else {
                    self.pending_pane_captures.remove(&pane_id);
                    step.pane_resync_result = Some(TmuxPaneResyncResult::Failure(pane_id));
                }
            }
            ExpectedTmuxReply::PaneResyncContinue(pane_id) => {
                let flow = self.pane_flow.entry(pane_id).or_default();
                flow.pause_requested = false;
                flow.resume_requested = false;
                if status == CommandStatus::Success {
                    flow.is_paused = false;
                } else if let Some(capture) = self.pending_pane_captures.get_mut(&pane_id) {
                    // The capture commands later in this batch will still run.
                    // Reject their snapshot: a failed continue did not establish
                    // a clean boundary with subsequent pane output.
                    capture.failed = true;
                }
            }
            ExpectedTmuxReply::PaneResyncCapture(pane_id) => {
                if let Some(capture) = self.pending_pane_captures.get_mut(&pane_id) {
                    if status == CommandStatus::Success {
                        capture.output = Some(output);
                    } else {
                        capture.failed = true;
                    }
                }
            }
            ExpectedTmuxReply::PaneResyncPendingEscape(pane_id) => {
                if let Some(capture) = self.pending_pane_captures.get_mut(&pane_id)
                    && status == CommandStatus::Success
                {
                    capture.pending_escape = join_tmux_command_output(&output);
                    capture.parser_continuation_available = true;
                }
            }
            ExpectedTmuxReply::PaneResyncVerify(pane_id) => {
                if let Some(flow) = self.pane_flow.get_mut(&pane_id) {
                    flow.resync_in_flight = false;
                }
                let post_metadata = (status == CommandStatus::Success && output.len() == 1)
                    .then(|| {
                        crate::tmux_model::parse_pane_capture_metadata(&output[0], pane_id).ok()
                    })
                    .flatten();
                let capture = self.pending_pane_captures.remove(&pane_id);
                match (capture, post_metadata) {
                    (Some(capture), Some(post_metadata))
                        if !capture.failed
                            && capture.output.is_some()
                            && capture.metadata.capture_basis_matches(&post_metadata) =>
                    {
                        let metadata_ok = match self
                            .topology
                            .pane(post_metadata.pane_id)
                            .map(|pane| pane.matches_capture_metadata(&post_metadata))
                        {
                            Some(true) => true,
                            Some(false) => Arc::make_mut(&mut self.topology)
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
                            step.pane_resync_result = Some(TmuxPaneResyncResult::Failure(pane_id));
                        }
                    }
                    (Some(capture), Some(_)) if !capture.failed && capture.output.is_some() => {
                        step.pane_resync_result = Some(TmuxPaneResyncResult::Raced(pane_id));
                    }
                    _ => step.pane_resync_result = Some(TmuxPaneResyncResult::Failure(pane_id)),
                }
            }
            _ => unreachable!("only pane resync replies reach step_pane_resync_reply"),
        }
    }

    fn step_pane_flow_reply(
        &mut self,
        step: &mut TmuxControlStep,
        reply: ExpectedTmuxReply,
        status: crate::tmux_control::CommandStatus,
        now_ms: u128,
        connection_is_presented: bool,
        active_gateway_path: &[(u64, PaneId)],
    ) {
        use crate::tmux_control::CommandStatus;

        match reply {
            ExpectedTmuxReply::PanePause(pane_id) => {
                let pane_is_presented = Self::tmux_pane_is_presented(
                    self,
                    connection_is_presented,
                    active_gateway_path,
                    pane_id,
                );
                let flow = self.pane_flow.entry(pane_id).or_default();
                flow.pause_requested = false;
                if status == CommandStatus::Error {
                    flow.is_paused = false;
                    if flow.final_resync_requested {
                        flow.final_resync_requested = false;
                        flow.status = TmuxFlowStatus::ResyncFailed;
                        flow.consecutive_resync_failures =
                            flow.consecutive_resync_failures.saturating_add(1);
                        flow.resync_failures = flow.resync_failures.saturating_add(1);
                        let retry_delay =
                            Self::tmux_flow_retry_delay_ms(flow.consecutive_resync_failures);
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
                    if flow.final_resync_requested && pane_is_presented && !flow.resync_requested {
                        step.pane_resync_request = Some(pane_id);
                    }
                }
            }
            ExpectedTmuxReply::PaneContinue(pane_id) => {
                let pane_is_presented = Self::tmux_pane_is_presented(
                    self,
                    connection_is_presented,
                    active_gateway_path,
                    pane_id,
                );
                let flow = self.pane_flow.entry(pane_id).or_default();
                flow.resume_requested = false;
                flow.pause_requested = false;
                if status == CommandStatus::Success {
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
            _ => unreachable!("only pane flow replies reach step_pane_flow_reply"),
        }
    }

    fn step_carrier_reply(
        reply: ExpectedTmuxReply,
        status: crate::tmux_control::CommandStatus,
        output: Vec<Vec<u8>>,
    ) -> TmuxCarrierReply {
        let success = status == crate::tmux_control::CommandStatus::Success;
        match reply {
            ExpectedTmuxReply::CarrierLeaseCreate {
                session_id,
                window_id,
                index,
            } => TmuxCarrierReply::Create(session_id, window_id, index, success),
            ExpectedTmuxReply::CarrierLeaseVerify {
                session_id,
                window_id,
                index,
            } => TmuxCarrierReply::Verify(session_id, window_id, index, success, output),
            ExpectedTmuxReply::CarrierLeaseUnlink {
                session_id,
                window_id,
                index,
            } => TmuxCarrierReply::Unlink(session_id, window_id, index, success),
            ExpectedTmuxReply::CarrierSessionSwitch { session_id } => {
                TmuxCarrierReply::SessionSwitch(session_id, success)
            }
            ExpectedTmuxReply::CarrierLeaseMove {
                session_id,
                window_id,
                old_index,
                new_index,
            } => TmuxCarrierReply::Move(session_id, window_id, old_index, new_index, success),
            ExpectedTmuxReply::CarrierLeaseMoveVerify {
                session_id,
                window_id,
                old_index,
                new_index,
            } => TmuxCarrierReply::MoveVerify(
                session_id, window_id, old_index, new_index, success, output,
            ),
            _ => unreachable!("only carrier replies reach step_carrier_reply"),
        }
    }

    fn step_user_command_reply(
        &mut self,
        step: &mut TmuxControlStep,
        status: crate::tmux_control::CommandStatus,
        description: String,
        output: Vec<Vec<u8>>,
        show_success: bool,
    ) {
        if crate::tmux_prefix::command_may_change_key_configuration(&description)
            && self.inventory_phase == TmuxInventoryPhase::Idle
        {
            if !self.topology.needs_resync() {
                Arc::make_mut(&mut self.topology).mark_resync_required();
            }
            self.inventory_retry_count = 0;
            step.request_resync = true;
        }
        if status == crate::tmux_control::CommandStatus::Error || show_success || !output.is_empty()
        {
            step.user_command_result = Some((status, description, output, show_success));
        }
    }

    fn step_pane_output(
        &mut self,
        step: &mut TmuxControlStep,
        pane_id: PaneId,
        age_ms: Option<u64>,
        bytes: Vec<u8>,
    ) {
        let flow = self.pane_flow.entry(pane_id).or_default();
        if let Some(age_ms) = age_ms {
            flow.last_extended_output_age_ms = Some(age_ms);
        }
        step.pane_output = Some((pane_id, bytes));
    }

    fn step_pane_pause(
        &mut self,
        step: &mut TmuxControlStep,
        pane_id: PaneId,
        connection_is_presented: bool,
        active_gateway_path: &[(u64, PaneId)],
    ) {
        if active_gateway_path.contains(&(self.id, pane_id)) {
            // tmux's control-mode pause notification means bytes for this
            // client were discarded. A pane capture can repair an ordinary
            // terminal, but never a nested control protocol stream.
            step.lost_gateway_carrier = Some(pane_id);
        } else {
            let pane_is_presented = Self::tmux_pane_is_presented(
                self,
                connection_is_presented,
                active_gateway_path,
                pane_id,
            );
            let flow = self.pane_flow.entry(pane_id).or_default();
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

    fn step_pane_continue(
        &mut self,
        step: &mut TmuxControlStep,
        pane_id: PaneId,
        now_ms: u128,
        connection_is_presented: bool,
        active_gateway_path: &[(u64, PaneId)],
    ) {
        let pane_is_presented = Self::tmux_pane_is_presented(
            self,
            connection_is_presented,
            active_gateway_path,
            pane_id,
        );
        let flow = self.pane_flow.entry(pane_id).or_default();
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

    fn step_notification(
        &mut self,
        step: &mut TmuxControlStep,
        name: &[u8],
        arguments: &[u8],
    ) -> Result<()> {
        if matches!(name, b"message" | b"config-error") {
            step.notification_popup = Some((
                name == b"config-error",
                String::from_utf8_lossy(arguments).into_owned(),
            ));
            return Ok(());
        }
        let inventory_phase = self.inventory_phase;
        let outcome = if let Some(outcome) = self.topology.notification_noop_outcome(name) {
            outcome
        } else {
            let previous_panes = self.topology.panes().keys().copied().collect::<Vec<_>>();
            let previous_windows = self.topology.windows().keys().copied().collect::<Vec<_>>();
            let outcome = Arc::make_mut(&mut self.topology).apply_notification(name, arguments)?;
            if outcome == crate::tmux_model::ReconcileOutcome::Applied {
                step.destroyed_gateway_panes.extend(
                    previous_panes
                        .into_iter()
                        .filter(|pane_id| self.topology.pane(*pane_id).is_none()),
                );
                step.destroyed_gateway_windows.extend(
                    previous_windows
                        .into_iter()
                        .filter(|window_id| self.topology.window(*window_id).is_none()),
                );
            }
            outcome
        };
        if inventory_phase == TmuxInventoryPhase::InFlight
            && outcome != crate::tmux_model::ReconcileOutcome::Ignored
        {
            // Even an incrementally applicable notification is newer than some
            // unknown subset of the current multi-command inventory. Do not let
            // that older generation overwrite the applied rename, focus, pane
            // exit, or other topology change.
            self.inventory_invalidated = true;
        }
        if outcome == crate::tmux_model::ReconcileOutcome::ResyncRequired
            && inventory_phase == TmuxInventoryPhase::Idle
        {
            self.inventory_retry_count = 0;
            step.request_resync = true;
        }
        step.sync_topology =
            self.has_inventory && outcome == crate::tmux_model::ReconcileOutcome::Applied;
        step.render_topology = step.sync_topology;
        Ok(())
    }

    fn finalize_step(
        &mut self,
        step: &mut TmuxControlStep,
        had_inventory: bool,
        previous_attached_session: Option<SessionId>,
        previous_location: Option<TmuxLocation>,
        active_gateway_path: &[(u64, PaneId)],
    ) {
        if step.inventory_applied || step.inventory_terminal_failure.is_some() {
            // Drain any invalidated generation first. A recapture needs the
            // layout from its successor, or the last layout after terminal failure.
            for pane_id in std::mem::take(&mut self.bootstrap_geometry_retries) {
                if self.topology.pane(pane_id).is_some() {
                    step.bootstrap_retries.push(TmuxBootstrapRequest {
                        pane_id,
                        line_flags: self.capture_line_flags_supported != Some(false),
                        sample_terminal_state: true,
                        geometry_retried: true,
                    });
                }
            }
        }
        step.location_changed =
            step.sync_topology && previous_location != self.topology.attached_location();
        step.attached_session_changed = had_inventory
            && step.sync_topology
            && previous_attached_session != self.topology.attached_session();
        if step.attached_session_changed {
            // A control client receives pane output only for its attached
            // session. Every pane in the session being entered may therefore
            // have advanced since Lector last observed it. Mark the complete
            // session stale: sync_tmux_panes queues an authoritative capture
            // for its visible panes now and leaves hidden windows to be
            // captured when they are presented.
            let attached_windows = self
                .topology
                .attached_session()
                .and_then(|session_id| self.topology.session(session_id))
                .map(|session| session.windows.values().copied().collect::<BTreeSet<_>>())
                .unwrap_or_default();
            let stale_panes = self
                .topology
                .panes()
                .values()
                .filter(|pane| attached_windows.contains(&pane.window_id))
                .filter(|pane| !active_gateway_path.contains(&(self.id, pane.id)))
                .map(|pane| pane.id)
                .collect::<Vec<_>>();
            for pane_id in stale_panes {
                let flow = self.pane_flow.entry(pane_id).or_default();
                Self::mark_tmux_pane_capture_required(flow);
            }
        }
    }

    pub(super) fn mark_tmux_pane_capture_required(flow: &mut TmuxPaneFlowState) {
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
    pub(super) fn schedule_tmux_pane_recapture(flow: &mut TmuxPaneFlowState, now_ms: u128) {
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

    pub(super) fn tmux_flow_retry_delay_ms(consecutive_failures: u32) -> u128 {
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

    pub(super) fn complete_tmux_pane_resync(flow: &mut TmuxPaneFlowState) {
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

    pub(super) fn tmux_pane_is_presented(
        connection: &TmuxConnectionState,
        connection_is_presented: bool,
        active_gateway_path: &[(u64, PaneId)],
        pane_id: PaneId,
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

    pub(super) fn begin_inventory_attempt(&mut self) -> bool {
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

/// Joins complete one-line tmux commands into a single parsed command
/// sequence. Unlike several newline-delimited commands in one write, this
/// cannot be split across control-client read callbacks between commands.
pub(super) fn join_tmux_command_sequence(commands: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        let command = command.trim_suffix(b"\n");
        debug_assert!(!command.contains(&b'\n'));
        if index != 0 {
            bytes.extend_from_slice(b" ; ");
        }
        bytes.extend_from_slice(command);
    }
    bytes.push(b'\n');
    bytes
}
