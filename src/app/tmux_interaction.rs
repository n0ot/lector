use super::*;

impl App {
    /// Requests lifecycle control for the currently selected tmux connection.
    /// Graceful teardown is ordered by the connection hierarchy. Abandoning a
    /// transport is staged behind the normal confirmation popup.
    pub fn request_tmux_gateway_action(
        &mut self,
        sr: &mut ScreenReader,
        action: crate::tmux_lifecycle::GatewayControlAction,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        let Some(connection_id) = self
            .tmux
            .active_connection
            .filter(|connection_id| self.tmux.connections.contains_key(connection_id))
        else {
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
        if !self.tmux.connections.contains_key(&connection_id) {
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
            .tmux
            .pending_graceful_teardown
            .as_ref()
            .and_then(|pending| pending.awaiting)
            .filter(|awaiting| {
                self.tmux
                    .hierarchy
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
        self.tmux.pending_confirmation =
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
        if !self.tmux.hierarchy.contains(confirmation.connection_id) {
            return Ok(false);
        }
        self.tmux.pending_graceful_teardown = None;
        self.queue_gateway_transport_input(confirmation.connection_id, confirmation.action)?;
        self.tmux.pending_force_abandon = Some(PendingForceAbandon {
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
        let remaining = self.tmux.hierarchy.teardown_order(connection_id).into();
        self.tmux.pending_force_abandon = None;
        self.tmux.pending_graceful_teardown = Some(PendingGracefulTeardown {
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
        self.tmux.pending_force_abandon = None;
        self.tmux.pending_confirmation = None;
        self.tmux.pending_graceful_teardown = Some(PendingGracefulTeardown {
            remaining: self.tmux.hierarchy.all_teardown_order().into(),
            awaiting: None,
            awaiting_deadline_ms: None,
            mode: GracefulTeardownMode::Shutdown,
        });
        self.advance_graceful_tmux_teardown(sr, term_out)
    }

    /// Whether process shutdown still has a graceful tmux attempt in flight.
    #[must_use]
    pub fn tmux_shutdown_pending(&self) -> bool {
        self.tmux
            .pending_graceful_teardown
            .as_ref()
            .is_some_and(|pending| pending.mode == GracefulTeardownMode::Shutdown)
    }

    /// Time until the current shutdown detach attempt should be skipped.
    #[must_use]
    pub fn tmux_shutdown_timeout(&self) -> Option<time::Duration> {
        let deadline_ms = self
            .tmux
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
        if let Some(connection_id) = self.tmux.gateway.active_connection() {
            self.drain_tmux_commands_for(connection_id, pty_out)?;
        }
        if let Some(pending) = self
            .tmux
            .pending_graceful_teardown
            .as_mut()
            .filter(|pending| {
                pending.mode == GracefulTeardownMode::Shutdown
                    && pending.awaiting.is_some()
                    && pending.awaiting_deadline_ms.is_none()
            })
        {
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
                .tmux
                .pending_graceful_teardown
                .as_ref()
                .and_then(|pending| pending.awaiting);
            if let Some(connection_id) = awaiting
                && self.tmux.hierarchy.contains(connection_id)
            {
                let timed_out = self
                    .tmux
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
            if let Some(pending) = self.tmux.pending_graceful_teardown.as_mut() {
                pending.awaiting = None;
                pending.awaiting_deadline_ms = None;
            }

            let next = loop {
                let Some(pending) = self.tmux.pending_graceful_teardown.as_mut() else {
                    return Ok(());
                };
                let Some(connection_id) = pending.remaining.pop_front() else {
                    self.tmux.pending_graceful_teardown = None;
                    self.log_event("completed graceful tmux connection teardown attempts");
                    return Ok(());
                };
                if self.tmux.hierarchy.contains(connection_id) {
                    break connection_id;
                }
            };

            let mode = self
                .tmux
                .pending_graceful_teardown
                .as_ref()
                .map(|pending| pending.mode)
                .expect("graceful teardown exists while selecting its next connection");
            if self.queue_accessible_tmux_detach(next, sr, term_out)? {
                if let Some(pending) = self.tmux.pending_graceful_teardown.as_mut() {
                    pending.awaiting = Some(next);
                    pending.awaiting_deadline_ms = None;
                }
                self.log_event(&format!(
                    "requested graceful tmux detach for connection {next}"
                ));
                return Ok(());
            }

            if mode == GracefulTeardownMode::Interactive {
                self.tmux.pending_graceful_teardown = None;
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
        self.tmux
            .pending_commands
            .retain(|command| command.connection_id != connection_id);
        // A nested control stream is carried as pane output by every ancestor.
        // The connection chooser can cover those panes long enough for tmux's
        // pause-after flow control to stop delivery. Resume the route from the
        // outside in so the child's `%exit` reaches Lector and the graceful
        // cascade can advance to its parent.
        if !self.tmux.queue_gateway_path_resumes(connection_id) {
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
        self.tmux.pending_commands.push_back(PendingTmuxCommand {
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
        self.tmux.queue_session_switch_to(
            &mut self.view_stack,
            connection_id,
            destination_session_id,
            following_commands,
            None,
            self.log_enabled,
        )
    }

    /// Queue the transport route to a connection before restoring that
    /// connection's own last user-visible tmux location. Routing an inner
    /// connection through an ancestor must not replace the ancestor's memory.
    pub(super) fn queue_tmux_connection_activation(&mut self, connection_id: u64) -> bool {
        if !self.tmux.remember_gateway_parent_locations(connection_id) {
            return false;
        }
        if !self.tmux.queue_gateway_path_resumes(connection_id) {
            return false;
        }
        self.tmux
            .queue_preferred_location(&mut self.view_stack, connection_id, self.log_enabled);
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
        match self.tmux.hierarchy.origin(connection_id) {
            Some(GatewayOrigin::Direct) => {
                self.tmux
                    .pending_direct_gateway_input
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
            }) => self.tmux.queue_input(
                parent_connection_id,
                crate::tmux_model::PaneId(pane_id),
                bytes,
            ),
            None => Ok(()),
        }
    }

    pub(super) fn sync_tmux_connection_chooser(&mut self) -> bool {
        let items = self.tmux.connection_items();
        let active_connection = self.tmux.active_connection;
        let Some(chooser) = self.view_stack.active_tmux_connection_chooser_mut() else {
            return false;
        };
        chooser.sync(items, active_connection);
        true
    }

    fn active_visible_tmux_snapshot(
        &mut self,
    ) -> Option<(u64, Arc<crate::tmux_model::TmuxTopology>)> {
        let connection_id = self
            .view_stack
            .active_tmux_connection_mut()
            .filter(|view| view.is_ready() && !view.is_showing_connection_portal())
            .map(|view| view.connection_id())?;
        let topology = self
            .tmux
            .connections
            .get(&connection_id)
            .filter(|connection| connection.has_inventory)?
            .topology
            .clone();
        Some((connection_id, topology))
    }

    pub fn show_tmux_connection_chooser(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        if self.tmux.connections.is_empty() {
            return Ok(false);
        }
        if let Some(connection_id) = self.tmux.active_connection
            && let Some(connection) = self.tmux.connections.get_mut(&connection_id)
        {
            connection.prefix_state = None;
        }
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        let chooser = views::TmuxConnectionChooserView::new(
            rows,
            cols,
            self.tmux.connection_items(),
            self.tmux.active_connection,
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
        let Some(connection) = self.tmux.connections.get_mut(&connection_id) else {
            self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
            self.emit_physical_bells(term_out, 1)?;
            return Ok(());
        };
        if let Err(error) = Arc::make_mut(&mut connection.topology).set_label(label) {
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
            self.tmux.pending_commands.push_back(PendingTmuxCommand {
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
            .tmux
            .connections
            .get(&connection_id)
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
            .tmux
            .connections
            .get(&connection_id)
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
                .tmux
                .connections
                .get(&connection_id)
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
                .tmux
                .connections
                .get(&connection_id)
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
            self.tmux.pending_commands.push_back(PendingTmuxCommand {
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
        let command =
            self.tmux
                .connections
                .get(&connection_id)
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
        if !self.tmux.connections.contains_key(&connection_id) {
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
        if let Some(connection) = self.tmux.connections.get_mut(&connection_id)
            && connection.command_history.last() != Some(&command)
        {
            connection.command_history.push(command.clone());
            const MAX_HISTORY: usize = 100;
            if connection.command_history.len() > MAX_HISTORY {
                let excess = connection.command_history.len() - MAX_HISTORY;
                connection.command_history.drain(..excess);
            }
        }
        let session_change = self.tmux.classify_session_change(connection_id, &command);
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

    pub(super) fn queue_tmux_user_command(
        &mut self,
        connection_id: u64,
        command: &str,
    ) -> Result<()> {
        self.queue_tmux_command(connection_id, command, false)
    }

    pub(super) fn queue_tmux_prompt_command(
        &mut self,
        connection_id: u64,
        command: &str,
    ) -> Result<()> {
        self.queue_tmux_command(connection_id, command, true)
    }

    fn queue_tmux_command(
        &mut self,
        connection_id: u64,
        command: &str,
        show_success: bool,
    ) -> Result<()> {
        let _ = crate::tmux_prefix::classify_binding(command)?;
        match self.tmux.classify_session_change(connection_id, command) {
            TmuxSessionChange::Target(session_id) => {
                anyhow::ensure!(
                    self.queue_tmux_session_switch(connection_id, session_id, Vec::new()),
                    "tmux session switch is already in progress"
                );
                return Ok(());
            }
            TmuxSessionChange::Detach | TmuxSessionChange::Unsafe => {
                anyhow::bail!(
                    "tmux session-changing command must use Lector's nested-safe session or detach path"
                );
            }
            TmuxSessionChange::NotApplicable => {}
        }
        let command = command.to_owned();
        let mut bytes = command.as_bytes().to_vec();
        bytes.push(b'\n');
        self.tmux.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes,
            expected_replies: vec![ExpectedTmuxReply::UserCommand {
                description: command,
                show_success,
            }],
            kind: PendingTmuxCommandKind::Ordinary,
        });
        Ok(())
    }
}
