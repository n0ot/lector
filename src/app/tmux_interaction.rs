use super::*;

#[derive(Clone, Copy)]
struct TmuxGatewayHop {
    parent_connection_id: u64,
    window_id: crate::tmux_model::WindowId,
    pane_id: crate::tmux_model::PaneId,
}

impl App {
    pub(super) fn cancel_confirmation_for_connections(&mut self, connections: &[u64]) {
        if self
            .pending_confirmation
            .as_ref()
            .is_some_and(|confirmation| connections.contains(&confirmation.connection_id()))
        {
            self.pending_confirmation = None;
        }
    }

    /// Requests lifecycle control for the currently selected tmux connection.
    /// Graceful teardown is ordered by the connection hierarchy. Abandoning a
    /// transport is staged behind the normal confirmation popup.
    pub fn request_tmux_gateway_action(
        &mut self,
        sr: &mut ScreenReader,
        action: crate::tmux_lifecycle::GatewayControlAction,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        let Some(connection_id) = self.active_tmux_connection.filter(|connection_id| {
            self.tmux_connections
                .iter()
                .any(|connection| connection.id == *connection_id)
        }) else {
            return Ok(false);
        };

        self.request_tmux_gateway_action_for(connection_id, sr, action, term_out)
    }

    pub(super) fn request_tmux_gateway_action_for(
        &mut self,
        connection_id: u64,
        sr: &mut ScreenReader,
        action: crate::tmux_lifecycle::GatewayControlAction,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        if !self
            .tmux_connections
            .iter()
            .any(|connection| connection.id == connection_id)
        {
            return Ok(false);
        }

        if action == crate::tmux_lifecycle::GatewayControlAction::GracefulDetach {
            self.begin_graceful_tmux_teardown(connection_id, sr, term_out)?;
            return Ok(true);
        }

        // If a deepest-first cascade is waiting on a descendant, uppercase D
        // must address the connection which is actually stuck, not merely the
        // ancestor row from which the cascade was started.
        let connection_id = self
            .pending_graceful_teardown
            .as_ref()
            .and_then(|pending| pending.awaiting)
            .filter(|awaiting| {
                self.tmux_hierarchy
                    .teardown_order(connection_id)
                    .contains(awaiting)
            })
            .unwrap_or(connection_id);

        let (title, message) = match action {
            crate::tmux_lifecycle::GatewayControlAction::ForceAbandon => (
                "expose raw tmux transport",
                format!(
                    "Send Control-backslash to the transport for tmux connection {connection_id}? If it does not exit within {TMUX_FORCE_ABANDON_GRACE_MS} milliseconds, Lector will stop interpreting that transport as tmux control and expose its raw channel."
                ),
            ),
            crate::tmux_lifecycle::GatewayControlAction::GracefulDetach => unreachable!(),
        };
        self.pending_confirmation =
            Some(PendingConfirmation::Gateway(PendingGatewayConfirmation {
                connection_id,
                action,
            }));
        self.show_popup_confirmation(sr, title, &message, term_out)?;
        Ok(true)
    }

    pub(super) fn accept_gateway_confirmation(
        &mut self,
        confirmation: PendingGatewayConfirmation,
    ) -> Result<bool> {
        if !self.tmux_hierarchy.contains(confirmation.connection_id) {
            return Ok(false);
        }
        self.pending_graceful_teardown = None;
        self.queue_gateway_transport_input(confirmation.connection_id, confirmation.action)?;
        self.pending_force_abandon = Some(PendingForceAbandon {
            connection_id: confirmation.connection_id,
            deadline_ms: self
                .clock
                .now_ms()
                .saturating_add(TMUX_FORCE_ABANDON_GRACE_MS),
        });
        self.log_event(&format!(
            "armed tmux raw-transport fallback for connection {}",
            confirmation.connection_id
        ));
        Ok(true)
    }

    pub(super) fn begin_graceful_tmux_teardown(
        &mut self,
        connection_id: u64,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let remaining = self.tmux_hierarchy.teardown_order(connection_id).into();
        self.pending_force_abandon = None;
        self.pending_graceful_teardown = Some(PendingGracefulTeardown {
            remaining,
            awaiting: None,
            awaiting_deadline_ms: None,
            mode: GracefulTeardownMode::Interactive,
        });
        self.advance_graceful_tmux_teardown(sr, term_out)
    }

    /// Begin a bounded graceful-detach attempt for every known tmux control
    /// connection. Descendants are always attempted before their ancestors.
    pub fn begin_tmux_shutdown(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        self.pending_force_abandon = None;
        self.pending_confirmation = None;
        self.pending_graceful_teardown = Some(PendingGracefulTeardown {
            remaining: self.tmux_hierarchy.all_teardown_order().into(),
            awaiting: None,
            awaiting_deadline_ms: None,
            mode: GracefulTeardownMode::Shutdown,
        });
        self.advance_graceful_tmux_teardown(sr, term_out)
    }

    /// Whether process shutdown still has a graceful tmux attempt in flight.
    #[must_use]
    pub fn tmux_shutdown_pending(&self) -> bool {
        self.pending_graceful_teardown
            .as_ref()
            .is_some_and(|pending| pending.mode == GracefulTeardownMode::Shutdown)
    }

    /// Time until the current shutdown detach attempt should be skipped.
    #[must_use]
    pub fn tmux_shutdown_timeout(&self) -> Option<time::Duration> {
        let deadline_ms = self
            .pending_graceful_teardown
            .as_ref()
            .filter(|pending| pending.mode == GracefulTeardownMode::Shutdown)?
            .awaiting_deadline_ms?;
        Some(time::Duration::from_millis(
            deadline_ms
                .saturating_sub(self.clock.now_ms())
                .try_into()
                .unwrap_or(u64::MAX),
        ))
    }

    /// Advance only the tmux shutdown state and write its queued control
    /// commands. Ordinary terminal input and view timers are intentionally not
    /// serviced once process shutdown has begun.
    pub fn handle_tmux_shutdown_tick(
        &mut self,
        sr: &mut ScreenReader,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        self.advance_graceful_tmux_teardown(sr, term_out)?;
        if let Some(connection_id) = self.tmux_gateway.active_connection() {
            self.drain_tmux_commands_for(connection_id, pty_out)?;
        }
        if let Some(pending) = self.pending_graceful_teardown.as_mut().filter(|pending| {
            pending.mode == GracefulTeardownMode::Shutdown
                && pending.awaiting.is_some()
                && pending.awaiting_deadline_ms.is_none()
        }) {
            pending.awaiting_deadline_ms = Some(
                self.clock
                    .now_ms()
                    .saturating_add(TMUX_SHUTDOWN_DETACH_TIMEOUT_MS),
            );
        }
        Ok(())
    }

    pub(super) fn advance_graceful_tmux_teardown(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        loop {
            let now_ms = self.clock.now_ms();
            let awaiting = self
                .pending_graceful_teardown
                .as_ref()
                .and_then(|pending| pending.awaiting);
            if let Some(connection_id) = awaiting
                && self.tmux_hierarchy.contains(connection_id)
            {
                let timed_out = self
                    .pending_graceful_teardown
                    .as_ref()
                    .and_then(|pending| pending.awaiting_deadline_ms)
                    .is_some_and(|deadline| now_ms >= deadline);
                if !timed_out {
                    return Ok(());
                }
                self.log_event(&format!(
                    "tmux connection {connection_id} did not detach within {TMUX_SHUTDOWN_DETACH_TIMEOUT_MS} milliseconds; trying its ancestor"
                ));
            }
            if let Some(pending) = self.pending_graceful_teardown.as_mut() {
                pending.awaiting = None;
                pending.awaiting_deadline_ms = None;
            }

            let next = loop {
                let Some(pending) = self.pending_graceful_teardown.as_mut() else {
                    return Ok(());
                };
                let Some(connection_id) = pending.remaining.pop_front() else {
                    self.pending_graceful_teardown = None;
                    self.log_event("completed graceful tmux connection teardown attempts");
                    return Ok(());
                };
                if self.tmux_hierarchy.contains(connection_id) {
                    break connection_id;
                }
            };

            let mode = self
                .pending_graceful_teardown
                .as_ref()
                .map(|pending| pending.mode)
                .expect("graceful teardown exists while selecting its next connection");
            if self.queue_accessible_tmux_detach(next, sr, term_out)? {
                if let Some(pending) = self.pending_graceful_teardown.as_mut() {
                    pending.awaiting = Some(next);
                    pending.awaiting_deadline_ms = None;
                }
                self.log_event(&format!(
                    "requested graceful tmux detach for connection {next}"
                ));
                return Ok(());
            }

            if mode == GracefulTeardownMode::Interactive {
                self.pending_graceful_teardown = None;
                return Ok(());
            }
            self.log_event(&format!(
                "tmux connection {next} is inaccessible during shutdown; trying its ancestor"
            ));
        }
    }

    fn queue_accessible_tmux_detach(
        &mut self,
        connection_id: u64,
        _sr: &mut ScreenReader,
        _term_out: &mut dyn Write,
    ) -> Result<bool> {
        // Once this client is selected for teardown, older view, input, and
        // recovery work on the same control channel is obsolete. In
        // particular, a carrier resumed for a descendant must not put a pane
        // recapture ahead of its own eventual detach.
        self.pending_tmux_commands
            .retain(|command| command.connection_id != connection_id);
        // A nested control stream is carried as pane output by every ancestor.
        // The connection chooser can cover those panes long enough for tmux's
        // pause-after flow control to stop delivery. Resume the route from the
        // outside in so the child's `%exit` reaches Lector and the graceful
        // cascade can advance to its parent.
        if !self.queue_tmux_gateway_path_resumes(connection_id) {
            return Ok(false);
        }

        // The selected Lector connection already identifies one control-mode
        // client. An unqualified command on that channel detaches that client;
        // retargeting by a client name from another server is both redundant
        // and can make tmux report that the client does not exist.
        // This detach is already owned by the lifecycle cascade. Do not send
        // it back through the user-command guard, which quite deliberately
        // rejects a raw detach while descendants are still registered (the
        // shutdown timeout path may be moving on from an unresponsive child).
        self.pending_tmux_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: b"detach-client\n".to_vec(),
            expected_replies: vec![ExpectedTmuxReply::UserCommand {
                description: "detach-client".to_owned(),
                show_success: false,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
        Ok(true)
    }

    fn tmux_gateway_path(&self, connection_id: u64) -> Option<Vec<TmuxGatewayHop>> {
        let mut gateway_path = Vec::new();
        let mut routed_connection_id = connection_id;
        for _ in 0..=64 {
            match self.tmux_hierarchy.origin(routed_connection_id) {
                Some(GatewayOrigin::Direct) => break,
                Some(GatewayOrigin::Pane {
                    parent_connection_id,
                    session_id: _,
                    window_id,
                    pane_id,
                }) => {
                    gateway_path.push(TmuxGatewayHop {
                        parent_connection_id,
                        window_id: crate::tmux_model::WindowId(window_id),
                        pane_id: crate::tmux_model::PaneId(pane_id),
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
    pub(super) fn live_tmux_gateway_carriers(&self) -> Vec<(u64, crate::tmux_model::PaneId)> {
        self.tmux_connections
            .iter()
            .filter_map(
                |connection| match self.tmux_hierarchy.origin(connection.id) {
                    Some(GatewayOrigin::Pane {
                        parent_connection_id,
                        pane_id,
                        ..
                    }) => Some((parent_connection_id, crate::tmux_model::PaneId(pane_id))),
                    _ => None,
                },
            )
            .collect()
    }

    pub(super) fn is_live_tmux_gateway_carrier(
        &self,
        parent_connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
    ) -> bool {
        self.tmux_connections.iter().any(|connection| {
            matches!(
                self.tmux_hierarchy.origin(connection.id),
                Some(GatewayOrigin::Pane {
                    parent_connection_id: candidate_parent,
                    pane_id: candidate_pane,
                    ..
                }) if candidate_parent == parent_connection_id && candidate_pane == pane_id.0
            )
        })
    }

    pub(super) fn live_tmux_gateway_windows(
        &self,
        parent_connection_id: u64,
    ) -> BTreeSet<crate::tmux_model::WindowId> {
        self.tmux_connections
            .iter()
            .filter_map(
                |connection| match self.tmux_hierarchy.origin(connection.id) {
                    Some(GatewayOrigin::Pane {
                        parent_connection_id: candidate_parent,
                        window_id,
                        ..
                    }) if candidate_parent == parent_connection_id => {
                        Some(crate::tmux_model::WindowId(window_id))
                    }
                    _ => None,
                },
            )
            .collect()
    }

    pub(super) fn classify_tmux_session_change(
        &self,
        connection_id: u64,
        command: &str,
    ) -> TmuxSessionChange {
        if self.live_tmux_gateway_windows(connection_id).is_empty() {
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
        let Some(connection) = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
        else {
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
            .map(crate::tmux_model::SessionId)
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

    /// Queue a client session change only after every live nested carrier
    /// window has a verified winlink in the destination session. The switch
    /// itself is gated behind those replies, so a collision or stale topology
    /// cannot silently strand a nested control stream.
    pub(super) fn queue_tmux_session_switch(
        &mut self,
        connection_id: u64,
        destination_session_id: crate::tmux_model::SessionId,
        following_commands: Vec<String>,
    ) -> bool {
        self.queue_tmux_session_switch_to(
            connection_id,
            destination_session_id,
            following_commands,
            None,
        )
    }

    pub(super) fn queue_tmux_session_switch_to(
        &mut self,
        connection_id: u64,
        destination_session_id: crate::tmux_model::SessionId,
        following_commands: Vec<String>,
        pane_visit: Option<TmuxPaneVisit>,
    ) -> bool {
        let destination_exists = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .is_some_and(|connection| {
                connection
                    .topology
                    .session(destination_session_id)
                    .is_some()
            });
        if !destination_exists
            || self
                .pending_tmux_session_switches
                .contains_key(&connection_id)
            || self
                .tmux_carrier_leases
                .values()
                .any(|lease| lease.parent_connection_id == connection_id && !lease.verified)
        {
            return false;
        }
        self.pending_tmux_session_switches.insert(
            connection_id,
            PendingTmuxSessionSwitch {
                destination_session_id,
                following_commands,
                pane_visit,
                rejected_indices: BTreeSet::new(),
                stage: TmuxSessionSwitchStage::Planning,
            },
        );
        self.advance_tmux_session_switch(connection_id)
    }

    fn advance_tmux_session_switch(&mut self, connection_id: u64) -> bool {
        let Some(pending) = self.pending_tmux_session_switches.get(&connection_id) else {
            return false;
        };
        if pending.stage != TmuxSessionSwitchStage::Planning {
            return true;
        }
        let destination_session_id = pending.destination_session_id;
        let pane_visit = pending.pane_visit;
        if let Some(visit) = pane_visit
            && !self.pending_tmux_pane_visit_is_current(visit)
        {
            self.cancel_planned_tmux_session_switch(connection_id);
            return false;
        }
        let carrier_windows = self.live_tmux_gateway_windows(connection_id);
        let Some(connection) = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
        else {
            self.pending_tmux_session_switches.remove(&connection_id);
            return false;
        };
        let Some(destination) = connection.topology.session(destination_session_id) else {
            self.pending_tmux_session_switches.remove(&connection_id);
            return false;
        };

        if let Some(window_id) = carrier_windows.iter().copied().find(|window_id| {
            !destination
                .windows
                .values()
                .any(|candidate| candidate == window_id)
        }) {
            let pending = self
                .pending_tmux_session_switches
                .get(&connection_id)
                .expect("session switch remains pending while choosing carrier index");
            let leased_indices = self
                .tmux_carrier_leases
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
                self.log_event(&format!(
                    "tmux carrier index band exhausted connection={connection_id} session=${}",
                    destination_session_id.0
                ));
                self.pending_tmux_session_switches.remove(&connection_id);
                return false;
            };
            self.pending_tmux_session_switches
                .get_mut(&connection_id)
                .expect("session switch remains pending while linking carrier")
                .stage = TmuxSessionSwitchStage::Creating { window_id, index };
            self.pending_tmux_commands.push_back(PendingTmuxCommand {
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
            self.finish_tmux_session_switch(connection_id);
            return true;
        }
        self.pending_tmux_session_switches
            .get_mut(&connection_id)
            .expect("session switch remains pending before switch-client")
            .stage = TmuxSessionSwitchStage::Switching {
            source_session_id,
            command_succeeded: false,
            notification_observed: source_session_id == Some(destination_session_id),
        };
        if let Some(visit) = pane_visit {
            self.pending_tmux_commands.push_back(visit.command());
            return true;
        }
        self.pending_tmux_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: format!("switch-client -t ${}\n", destination_session_id.0).into_bytes(),
            expected_replies: vec![ExpectedTmuxReply::CarrierSessionSwitch {
                session_id: destination_session_id,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
        true
    }

    pub(super) fn cancel_planned_tmux_session_switch(&mut self, connection_id: u64) {
        self.pending_tmux_session_switches.remove(&connection_id);
        if let Some(session_id) = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .and_then(|connection| connection.topology.attached_session())
        {
            self.queue_obsolete_tmux_carrier_unlinks(connection_id, session_id);
        }
    }

    fn finish_tmux_session_switch(&mut self, connection_id: u64) {
        let Some(pending) = self.pending_tmux_session_switches.remove(&connection_id) else {
            return;
        };
        for command in pending.following_commands {
            self.pending_tmux_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: format!("{command}\n").into_bytes(),
                expected_replies: vec![ExpectedTmuxReply::Ignored],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        self.queue_obsolete_tmux_carrier_unlinks(connection_id, pending.destination_session_id);
    }

    pub(super) fn queue_obsolete_tmux_carrier_unlinks(
        &mut self,
        parent_connection_id: u64,
        retained_session_id: crate::tmux_model::SessionId,
    ) {
        let live_windows = self.live_tmux_gateway_windows(parent_connection_id);
        let obsolete = self
            .tmux_carrier_leases
            .values()
            .copied()
            .filter(|lease| {
                lease.parent_connection_id == parent_connection_id
                    && (lease.session_id != retained_session_id
                        || !live_windows.contains(&lease.window_id))
            })
            .collect::<Vec<_>>();
        for lease in obsolete {
            self.queue_tmux_carrier_unlink(lease);
        }
    }

    fn queue_tmux_carrier_unlink(&mut self, lease: TmuxCarrierLease) {
        self.pending_tmux_commands.push_back(PendingTmuxCommand {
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

    pub(super) fn handle_tmux_carrier_lease_create_reply(
        &mut self,
        connection_id: u64,
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        index: u32,
        success: bool,
    ) {
        let expected_stage = TmuxSessionSwitchStage::Creating { window_id, index };
        let Some(pending) = self.pending_tmux_session_switches.get_mut(&connection_id) else {
            return;
        };
        if pending.destination_session_id != session_id || pending.stage != expected_stage {
            return;
        }
        if !success {
            pending.rejected_indices.insert(index);
            pending.stage = TmuxSessionSwitchStage::Planning;
            self.advance_tmux_session_switch(connection_id);
            return;
        }

        let lease = TmuxCarrierLease {
            parent_connection_id: connection_id,
            session_id,
            window_id,
            index,
            verified: false,
        };
        self.tmux_carrier_leases
            .insert((connection_id, session_id, window_id), lease);
        self.pending_tmux_session_switches
            .get_mut(&connection_id)
            .expect("carrier session switch remains pending after link success")
            .stage = TmuxSessionSwitchStage::Verifying { window_id, index };
        self.pending_tmux_commands.push_back(PendingTmuxCommand {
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

    pub(super) fn handle_tmux_carrier_lease_verify_reply(
        &mut self,
        connection_id: u64,
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        index: u32,
        success: bool,
        output: &[Vec<u8>],
    ) {
        let expected_stage = TmuxSessionSwitchStage::Verifying { window_id, index };
        let stage_matches = self
            .pending_tmux_session_switches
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
            self.log_event(&format!(
                "tmux carrier verification failed connection={connection_id} session=${} window=@{} index={index}",
                session_id.0, window_id.0
            ));
            self.pending_tmux_session_switches.remove(&connection_id);
            if let Some(lease) = self.tmux_carrier_leases.get(&key).copied() {
                self.queue_tmux_carrier_unlink(lease);
            }
            self.queue_tmux_inventory(connection_id);
            return;
        }
        let topology_updated = self
            .tmux_connections
            .iter_mut()
            .find(|connection| connection.id == connection_id)
            .is_some_and(|connection| {
                connection
                    .topology
                    .mark_internal_window_link(session_id, index, window_id)
                    .is_ok()
            });
        if !topology_updated {
            self.pending_tmux_session_switches.remove(&connection_id);
            if let Some(lease) = self.tmux_carrier_leases.get(&key).copied() {
                self.queue_tmux_carrier_unlink(lease);
            }
            self.queue_tmux_inventory(connection_id);
            return;
        }
        if let Some(lease) = self.tmux_carrier_leases.get_mut(&key) {
            lease.verified = true;
        }
        self.pending_tmux_session_switches
            .get_mut(&connection_id)
            .expect("carrier session switch remains pending after verification")
            .stage = TmuxSessionSwitchStage::Planning;
        self.advance_tmux_session_switch(connection_id);
    }

    pub(super) fn handle_tmux_carrier_session_switch_reply(
        &mut self,
        connection_id: u64,
        session_id: crate::tmux_model::SessionId,
        success: bool,
    ) {
        let mut finish = false;
        let mut failed_source = None;
        let Some(pending) = self.pending_tmux_session_switches.get_mut(&connection_id) else {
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
            self.finish_tmux_session_switch(connection_id);
        } else if let Some(source_session_id) = failed_source {
            self.pending_tmux_session_switches.remove(&connection_id);
            self.queue_obsolete_tmux_carrier_unlinks(connection_id, source_session_id);
        } else if !success {
            self.pending_tmux_session_switches.remove(&connection_id);
        }
    }

    pub(super) fn observe_tmux_carrier_session_change(
        &mut self,
        connection_id: u64,
        session_id: crate::tmux_model::SessionId,
    ) {
        let mut finish = false;
        if let Some(pending) = self.pending_tmux_session_switches.get_mut(&connection_id)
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
            self.finish_tmux_session_switch(connection_id);
        }
    }

    pub(super) fn handle_tmux_carrier_unlink_reply(
        &mut self,
        connection_id: u64,
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        index: u32,
        success: bool,
    ) {
        let key = (connection_id, session_id, window_id);
        if !self
            .tmux_carrier_leases
            .get(&key)
            .is_some_and(|lease| lease.index == index)
        {
            return;
        }
        if !success {
            self.queue_tmux_inventory(connection_id);
            return;
        }
        self.tmux_carrier_leases.remove(&key);
        if let Some(connection) = self
            .tmux_connections
            .iter_mut()
            .find(|connection| connection.id == connection_id)
        {
            connection
                .topology
                .forget_internal_window_link(session_id, index, window_id);
        }
        self.rejected_tmux_carrier_indices.remove(&key);
    }

    /// Reconcile lease identity by stable @window ID after every complete
    /// inventory. In particular, `renumber-windows on` may move a high carrier
    /// winlink to a low index when some unrelated window closes. The window
    /// and pane models remain the same; only the owned alias is moved back to
    /// the reserved band.
    pub(super) fn reconcile_tmux_carrier_leases(&mut self, connection_id: u64) {
        let leases = self
            .tmux_carrier_leases
            .values()
            .copied()
            .filter(|lease| lease.parent_connection_id == connection_id)
            .collect::<Vec<_>>();
        let mut repair_attached_session = None;
        for lease in leases {
            let key = (connection_id, lease.session_id, lease.window_id);
            let (actual_index, attached_session_id) = self
                .tmux_connections
                .iter()
                .find(|connection| connection.id == connection_id)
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
                self.tmux_carrier_leases.remove(&key);
                self.rejected_tmux_carrier_indices.remove(&key);
                if let Some(connection) = self
                    .tmux_connections
                    .iter_mut()
                    .find(|connection| connection.id == connection_id)
                {
                    connection.topology.forget_internal_window_link(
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

            if let Some(connection) = self
                .tmux_connections
                .iter_mut()
                .find(|connection| connection.id == connection_id)
            {
                if actual_index != lease.index {
                    connection.topology.forget_internal_window_link(
                        lease.session_id,
                        lease.index,
                        lease.window_id,
                    );
                }
                let _ = connection.topology.mark_internal_window_link(
                    lease.session_id,
                    actual_index,
                    lease.window_id,
                );
            }
            if let Some(current) = self.tmux_carrier_leases.get_mut(&key) {
                current.index = actual_index;
                // A complete inventory is an authoritative stable-ID
                // verification even if an earlier move reply was lost or
                // ambiguous.
                current.verified = true;
            }
            if !(TMUX_CARRIER_INDEX_BASE..=TMUX_CARRIER_INDEX_LIMIT).contains(&actual_index)
                && lease.verified
                && !self
                    .pending_tmux_session_switches
                    .contains_key(&connection_id)
            {
                self.queue_tmux_carrier_relocation(connection_id, key, actual_index);
            }
        }
        if let Some(session_id) = repair_attached_session
            && !self
                .pending_tmux_session_switches
                .contains_key(&connection_id)
        {
            self.queue_tmux_session_switch(connection_id, session_id, Vec::new());
        }
    }

    fn queue_tmux_carrier_relocation(
        &mut self,
        connection_id: u64,
        key: (
            u64,
            crate::tmux_model::SessionId,
            crate::tmux_model::WindowId,
        ),
        old_index: u32,
    ) {
        let (_, session_id, window_id) = key;
        let Some(session) = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .and_then(|connection| connection.topology.session(session_id))
        else {
            return;
        };
        let rejected = self
            .rejected_tmux_carrier_indices
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let Some(new_index) = (TMUX_CARRIER_INDEX_BASE..=TMUX_CARRIER_INDEX_LIMIT)
            .find(|index| !session.windows.contains_key(index) && !rejected.contains(index))
        else {
            self.log_event(&format!(
                "tmux carrier relocation band exhausted connection={connection_id} session=${} window=@{}",
                session_id.0, window_id.0
            ));
            return;
        };
        if let Some(lease) = self.tmux_carrier_leases.get_mut(&key) {
            lease.verified = false;
        }
        self.pending_tmux_commands.push_back(PendingTmuxCommand {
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

    pub(super) fn handle_tmux_carrier_move_reply(
        &mut self,
        connection_id: u64,
        session_id: crate::tmux_model::SessionId,
        window_id: crate::tmux_model::WindowId,
        old_index: u32,
        new_index: u32,
        success: bool,
    ) {
        let key = (connection_id, session_id, window_id);
        if !success {
            self.rejected_tmux_carrier_indices
                .entry(key)
                .or_default()
                .insert(new_index);
            if let Some(lease) = self.tmux_carrier_leases.get_mut(&key) {
                lease.verified = true;
            }
            self.queue_tmux_inventory(connection_id);
            return;
        }
        self.pending_tmux_commands.push_back(PendingTmuxCommand {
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

    pub(super) fn handle_tmux_carrier_move_verify_reply(
        &mut self,
        connection_id: u64,
        move_target: (
            crate::tmux_model::SessionId,
            crate::tmux_model::WindowId,
            u32,
            u32,
        ),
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
            self.rejected_tmux_carrier_indices
                .entry(key)
                .or_default()
                .insert(new_index);
            self.queue_tmux_inventory(connection_id);
            return;
        }
        if let Some(connection) = self
            .tmux_connections
            .iter_mut()
            .find(|connection| connection.id == connection_id)
        {
            connection
                .topology
                .forget_internal_window_link(session_id, old_index, window_id);
            let _ = connection
                .topology
                .mark_internal_window_link(session_id, new_index, window_id);
        }
        if let Some(lease) = self.tmux_carrier_leases.get_mut(&key) {
            lease.index = new_index;
            lease.verified = true;
        }
        self.rejected_tmux_carrier_indices.remove(&key);
    }

    /// Queue the transport route to a connection before restoring that
    /// connection's own last user-visible tmux location. Routing an inner
    /// connection through an ancestor must not replace the ancestor's memory.
    pub(super) fn queue_tmux_connection_activation(&mut self, connection_id: u64) -> bool {
        if !self.remember_tmux_gateway_parent_locations(connection_id) {
            return false;
        }
        if !self.queue_tmux_gateway_path_resumes(connection_id) {
            return false;
        }
        self.queue_preferred_tmux_location(connection_id);
        true
    }

    pub(super) fn remember_tmux_gateway_parent_locations(&mut self, connection_id: u64) -> bool {
        let Some(gateway_path) = self.tmux_gateway_path(connection_id) else {
            return false;
        };
        for hop in &gateway_path {
            if let Some(connection) = self
                .tmux_connections
                .iter_mut()
                .find(|connection| connection.id == hop.parent_connection_id)
                && connection.preferred_location.is_none()
            {
                connection.preferred_location = connection.topology.attached_location();
            }
        }
        true
    }

    fn queue_preferred_tmux_location(&mut self, connection_id: u64) {
        let plan = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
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
            .unwrap_or_else(|| (crate::tmux_model::SessionId(u64::MAX), false, Vec::new()));
        let (session_id, switch_session, commands) = plan;
        if switch_session {
            self.queue_tmux_session_switch(connection_id, session_id, commands);
            return;
        }
        for command in commands {
            self.pending_tmux_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: format!("{command}\n").into_bytes(),
                expected_replies: vec![ExpectedTmuxReply::Ignored],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
    }

    pub(super) fn tmux_gateway_path_is_reachable(&self, connection_id: u64) -> bool {
        self.tmux_gateway_path(connection_id).is_some_and(|path| {
            path.iter().all(|hop| {
                self.tmux_connections
                    .iter()
                    .find(|connection| connection.id == hop.parent_connection_id)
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

    pub(super) fn queue_tmux_gateway_path_resumes(&mut self, connection_id: u64) -> bool {
        let Some(gateway_path) = self
            .tmux_gateway_path(connection_id)
            .filter(|_| self.tmux_gateway_path_is_reachable(connection_id))
        else {
            return false;
        };
        for hop in &gateway_path {
            let mut canceled_pause = false;
            self.pending_tmux_commands.retain(|command| {
                let is_unsent_pause = command.connection_id == hop.parent_connection_id
                    && command.expected_replies.iter().any(|reply| {
                        matches!(reply, ExpectedTmuxReply::PanePause(pane_id) if *pane_id == hop.pane_id)
                    });
                canceled_pause |= is_unsent_pause;
                !is_unsent_pause
            });
            if canceled_pause
                && let Some(flow) = self
                    .tmux_connections
                    .iter_mut()
                    .find(|connection| connection.id == hop.parent_connection_id)
                    .and_then(|connection| connection.pane_flow.get_mut(&hop.pane_id))
            {
                flow.pause_requested = false;
            }
        }
        for hop in gateway_path {
            let parent_connection_id = hop.parent_connection_id;
            let pane_id = hop.pane_id;
            let needs_continue = self
                .tmux_connections
                .iter_mut()
                .find(|connection| connection.id == parent_connection_id)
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
            self.pending_tmux_commands.push_back(PendingTmuxCommand {
                connection_id: parent_connection_id,
                bytes: crate::tmux_input::continue_pane_command(pane_id),
                expected_replies: vec![ExpectedTmuxReply::PaneContinue(pane_id)],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        true
    }

    pub(super) fn queue_gateway_transport_input(
        &mut self,
        connection_id: u64,
        action: crate::tmux_lifecycle::GatewayControlAction,
    ) -> Result<()> {
        let bytes = action
            .transport_bytes()
            .context("graceful detach is a tmux command, not transport input")?;
        match self.tmux_hierarchy.origin(connection_id) {
            Some(GatewayOrigin::Direct) => {
                self.pending_direct_gateway_input
                    .push_back(PendingDirectGatewayInput {
                        connection_id,
                        bytes: bytes.to_vec(),
                    });
                Ok(())
            }
            Some(GatewayOrigin::Pane {
                parent_connection_id,
                pane_id,
                ..
            }) => self.queue_tmux_input(
                parent_connection_id,
                crate::tmux_model::PaneId(pane_id),
                bytes,
            ),
            None => Ok(()),
        }
    }

    fn tmux_connection_items(&self) -> Vec<views::TmuxConnectionItem> {
        self.tmux_connections
            .iter()
            .map(|connection| views::TmuxConnectionItem {
                connection_id: connection.id,
                label: connection.topology.label().to_owned(),
                host: connection.topology.host().map(str::to_owned),
            })
            .collect()
    }

    pub(super) fn sync_tmux_connection_chooser(&mut self) -> bool {
        let items = self.tmux_connection_items();
        let active_connection = self.active_tmux_connection;
        let Some(chooser) = self.view_stack.active_tmux_connection_chooser_mut() else {
            return false;
        };
        chooser.sync(items, active_connection);
        true
    }

    fn active_visible_tmux_snapshot(&mut self) -> Option<(u64, crate::tmux_model::TmuxTopology)> {
        let connection_id = self
            .view_stack
            .active_tmux_connection_mut()
            .filter(|view| view.is_ready() && !view.is_showing_connection_portal())
            .map(|view| view.connection_id())?;
        let topology = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id && connection.has_inventory)?
            .topology
            .clone();
        Some((connection_id, topology))
    }

    pub fn show_tmux_connection_chooser(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        if self.tmux_connections.is_empty() {
            return Ok(false);
        }
        if let Some(connection_id) = self.active_tmux_connection
            && let Some(connection) = self
                .tmux_connections
                .iter_mut()
                .find(|connection| connection.id == connection_id)
        {
            connection.prefix_state = None;
        }
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        let chooser = views::TmuxConnectionChooserView::new(
            rows,
            cols,
            self.tmux_connection_items(),
            self.active_tmux_connection,
        );
        self.handle_view_action(sr, views::ViewAction::Push(Box::new(chooser)), term_out)?;
        Ok(true)
    }

    pub fn show_tmux_connection_rename(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        let Some(connection_id) = self
            .active_visible_tmux_snapshot()
            .map(|(connection_id, _)| connection_id)
        else {
            return Ok(false);
        };
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        self.handle_view_action(
            sr,
            views::ViewAction::Push(Box::new(views::TmuxConnectionRenameView::new(
                rows,
                cols,
                connection_id,
            ))),
            term_out,
        )?;
        Ok(true)
    }

    pub(super) fn handle_tmux_connection_rename(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        label: String,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let label = label.trim();
        let Some(connection) = self
            .tmux_connections
            .iter_mut()
            .find(|connection| connection.id == connection_id)
        else {
            self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
            self.emit_physical_bells(term_out, 1)?;
            return Ok(());
        };
        if let Err(error) = connection.topology.set_label(label) {
            self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
            self.show_popup_error(
                sr,
                "invalid tmux connection label",
                &error.to_string(),
                term_out,
            )?;
            return Ok(());
        }
        self.sync_tmux_panes(connection_id)?;
        self.handle_view_action(sr, views::ViewAction::Pop, term_out)
    }

    pub(super) fn show_tmux_tree_chooser(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        options: crate::tmux_prefix::ChooseTree,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        use crate::tmux_prefix::ChooseTreeLevel;

        let Some((_, topology)) = self
            .active_visible_tmux_snapshot()
            .filter(|(active, _)| *active == connection_id)
        else {
            sr.speak("tmux chooser is unavailable", false)?;
            return Ok(());
        };
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        let create = match options.level {
            ChooseTreeLevel::Sessions => views::TmuxChooserView::sessions,
            ChooseTreeLevel::Windows => views::TmuxChooserView::windows,
            ChooseTreeLevel::Panes => views::TmuxChooserView::panes,
        };
        let mut chooser = create(rows, cols, connection_id, &topology);
        let queries = match chooser.begin_tree_queries(options, &topology) {
            Ok(queries) => queries,
            Err(reason) => {
                return self.show_popup_error(
                    sr,
                    "tmux choose-tree is unavailable",
                    reason,
                    term_out,
                );
            }
        };
        chooser.sync_connection(&topology, self.view_stack.tmux_connection(connection_id));
        let view_id = views::ViewController::model(&mut chooser).view_id();
        self.handle_view_action(sr, views::ViewAction::Push(Box::new(chooser)), term_out)?;
        for (kind, bytes) in queries {
            self.pending_tmux_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes,
                expected_replies: vec![ExpectedTmuxReply::TreeChooser { view_id, kind }],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        Ok(())
    }

    pub(super) fn handle_tmux_tree_reply(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        reply: TmuxTreeReply,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let Some(topology) = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .map(|connection| &connection.topology)
        else {
            return Ok(());
        };
        let mut announcement = None;
        let active_updated =
            self.view_stack
                .update_tmux_choosers(connection_id, |chooser, connection| {
                    if views::ViewController::model(chooser).view_id() != reply.view_id {
                        return false;
                    }
                    announcement = chooser.apply_tree_reply(
                        reply.kind,
                        reply.status,
                        &reply.output,
                        topology,
                        connection,
                    );
                    announcement.is_some()
                });
        if active_updated && let Some(announcement) = announcement {
            self.render_active_view(term_out)?;
            sr.speak(&announcement, false)?;
        }
        Ok(())
    }

    pub fn show_tmux_session_chooser(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        self.show_tmux_chooser(sr, term_out, |rows, cols, connection_id, topology| {
            views::TmuxChooserView::sessions(rows, cols, connection_id, topology)
        })
    }

    pub fn show_tmux_window_chooser(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        self.show_tmux_chooser(sr, term_out, |rows, cols, connection_id, topology| {
            views::TmuxChooserView::windows(rows, cols, connection_id, topology)
        })
    }

    pub fn show_tmux_pane_chooser(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        self.show_tmux_chooser(sr, term_out, |rows, cols, connection_id, topology| {
            views::TmuxChooserView::panes(rows, cols, connection_id, topology)
        })
    }

    fn show_tmux_chooser(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
        create: impl FnOnce(u16, u16, u64, &crate::tmux_model::TmuxTopology) -> views::TmuxChooserView,
    ) -> Result<bool> {
        let Some((connection_id, topology)) = self.active_visible_tmux_snapshot() else {
            return Ok(false);
        };
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        let mut chooser = create(rows, cols, connection_id, &topology);
        chooser.sync_connection(&topology, self.view_stack.tmux_connection(connection_id));
        self.handle_view_action(sr, views::ViewAction::Push(Box::new(chooser)), term_out)?;
        Ok(true)
    }

    pub fn show_tmux_command_prompt(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        let Some((connection_id, _)) = self.active_visible_tmux_snapshot() else {
            return Ok(false);
        };
        let history = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .map(|connection| connection.command_history.clone())
            .unwrap_or_default();
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        self.handle_view_action(
            sr,
            views::ViewAction::Push(Box::new(views::TmuxCommandView::new(
                rows,
                cols,
                connection_id,
                history,
            ))),
            term_out,
        )?;
        Ok(true)
    }

    pub(super) fn handle_tmux_chooser_selection(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        target: views::TmuxChooserTarget,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if let views::TmuxChooserTarget::PendingPane(pane) = target {
            return self.start_pending_tmux_pane_visit(sr, pane, term_out);
        }
        if let views::TmuxChooserTarget::Session(session_id) = target {
            let exists = self
                .tmux_connections
                .iter()
                .find(|connection| connection.id == connection_id)
                .is_some_and(|connection| connection.topology.session(session_id).is_some());
            if !exists {
                self.emit_physical_bells(term_out, 1)?;
                return Ok(());
            }
            self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
            if !self.queue_tmux_session_switch(connection_id, session_id, Vec::new()) {
                self.emit_physical_bells(term_out, 1)?;
            }
            return Ok(());
        }
        if let views::TmuxChooserTarget::WindowPane(window_id, pane_id) = target {
            let destination = self
                .tmux_connections
                .iter()
                .find(|connection| connection.id == connection_id)
                .and_then(|connection| {
                    let topology = &connection.topology;
                    let session = topology.session(topology.attached_session()?)?;
                    (session.windows.values().any(|id| *id == window_id)
                        && topology
                            .pane(pane_id)
                            .is_some_and(|pane| pane.window_id == window_id))
                    .then_some(session.id)
                });
            let Some(session_id) = destination else {
                self.emit_physical_bells(term_out, 1)?;
                return Ok(());
            };
            self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
            // This generated target is constrained to the attached session.
            // tmux can select the window and its pane together by stable ID.
            let description = format!(
                "switch-client -E -t '${}:@{}.%{}'",
                session_id.0, window_id.0, pane_id.0,
            );
            self.pending_tmux_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: format!("{description}\n").into_bytes(),
                expected_replies: vec![ExpectedTmuxReply::UserCommand {
                    description,
                    show_success: false,
                }],
                kind: PendingTmuxCommandKind::Ordinary,
            });
            return Ok(());
        }
        let command = self
            .tmux_connections
            .iter()
            .find(|connection| connection.id == connection_id)
            .and_then(|connection| match target {
                views::TmuxChooserTarget::Session(_)
                | views::TmuxChooserTarget::PendingPane(_)
                | views::TmuxChooserTarget::WindowPane(..) => {
                    unreachable!("handled separately")
                }
                views::TmuxChooserTarget::Window(window_id) => {
                    let session = connection
                        .topology
                        .attached_session()
                        .and_then(|session_id| connection.topology.session(session_id))?;
                    session
                        .windows
                        .values()
                        .any(|candidate| *candidate == window_id)
                        .then(|| format!("select-window -t @{}", window_id.0))
                }
                views::TmuxChooserTarget::Pane(pane_id) => {
                    let window_id = connection
                        .topology
                        .attached_session()
                        .and_then(|session_id| connection.topology.session(session_id))
                        .and_then(|session| session.active_window)?;
                    connection
                        .topology
                        .pane(pane_id)
                        .is_some_and(|pane| pane.window_id == window_id)
                        .then(|| format!("select-pane -t %{}", pane_id.0))
                }
            });
        let Some(command) = command else {
            self.emit_physical_bells(term_out, 1)?;
            return Ok(());
        };
        self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
        self.queue_tmux_user_command(connection_id, &command)
    }

    pub(super) fn handle_tmux_command_submit(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        command: String,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if !self
            .tmux_connections
            .iter()
            .any(|connection| connection.id == connection_id)
        {
            self.emit_physical_bells(term_out, 1)?;
            return Ok(());
        }
        if crate::tmux_prefix::classify_binding(&command).is_err() {
            self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
            self.show_popup_error(
                sr,
                "tmux command rejected",
                "commands cannot contain NUL, carriage return, or newline",
                term_out,
            )?;
            return Ok(());
        }
        if let Some(connection) = self
            .tmux_connections
            .iter_mut()
            .find(|connection| connection.id == connection_id)
            && connection.command_history.last() != Some(&command)
        {
            connection.command_history.push(command.clone());
            const MAX_HISTORY: usize = 100;
            if connection.command_history.len() > MAX_HISTORY {
                let excess = connection.command_history.len() - MAX_HISTORY;
                connection.command_history.drain(..excess);
            }
        }
        let session_change = self.classify_tmux_session_change(connection_id, &command);
        self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
        match session_change {
            TmuxSessionChange::Target(session_id) => {
                if !self.queue_tmux_session_switch(connection_id, session_id, Vec::new()) {
                    self.show_popup_error(
                        sr,
                        "tmux session switch",
                        "another nested-safe session switch or carrier repair is already in progress",
                        term_out,
                    )?;
                }
                Ok(())
            }
            TmuxSessionChange::Detach => {
                self.begin_graceful_tmux_teardown(connection_id, sr, term_out)
            }
            TmuxSessionChange::Unsafe => self.show_popup_error(
                sr,
                "nested tmux transport",
                "this command could move the control client without first linking its nested carrier windows; use Lector's session chooser",
                term_out,
            ),
            TmuxSessionChange::NotApplicable => {
                self.queue_tmux_prompt_command(connection_id, &command)
            }
        }
    }
}
