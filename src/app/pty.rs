use super::*;

struct TmuxStepContext<'a> {
    connection_id: u64,
    now_ms: u128,
    connection_is_presented: bool,
    active_gateway_path: &'a [(u64, crate::tmux_model::PaneId)],
}

#[derive(Default)]
struct TmuxStepPresentationState {
    inventory_finished: bool,
    sync_topology: bool,
    capture_changed: bool,
    chooser_updated: bool,
    render_topology: bool,
    announce_tmux_location: bool,
}

impl App {
    /// Starts one transport-neutral bounded PTY-drain presentation
    /// transaction. Every read still mutates its terminal model and publishes
    /// replies/effects immediately; only scene composition is deferred.
    pub fn begin_pty_presentation_batch(&mut self) {
        debug_assert!(self.pending_presentation_batch.is_none());
        self.pending_presentation_batch = Some(PendingPresentationBatch::default());
    }

    /// Drops presentation bookkeeping after a failed PTY drain. Model changes,
    /// replies, and nonvisual effects have already been applied or dispatched.
    /// Physical bells remain transaction-owned and are canceled with the
    /// visual update so a failed drain cannot emit an orphan notification.
    pub fn cancel_pty_presentation_batch(&mut self) {
        if self
            .pending_presentation_batch
            .take()
            .is_some_and(|batch| batch.has_scene_work())
        {
            // The model is now ahead of the physical presentation. Force the
            // next successful scene publication to reconstruct that gap.
            self.scene_renderer.invalidate();
        }
    }

    /// Presents the current authoritative scene exactly once after one bounded
    /// PTY drain. The common root and single-pane cases retain their semantic
    /// operation hints without allocating a pane map. Topology or overlay
    /// transitions supersede stale incremental damage with a full scene.
    pub fn finish_pty_presentation_batch(&mut self, term_out: &mut dyn Write) -> Result<()> {
        let Some(batch) = self.pending_presentation_batch.take() else {
            return Ok(());
        };
        let bell_count = batch.bell_count;
        if batch.authoritative_scene_required {
            return self.render_full_scene(term_out, bell_count);
        }

        let active_tmux_connection = self
            .view_stack
            .active_tmux_connection_mut()
            .map(|view| view.connection_id());
        if active_tmux_connection.is_none() {
            return batch.root_update.map_or(Ok(()), |update| {
                self.render_terminal_update(term_out, bell_count, &update)
            });
        }

        self.render_tmux_batched_updates(term_out, bell_count, batch.pane_updates())
    }

    pub fn flush_application_replies(&mut self, pty_out: &mut dyn Write) -> Result<()> {
        // The child can run before the outer terminal answers Lector's
        // startup probes. Hold its generated replies only while the bounded
        // broker can still learn the exact default colours; otherwise an
        // eager TUI could permanently cache Lector's dark fallback on a light
        // terminal. A completed/expired probe always releases the child.
        let color_probe_pending = self
            .startup_probe_broker
            .as_ref()
            .is_some_and(|broker| broker.color_wait_pending(self.clock.now_ms()));
        let mut replies = self.application_replies.take(ROOT_SOURCE);
        if replies.is_empty() {
            return Ok(());
        }
        if color_probe_pending
            && let Some(offset) =
                crate::terminal_protocol::first_virtual_color_reply_offset(&replies)
        {
            let held = replies.split_off(offset);
            self.application_replies.queue(ROOT_SOURCE, &held);
        }
        if let Some(colors) = self.physical_profile.virtual_terminal_colors() {
            replies = crate::terminal_protocol::rewrite_virtual_color_replies(&replies, colors);
        }
        if replies.is_empty() {
            return Ok(());
        }
        self.log_bytes("virtual terminal replies to app", &replies);
        pty_out
            .write_all(&replies)
            .context("write virtual terminal replies")?;
        pty_out.flush().context("flush virtual terminal replies")
    }

    pub fn handle_pty(
        &mut self,
        sr: &mut ScreenReader,
        buf: &[u8],
        term_out: &mut dyn Write,
    ) -> Result<()> {
        self.log_bytes("pty output from source", buf);
        self.log_latency_stage("source-output-read", || format!("bytes={}", buf.len()));
        let events = self.tmux.gateway.push(buf)?;
        self.tmux
            .sync_root_termination_deadline(|| self.clock.now_ms());
        self.handle_tmux_gateway_events(sr, events, term_out)?;
        self.flush_pending_clipboard_writes(sr, term_out)
    }

    fn handle_tmux_gateway_events(
        &mut self,
        sr: &mut ScreenReader,
        events: impl IntoIterator<Item = crate::tmux_gateway::GatewayEvent>,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let mut coalescer = TmuxGatewayOutputCoalescer::default();
        for event in events {
            let (first, second) = coalescer.route_gateway_event(event);
            if let Some(event) = first {
                self.handle_tmux_gateway_event(sr, event, term_out)?;
            }
            if let Some(event) = second {
                self.handle_tmux_gateway_event(sr, event, term_out)?;
            }
        }
        if let Some(event) = coalescer.finish() {
            self.handle_tmux_gateway_event(sr, event, term_out)?;
        }
        Ok(())
    }

    /// Resolves any active control connection when the root PTY transport
    /// reaches EOF. Calling this repeatedly is deliberately harmless.
    pub fn handle_pty_eof(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let events = self.tmux.gateway.finish_transport();
        self.tmux.termination_deadline_ms = None;
        self.handle_tmux_gateway_events(sr, events, term_out)?;
        self.flush_pending_clipboard_writes(sr, term_out)
    }

    /// Applies one already-routed control event from any independent transport.
    pub fn handle_tmux_gateway_event(
        &mut self,
        sr: &mut ScreenReader,
        event: crate::tmux_gateway::GatewayEvent,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if self.log_enabled {
            let detail = match &event {
                crate::tmux_gateway::GatewayEvent::DirectOutput(bytes) => {
                    format!("direct-output length={}", bytes.len())
                }
                crate::tmux_gateway::GatewayEvent::ConnectionStarted { connection_id } => {
                    format!("connection-started id={connection_id}")
                }
                crate::tmux_gateway::GatewayEvent::Control {
                    connection_id,
                    event,
                } => match event {
                    crate::tmux_control::ControlEvent::Output { pane_id, bytes } => {
                        format!(
                            "control-output connection={connection_id} pane={pane_id} length={}",
                            bytes.len()
                        )
                    }
                    crate::tmux_control::ControlEvent::ExtendedOutput {
                        pane_id,
                        age_ms,
                        bytes,
                        ..
                    } => format!(
                        "extended-output connection={connection_id} pane={pane_id} age_ms={age_ms} length={}",
                        bytes.len()
                    ),
                    crate::tmux_control::ControlEvent::Command { status, output, .. } => format!(
                        "command connection={connection_id} status={status:?} lines={} bytes={}",
                        output.len(),
                        output.iter().map(Vec::len).sum::<usize>()
                    ),
                    other => format!("control connection={connection_id} event={other:?}"),
                },
                crate::tmux_gateway::GatewayEvent::ConnectionEnded { connection_id } => {
                    format!("connection-ended id={connection_id}")
                }
                crate::tmux_gateway::GatewayEvent::ConnectionFailed {
                    connection_id,
                    reason,
                } => format!("connection-failed id={connection_id} reason={reason}"),
            };
            // Per-record output is already represented by the bounded PTY byte
            // log. Avoid a second line for every record during floods.
            if !detail.starts_with("control-output") && !detail.starts_with("extended-output") {
                crate::diagnostics::event("tmux-gateway", "event", &detail);
            }
        }
        match event {
            crate::tmux_gateway::GatewayEvent::DirectOutput(bytes) => {
                self.process_direct_pty_output(sr, &bytes, term_out)
            }
            crate::tmux_gateway::GatewayEvent::ConnectionStarted { connection_id } => {
                self.start_tmux_connection(sr, connection_id, GatewayOrigin::Direct, term_out)
            }
            crate::tmux_gateway::GatewayEvent::Control {
                connection_id,
                event,
            } => self.process_tmux_control(sr, connection_id, event, term_out),
            crate::tmux_gateway::GatewayEvent::ConnectionEnded { connection_id } => {
                self.end_tmux_connection(sr, connection_id, term_out)
            }
            crate::tmux_gateway::GatewayEvent::ConnectionFailed {
                connection_id,
                reason,
            } => self.fail_tmux_connection(sr, connection_id, &reason, term_out),
        }
    }

    fn fail_tmux_connection(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        reason: &crate::tmux_gateway::GatewayFailure,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let Some(origin) = self.tmux.hierarchy.origin(connection_id) else {
            return Ok(());
        };
        let location = match origin {
            GatewayOrigin::Direct => "terminal".to_owned(),
            GatewayOrigin::Pane {
                parent_connection_id,
                pane_id,
                ..
            } => format!("parent tmux connection {parent_connection_id}, pane %{pane_id}"),
        };
        self.end_tmux_connection(sr, connection_id, term_out)?;
        sr.speak(
            &format!("tmux connection {connection_id} {reason}; returned to {location}"),
            true,
        )?;
        Ok(())
    }

    fn process_direct_pty_output(
        &mut self,
        sr: &mut ScreenReader,
        buf: &[u8],
        term_out: &mut dyn Write,
    ) -> Result<()> {
        self.log_bytes("direct terminal output", buf);
        let kitty_keyboard_flags_before = self
            .view_stack
            .root_mut()
            .model()
            .live_screen()
            .kitty_keyboard_flags();
        let mut terminal_update = self
            .view_stack
            .root_mut()
            .model()
            .process_changes_with_batch(buf, true);
        let kitty_keyboard_flags_after = self
            .view_stack
            .root_mut()
            .model()
            .live_screen()
            .kitty_keyboard_flags();
        if kitty_keyboard_flags_before != 0 && kitty_keyboard_flags_after == 0 {
            // The physical terminal may already have encoded one more rapid
            // Ctrl-C under the exiting application's Kitty mode by the time
            // its reset reaches Lector. Keep that stale cycle out of the
            // resumed shell, including when the new press arrives only after
            // the reset was parsed.
            self.kitty_ctrl_c_input_handoff = Some(KittyInputHandoff {
                target: ForwardedInputTarget::RootPty,
                deadline_ms: self
                    .clock
                    .now_ms()
                    .saturating_add(KITTY_CTRL_C_INPUT_HANDOFF_MS),
            });
            self.log_event("arming Ctrl-C input quarantine after Kitty mode reset");
        } else if kitty_keyboard_flags_after != 0
            && self
                .kitty_ctrl_c_input_handoff
                .is_some_and(|handoff| handoff.target == ForwardedInputTarget::RootPty)
        {
            self.kitty_ctrl_c_input_handoff = None;
        }
        let new_replies = &terminal_update.pty_replies;
        if !new_replies.is_empty() {
            self.application_replies.queue(ROOT_SOURCE, new_replies);
        }
        let effect_time = self.clock.now_ms();
        for event in &terminal_update.effects.events {
            match self.terminal_effect_policy.disposition(event) {
                crate::terminal_protocol::EffectDisposition::LocalClipboard => {
                    self.accept_application_clipboard_write(sr, event)?;
                    if let Some(scheduler) = &mut self.output_scheduler {
                        scheduler.enqueue_terminal_effect(ROOT_SOURCE, event.clone(), effect_time);
                    }
                }
                crate::terminal_protocol::EffectDisposition::Model => {
                    if matches!(event, crate::terminal::TerminalEvent::ProgressReport { .. })
                        && let Some(scheduler) = &mut self.output_scheduler
                    {
                        scheduler.enqueue_terminal_effect(ROOT_SOURCE, event.clone(), effect_time);
                    }
                }
                crate::terminal_protocol::EffectDisposition::Internal
                | crate::terminal_protocol::EffectDisposition::Drop => {}
            }
        }
        let announcements = self
            .view_stack
            .root_mut()
            .model()
            .program_status_announcements(&mut terminal_update, false);
        let current = self.view_stack.presented_tmux_connection_mut().is_none();
        Self::announce_program_status(sr, announcements, current)?;
        let output_screen = (
            terminal_update.screen_after,
            terminal_update.screen_before != terminal_update.screen_after,
        );
        let adaptive_quiet_trainable = adaptive_quiet_is_trainable(&terminal_update);
        let bells = terminal_update.effects.bells;
        if let Some(batch) = &mut self.pending_presentation_batch {
            batch.push_root(terminal_update, bells);
        } else {
            self.render_terminal_update(term_out, bells, &terminal_update)?;
        }
        let now_ms = self.clock.now_ms();
        let view_id = self.view_stack.root_mut().model().view_id();
        self.note_accessibility_update(
            AccessibilityContext {
                view_id,
                screen: output_screen.0,
            },
            now_ms,
            output_screen.1,
            adaptive_quiet_trainable,
        );
        Ok(())
    }

    fn announce_program_status(
        sr: &mut ScreenReader,
        announcements: Vec<String>,
        current: bool,
    ) -> Result<()> {
        if !sr.program_status_announcements()
            || (current && sr.terminal_focused() && sr.auto_read_enabled())
        {
            return Ok(());
        }
        for text in announcements {
            sr.speak_program_status(&text)?;
        }
        Ok(())
    }

    fn start_tmux_connection(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        origin: GatewayOrigin,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        self.tmux.pending_confirmation = None;
        if origin == GatewayOrigin::Direct {
            self.application_replies.take(ROOT_SOURCE);
        }
        self.tmux
            .hierarchy
            .insert(connection_id, origin)
            .context("register tmux connection")?;
        if let GatewayOrigin::Pane {
            parent_connection_id,
            pane_id,
            ..
        } = origin
        {
            let portal = self
                .view_stack
                .tmux_connection_mut(parent_connection_id)
                .context("nested tmux parent view is unavailable")?
                .set_pane_portal(crate::tmux_model::PaneId(pane_id), connection_id);
            if let Err(error) = portal {
                self.tmux.hierarchy.remove_connection(connection_id);
                return Err(error).context("create nested tmux pane portal");
            }
        }
        self.tmux.insert_new_connection(connection_id);
        self.tmux.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: TMUX_FLOW_CONTROL_COMMAND.to_vec(),
            expected_replies: vec![ExpectedTmuxReply::FlowControlPolicy],
            kind: PendingTmuxCommandKind::Ordinary,
        });
        self.tmux.pending_commands.push_back(PendingTmuxCommand {
            connection_id,
            bytes: TMUX_FLOW_CONTROL_VERIFY_COMMAND.to_vec(),
            expected_replies: vec![ExpectedTmuxReply::FlowControlVerification],
            kind: PendingTmuxCommandKind::Ordinary,
        });
        // Control-mode clients do not inherit their size from the PTY. Tell
        // tmux the current outer geometry before inventory so the initial
        // layouts and pane captures are produced at the displayed size.
        let geometry = self.view_stack.root_mut().model().live_screen().geometry;
        self.tmux.queue_resize(connection_id, geometry);
        self.tmux.queue_inventory(connection_id);
        self.tmux.remember_gateway_parent_locations(connection_id);
        self.tmux.active_connection = Some(connection_id);
        self.cancel_stabilization_bursts();
        self.view_stack.clear_overlays();
        let (rows, cols) = self.view_stack.root_mut().model().live_size();
        self.view_stack
            .push(Box::new(views::TmuxConnectionView::new(
                rows,
                cols,
                connection_id,
            )));
        self.render_active_view(term_out)?;
        sr.speak("tmux", false)?;
        Ok(())
    }

    fn end_tmux_connection(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let preserve_connection_chooser = self
            .view_stack
            .active_tmux_connection_chooser_mut()
            .is_some();
        let preserve_pending_chooser = self.view_stack.has_pending_tmux_pane_chooser();
        let previously_active = self.tmux.active_connection;
        let ending_origin = self.tmux.hierarchy.origin(connection_id);
        if let Some(GatewayOrigin::Pane {
            parent_connection_id,
            pane_id,
            ..
        }) = ending_origin
            && let Some(parent) = self.view_stack.tmux_connection_mut(parent_connection_id)
        {
            parent.clear_pane_portal(crate::tmux_model::PaneId(pane_id), connection_id);
        }
        let mut removed_connections = self.tmux.hierarchy.remove_connection(connection_id);
        if removed_connections.is_empty() {
            removed_connections.push(connection_id);
        }
        if self
            .tmux
            .pending_force_abandon
            .as_ref()
            .is_some_and(|pending| removed_connections.contains(&pending.connection_id))
        {
            self.tmux.pending_force_abandon = None;
        }
        self.tmux.remove_connections_state(&removed_connections);
        let carrier_cleanup_parents = self
            .tmux
            .carrier_leases
            .values()
            .map(|lease| lease.parent_connection_id)
            .collect::<BTreeSet<_>>();
        for parent_connection_id in carrier_cleanup_parents {
            if let Some(attached_session_id) = self
                .tmux
                .connections
                .get(&parent_connection_id)
                .and_then(|connection| connection.topology.attached_session())
            {
                self.tmux
                    .queue_obsolete_carrier_unlinks(parent_connection_id, attached_session_id);
            }
        }
        self.tmux.active_connection = previously_active
            .filter(|active| self.tmux.connections.contains_key(active))
            .or_else(|| {
                previously_active
                    .is_some()
                    .then(|| self.tmux.connections.keys().next_back().copied())
                    .flatten()
            });
        self.cancel_stabilization_bursts();
        if !preserve_connection_chooser && !preserve_pending_chooser {
            self.view_stack.clear_overlays();
        }
        self.view_stack
            .remove_tmux_connections(&removed_connections);
        if preserve_pending_chooser {
            self.settle_pending_tmux_pane_visit(sr, None, term_out)?;
        } else if self.tmux.connections.is_empty() {
            self.view_stack.activate_terminal();
        } else if preserve_connection_chooser {
            self.sync_tmux_connection_chooser();
        } else if let Some(connection_id) = self.tmux.active_connection {
            self.view_stack.activate_tmux_connection(connection_id);
            self.sync_tmux_panes(connection_id)?;
        } else {
            self.view_stack.activate_terminal();
        }
        self.render_active_view(term_out)?;
        self.announce_view_change(sr)?;
        self.advance_graceful_tmux_teardown(sr, term_out)
    }

    fn process_tmux_control(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        event: crate::tmux_control::ControlEvent,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let now_ms = self.clock.now_ms();
        let active_gateway_path = self.tmux.live_gateway_carriers();
        let connection_is_presented = self
            .view_stack
            .presented_tmux_connection_mut()
            .is_some_and(|view| view.connection_id() == connection_id && !view.is_showing_portal());
        let Some(connection) = self.tmux.connections.get_mut(&connection_id) else {
            return Ok(());
        };
        let replies_before = connection.expected_replies.len();
        let Some(mut step) = connection.step_control(
            event,
            now_ms,
            connection_is_presented,
            &active_gateway_path,
        )?
        else {
            return Ok(());
        };
        if connection.expected_replies.len() < replies_before {
            // Bootstrap work is required for readiness. Retry only after a
            // reply frees capacity so a silent peer cannot cause a tick loop.
            self.tmux
                .pending_commands
                .append(&mut self.tmux.waiting_bootstraps);
        }

        let ctx = TmuxStepContext {
            connection_id,
            now_ms,
            connection_is_presented,
            active_gateway_path: &active_gateway_path,
        };
        let mut presentation = TmuxStepPresentationState {
            sync_topology: step.sync_topology,
            render_topology: step.render_topology,
            announce_tmux_location: step.location_changed,
            ..TmuxStepPresentationState::default()
        };

        // Apply order is part of the protocol contract. Keep late render,
        // announcement and resume decisions mutable through capture application.
        // See docs/internals/tmux/transitions.md for the co-occurrence audit.
        // 1. Carrier/hierarchy reconciliation, then location bookkeeping.
        self.apply_tmux_step_carrier_and_location(sr, connection_id, &mut step, term_out)?;

        // 2. Queue commands with their replies before synchronizing views.
        presentation.inventory_finished =
            self.apply_tmux_step_commands_and_failures(sr, connection_id, &mut step, term_out)?;

        // 3. Remove gateways before pane synchronization and review.
        self.resolve_destroyed_tmux_gateways(
            sr,
            connection_id,
            &step.destroyed_gateway_panes,
            &step.destroyed_gateway_windows,
        )?;
        presentation.chooser_updated =
            presentation.sync_topology && self.sync_tmux_panes(connection_id)?;
        let tmux_review_source_ready = self
            .view_stack
            .active_tmux_connection_mut()
            .is_some_and(|view| view.connection_id() == connection_id && view.is_ready());
        if step.open_review_for_native_copy_mode
            && tmux_review_source_ready
            && !self.view_stack.has_overlay()
        {
            self.open_review(sr, false, term_out)?;
        }

        // 4. Applying captures may raise new render/announcement/resume work.
        let resume_after_pane_resync =
            self.apply_tmux_step_captures(sr, &ctx, &mut presentation, &mut step, term_out)?;

        // 5. Consume late resume work before the ordered presentation choice.
        self.apply_tmux_step_presentation(
            sr,
            connection_id,
            &mut presentation,
            resume_after_pane_resync,
            step.pane_output,
            term_out,
        )?;

        // 6. Command-result UI precedes notification UI.
        self.apply_tmux_step_popups(
            sr,
            connection_id,
            step.tree_reply,
            step.user_command_result,
            step.notification_popup,
            term_out,
        )
    }

    fn apply_tmux_step_carrier_and_location(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        step: &mut TmuxControlStep,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        match step.carrier_reply.take() {
            Some(TmuxCarrierReply::Create(session_id, window_id, index, success)) => {
                self.tmux.handle_carrier_lease_create_reply(
                    &mut self.view_stack,
                    connection_id,
                    (session_id, window_id, index),
                    success,
                    self.log_enabled,
                );
            }
            Some(TmuxCarrierReply::Verify(session_id, window_id, index, success, output)) => {
                self.tmux.handle_carrier_lease_verify_reply(
                    &mut self.view_stack,
                    connection_id,
                    (session_id, window_id, index),
                    success,
                    &output,
                    self.log_enabled,
                );
            }
            Some(TmuxCarrierReply::Unlink(session_id, window_id, index, success)) => {
                self.tmux.handle_carrier_unlink_reply(
                    connection_id,
                    session_id,
                    window_id,
                    index,
                    success,
                );
            }
            Some(TmuxCarrierReply::SessionSwitch(session_id, success)) => {
                self.tmux
                    .handle_carrier_session_switch_reply(connection_id, session_id, success);
            }
            Some(TmuxCarrierReply::Move(session_id, window_id, old_index, new_index, success)) => {
                self.tmux.handle_carrier_move_reply(
                    connection_id,
                    (session_id, window_id, old_index, new_index),
                    success,
                );
            }
            Some(TmuxCarrierReply::MoveVerify(
                session_id,
                window_id,
                old_index,
                new_index,
                success,
                output,
            )) => {
                self.tmux.handle_carrier_move_verify_reply(
                    connection_id,
                    (session_id, window_id, old_index, new_index),
                    success,
                    &output,
                );
            }
            None => {}
        }
        if let Some((visit, success)) = step.pane_visit_reply.take() {
            if self
                .tmux
                .pending_session_switches
                .get(&connection_id)
                .is_some_and(|pending| pending.pane_visit == Some(visit))
            {
                self.tmux.handle_carrier_session_switch_reply(
                    connection_id,
                    visit.destination.session_id,
                    success,
                );
            }
            self.record_pending_tmux_pane_visit_reply(visit, success);
        }
        if step.inventory_applied {
            self.tmux.reconcile_carrier_leases(
                &mut self.view_stack,
                connection_id,
                self.log_enabled,
            );
        }
        if step.attached_session_changed
            && let Some(session_id) = self
                .tmux
                .connections
                .get(&connection_id)
                .and_then(|connection| connection.topology.attached_session())
        {
            self.tmux
                .observe_carrier_session_change(connection_id, session_id);
        }
        if let Some(pane_id) = step.lost_gateway_carrier.take() {
            let lost_connections = self
                .tmux
                .connections
                .keys()
                .copied()
                .filter(|&candidate_id| {
                    matches!(
                        self.tmux.hierarchy.origin(candidate_id),
                        Some(GatewayOrigin::Pane {
                            parent_connection_id,
                            pane_id: candidate_pane,
                            ..
                        }) if parent_connection_id == connection_id
                            && candidate_pane == pane_id.0
                    )
                })
                .collect::<Vec<_>>();
            for lost_connection_id in lost_connections {
                let reason = crate::tmux_gateway::GatewayFailure::Protocol(
                    "tmux discarded bytes from the pane carrying this nested control connection"
                        .to_owned(),
                );
                self.fail_tmux_connection(sr, lost_connection_id, &reason, term_out)?;
            }
        }
        let connection_is_user_visible = self.tmux.active_connection == Some(connection_id)
            && self
                .view_stack
                .tmux_connection_mut(connection_id)
                .is_some_and(|view| !view.is_showing_connection_portal());
        if step.sync_topology
            && connection_is_user_visible
            && let Some(connection) = self.tmux.connections.get_mut(&connection_id)
        {
            connection.preferred_location = connection.topology.attached_location();
        }
        if let Some(window_id) = self
            .tmux
            .connections
            .get(&connection_id)
            .and_then(|connection| connection.topology.attached_location())
            .map(|location| location.window_id)
        {
            // Selecting a window acknowledges its previous bell notice.
            // Leaving it again therefore rearms the first background bell.
            self.tmux.acknowledge_window_bell(connection_id, window_id);
        }
        Ok(())
    }

    fn apply_tmux_step_commands_and_failures(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        step: &mut TmuxControlStep,
        term_out: &mut dyn Write,
    ) -> Result<bool> {
        if step.request_resync {
            self.tmux.queue_inventory(connection_id);
        }
        for retry in step.bootstrap_retries.drain(..) {
            self.tmux.queue_bootstrap_capture(connection_id, retry);
        }
        for pane_id in step.native_copy_mode_panes.drain(..) {
            self.tmux.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: format!("copy-mode -q -t %{}\n", pane_id.0).into_bytes(),
                expected_replies: vec![ExpectedTmuxReply::Ignored],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        if let Some(metadata) = step.pane_resync_probe.take() {
            let pane_id = metadata.pane_id;
            let connection = self.tmux.connections.get(&connection_id);
            let resume_before_capture = connection
                .and_then(|connection| connection.pane_flow.get(&pane_id))
                .is_some_and(|flow| flow.final_resync_requested && flow.is_paused);
            let capture_line_flags = connection
                .is_none_or(|connection| connection.capture_line_flags_supported != Some(false));
            let capture_command = if capture_line_flags {
                crate::tmux_panes::capture_command_for_metadata(&metadata)
            } else {
                crate::tmux_panes::portable_capture_command_for_metadata(&metadata)
            };
            let pending_escape_command = crate::tmux_panes::pending_escape_capture_command(pane_id);
            let verification_command = crate::tmux_model::pane_capture_metadata_command(pane_id);
            let mut expected_replies = Vec::new();
            let commands = if resume_before_capture {
                // tmux discards this control client's pane output while paused
                // and resets its stream offset on continue. Sending continue
                // and capture as one parsed tmux command sequence makes the
                // snapshot the exact boundary: paused output is represented by
                // the capture, and later output is delivered incrementally.
                expected_replies.push(ExpectedTmuxReply::PaneResyncContinue(pane_id));
                join_tmux_command_sequence(&[
                    crate::tmux_input::continue_pane_command(pane_id),
                    capture_command,
                    pending_escape_command,
                    verification_command,
                ])
            } else {
                [
                    capture_command,
                    pending_escape_command,
                    verification_command,
                ]
                .concat()
            };
            expected_replies.extend([
                ExpectedTmuxReply::PaneResyncCapture(pane_id),
                ExpectedTmuxReply::PaneResyncPendingEscape(pane_id),
                ExpectedTmuxReply::PaneResyncVerify(pane_id),
            ]);
            self.tmux.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: commands,
                expected_replies,
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        let inventory_terminal_failure = step.inventory_terminal_failure.take();
        let inventory_finished = step.inventory_applied || inventory_terminal_failure.is_some();
        if let Some((had_inventory, detail)) = inventory_terminal_failure {
            if had_inventory {
                step.notification_popup = Some((
                    true,
                    format!(
                        "tmux inventory refresh failed; continuing with the last valid state: {detail}"
                    ),
                ));
            } else {
                if let Some(view) = self.view_stack.tmux_connection_mut(connection_id) {
                    view.set_inventory_error(&detail);
                }
                let is_presented = self
                    .view_stack
                    .presented_tmux_connection_mut()
                    .is_some_and(|view| view.connection_id() == connection_id);
                if is_presented {
                    self.render_active_view(term_out)?;
                    sr.speak(
                        &format!("tmux connection could not become ready: {detail}"),
                        true,
                    )?;
                }
            }
        }
        if let Some(pane_id) = step.pane_resume_request.take() {
            self.tmux.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: crate::tmux_input::continue_pane_command(pane_id),
                expected_replies: vec![ExpectedTmuxReply::PaneContinue(pane_id)],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        if let Some(pane_id) = step.pane_resync_request.take() {
            self.tmux
                .queue_pane_resync(connection_id, pane_id, self.clock.now_ms())?;
        }
        Ok(inventory_finished)
    }

    fn apply_tmux_step_captures(
        &mut self,
        sr: &mut ScreenReader,
        ctx: &TmuxStepContext<'_>,
        presentation: &mut TmuxStepPresentationState,
        step: &mut TmuxControlStep,
        term_out: &mut dyn Write,
    ) -> Result<Option<crate::tmux_model::PaneId>> {
        let bootstrap_reply = step.bootstrap_reply.take();
        let pane_resync_result = step.pane_resync_result.take();
        presentation.capture_changed = bootstrap_reply.is_some()
            || matches!(pane_resync_result, Some(TmuxPaneResyncResult::Success(..)));
        let mut resume_after_pane_resync = None;
        if let Some(pane_id) = step.bootstrap_status_sampled.take() {
            self.process_tmux_output_in_order(sr, ctx.connection_id, pane_id, &[], term_out)?;
            if let Some(view) = self.view_stack.tmux_connection_mut(ctx.connection_id) {
                view.note_bootstrap_status_sample(pane_id);
            }
        }
        if let Some(reply) = bootstrap_reply {
            resume_after_pane_resync =
                self.apply_tmux_bootstrap_reply(sr, ctx, presentation, reply, term_out)?;
        }
        if let Some(result) = pane_resync_result
            && let Some(resume_pane) =
                self.apply_tmux_pane_resync_result(ctx, presentation, result)?
        {
            resume_after_pane_resync = Some(resume_pane);
        }
        Ok(resume_after_pane_resync)
    }

    fn apply_tmux_bootstrap_reply(
        &mut self,
        sr: &mut ScreenReader,
        ctx: &TmuxStepContext<'_>,
        presentation: &mut TmuxStepPresentationState,
        reply: (
            PendingTmuxBootstrap,
            crate::tmux_control::CommandStatus,
            Vec<Vec<u8>>,
        ),
        term_out: &mut dyn Write,
    ) -> Result<Option<crate::tmux_model::PaneId>> {
        let (capture, status, output) = reply;
        let pane_id = capture.pane_id;
        self.process_tmux_output_in_order(sr, ctx.connection_id, pane_id, &[], term_out)?;
        let bootstrap_replies =
            if let Some(view) = self.view_stack.tmux_connection_mut(ctx.connection_id) {
                let was_ready = view.is_ready();
                let replies = view.apply_bootstrap_capture(
                    pane_id,
                    status,
                    &output,
                    capture.line_flags,
                    capture.recovered,
                    self.clock.now_ms(),
                )?;
                let is_ready = view.is_ready() && !view.is_showing_portal();
                presentation.render_topology =
                    is_ready && (!was_ready || view.is_pane_visible(pane_id));
                presentation.announce_tmux_location |= !was_ready && is_ready;
                replies
            } else {
                Vec::new()
            };
        self.tmux
            .queue_pane_report_replies(ctx.connection_id, pane_id, &bootstrap_replies)?;
        let pane_is_presented =
            self.tmux
                .connections
                .get(&ctx.connection_id)
                .is_some_and(|connection| {
                    TmuxConnectionState::tmux_pane_is_presented(
                        connection,
                        ctx.connection_is_presented,
                        ctx.active_gateway_path,
                        pane_id,
                    )
                });
        let mut resume_pane = None;
        let mut bootstrap_resync_completed = false;
        if let Some(flow) = self
            .tmux
            .connections
            .get_mut(&ctx.connection_id)
            .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
            && matches!(
                flow.status,
                TmuxFlowStatus::Resynchronizing | TmuxFlowStatus::ResyncFailed
            )
        {
            flow.resync_requested = false;
            flow.final_resync_requested = false;
            if status == crate::tmux_control::CommandStatus::Error {
                flow.consecutive_resync_failures =
                    flow.consecutive_resync_failures.saturating_add(1);
                flow.resync_failures = flow.resync_failures.saturating_add(1);
            }
            if flow.is_paused || flow.pause_requested {
                // Initial bootstrap can race with tmux pausing the pane.
                // Whether that bootstrap succeeded or failed, resume first
                // and take a final authoritative capture afterward.
                flow.status = TmuxFlowStatus::Resynchronizing;
                flow.final_resync_requested = false;
                flow.resync_after_ms = None;
                flow.recapture_hard_deadline_ms = None;
                if pane_is_presented && !flow.resume_requested {
                    resume_pane = Some(pane_id);
                }
            } else if status == crate::tmux_control::CommandStatus::Success
                && flow.resync_after_ms.is_none()
            {
                flow.status = TmuxFlowStatus::Running;
                flow.recapture_hard_deadline_ms = None;
                flow.resync_count = flow.resync_count.saturating_add(1);
                flow.consecutive_resync_failures = 0;
                flow.resync_failure_announced = false;
                bootstrap_resync_completed = true;
            } else if status == crate::tmux_control::CommandStatus::Error {
                flow.status = TmuxFlowStatus::ResyncFailed;
                flow.recapture_hard_deadline_ms = None;
                let retry_delay =
                    TmuxConnectionState::tmux_flow_retry_delay_ms(flow.consecutive_resync_failures);
                flow.resync_after_ms =
                    pane_is_presented.then_some(ctx.now_ms.saturating_add(retry_delay));
            } else {
                flow.status = TmuxFlowStatus::Resynchronizing;
            }
        }
        if bootstrap_resync_completed {
            self.tmux
                .reset_inactive_pane_gateway(ctx.connection_id, pane_id);
        }
        Ok(resume_pane)
    }

    fn apply_tmux_pane_resync_result(
        &mut self,
        ctx: &TmuxStepContext<'_>,
        presentation: &mut TmuxStepPresentationState,
        result: TmuxPaneResyncResult,
    ) -> Result<Option<crate::tmux_model::PaneId>> {
        let mut resume_pane = None;
        match result {
            TmuxPaneResyncResult::Success(
                metadata,
                output,
                pending_escape,
                line_flags,
                parser_continuation_available,
            ) => {
                let pane_id = metadata.pane_id;
                let (pane_is_present, pane_is_presented) = self
                    .tmux
                    .connections
                    .get(&ctx.connection_id)
                    .map_or((false, false), |connection| {
                        (
                            connection.topology.pane(pane_id).is_some(),
                            TmuxConnectionState::tmux_pane_is_presented(
                                connection,
                                ctx.connection_is_presented,
                                ctx.active_gateway_path,
                                pane_id,
                            ),
                        )
                    });
                if pane_is_present {
                    if let Some(view) = self.view_stack.tmux_connection_mut(ctx.connection_id) {
                        view.apply_resync_capture_with_line_flags(
                            &metadata,
                            &output,
                            &pending_escape,
                            line_flags,
                            self.clock.now_ms(),
                        )?;
                        presentation.render_topology = view.is_ready() && !view.is_showing_portal();
                    }
                    let mut resync_completed = false;
                    if let Some(flow) = self
                        .tmux
                        .connections
                        .get_mut(&ctx.connection_id)
                        .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
                    {
                        if !parser_continuation_available {
                            flow.limitations
                                .insert(TmuxResyncLimitation::ParserContinuation);
                        }
                        if flow.is_paused || flow.pause_requested {
                            // Non-final paused captures still need a fresh snapshot
                            // after resuming. A final capture prefixes its capture
                            // batch with continue, so it reaches this point unpaused.
                            flow.status = TmuxFlowStatus::Resynchronizing;
                            flow.resync_requested = false;
                            flow.resync_after_ms = None;
                            flow.recapture_hard_deadline_ms = None;
                            flow.final_resync_requested = false;
                            if pane_is_presented && !flow.resume_requested {
                                resume_pane = Some(pane_id);
                            }
                        } else if !flow.final_resync_requested && flow.resync_after_ms.is_some() {
                            // Output arrived after the authoritative capture was
                            // requested. Keep coalescing until the pane is quiet,
                            // or this recovery epoch reaches its hard deadline,
                            // then take one final snapshot.
                            flow.status = TmuxFlowStatus::Resynchronizing;
                            flow.resync_requested = false;
                        } else {
                            TmuxConnectionState::complete_tmux_pane_resync(flow);
                            resync_completed = true;
                        }
                    }
                    if resync_completed {
                        self.tmux
                            .reset_inactive_pane_gateway(ctx.connection_id, pane_id);
                        let parser_note = if parser_continuation_available {
                            "terminal parser continuation restored"
                        } else {
                            "terminal parser continuation may be unavailable"
                        };
                        self.log_event(&format!(
                            "tmux connection {} pane {} resynchronized; text, history, cursor, geometry, screen mode, and {parser_note}; images and some semantic metadata may be unavailable",
                            ctx.connection_id,
                            pane_id.0,
                        ));
                    }
                }
            }
            TmuxPaneResyncResult::Raced(pane_id) => {
                let pane_is_presented =
                    self.tmux
                        .connections
                        .get(&ctx.connection_id)
                        .is_some_and(|connection| {
                            TmuxConnectionState::tmux_pane_is_presented(
                                connection,
                                ctx.connection_is_presented,
                                ctx.active_gateway_path,
                                pane_id,
                            )
                        });
                if let Some(flow) = self
                    .tmux
                    .connections
                    .get_mut(&ctx.connection_id)
                    .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
                {
                    flow.status = TmuxFlowStatus::Resynchronizing;
                    flow.resync_requested = false;
                    flow.final_resync_requested = false;
                    flow.resync_after_ms = pane_is_presented
                        .then_some(ctx.now_ms.saturating_add(TMUX_RECOVERY_QUIET_MS));
                }
            }
            TmuxPaneResyncResult::Failure(pane_id) => {
                let (pane_is_present, pane_is_presented) = self
                    .tmux
                    .connections
                    .get(&ctx.connection_id)
                    .map_or((false, false), |connection| {
                        (
                            connection.topology.pane(pane_id).is_some(),
                            TmuxConnectionState::tmux_pane_is_presented(
                                connection,
                                ctx.connection_is_presented,
                                ctx.active_gateway_path,
                                pane_id,
                            ),
                        )
                    });
                if pane_is_present {
                    let mut announce_failure = false;
                    if let Some(flow) = self
                        .tmux
                        .connections
                        .get_mut(&ctx.connection_id)
                        .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
                    {
                        flow.status = TmuxFlowStatus::ResyncFailed;
                        flow.resync_requested = false;
                        flow.final_resync_requested = false;
                        flow.recapture_hard_deadline_ms = None;
                        flow.consecutive_resync_failures =
                            flow.consecutive_resync_failures.saturating_add(1);
                        flow.resync_failures = flow.resync_failures.saturating_add(1);
                        let retry_delay = TmuxConnectionState::tmux_flow_retry_delay_ms(
                            flow.consecutive_resync_failures,
                        );
                        flow.resync_after_ms =
                            pane_is_presented.then_some(ctx.now_ms.saturating_add(retry_delay));
                        announce_failure = !flow.resync_failure_announced;
                        flow.resync_failure_announced = true;
                    }
                    if announce_failure {
                        self.log_event(&format!(
                            "tmux connection {} pane {} resynchronization failed; retrying with backoff",
                            ctx.connection_id,
                            pane_id.0
                        ));
                    }
                }
            }
        }
        Ok(resume_pane)
    }

    fn apply_tmux_step_presentation(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        presentation: &mut TmuxStepPresentationState,
        resume_after_pane_resync: Option<crate::tmux_model::PaneId>,
        pane_output: Option<(crate::tmux_model::PaneId, Vec<u8>)>,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if let Some(pane_id) = resume_after_pane_resync {
            if let Some(flow) = self
                .tmux
                .connections
                .get_mut(&connection_id)
                .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
            {
                flow.resume_requested = true;
            }
            self.tmux.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: crate::tmux_input::continue_pane_command(pane_id),
                expected_replies: vec![ExpectedTmuxReply::PaneContinue(pane_id)],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        self.settle_pending_tmux_pane_visit(
            sr,
            presentation.inventory_finished.then_some(connection_id),
            term_out,
        )?;
        if presentation.capture_changed {
            presentation.chooser_updated |= self.sync_tmux_chooser_rows(connection_id);
        }
        if (presentation.sync_topology || presentation.capture_changed)
            && self.refresh_pending_tmux_panes()
        {
            self.render_active_view(term_out)?;
        }
        if let Some((pane_id, bytes)) = pane_output {
            self.process_tmux_pane_transport(sr, connection_id, pane_id, &bytes, term_out)?;
        } else if presentation.chooser_updated {
            self.render_active_view(term_out)?;
            self.announce_view_change(sr)?;
        } else if presentation.render_topology {
            let active_state = self
                .view_stack
                .active_tmux_connection_mut()
                .filter(|view| {
                    view.connection_id() == connection_id && !view.is_showing_connection_portal()
                })
                .map(|view| view.is_ready());
            if let Some(true) = active_state {
                self.render_tmux_topology_update(term_out)?;
                if presentation.announce_tmux_location {
                    self.announce_tmux_location_change(sr, connection_id)?;
                }
            }
        }
        Ok(())
    }

    fn apply_tmux_step_popups(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        tree_reply: Option<TmuxTreeReply>,
        user_command_result: Option<(
            crate::tmux_control::CommandStatus,
            String,
            Vec<Vec<u8>>,
            bool,
        )>,
        notification_popup: Option<(bool, String)>,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if let Some(reply) = tree_reply {
            self.handle_tmux_tree_reply(sr, connection_id, reply, term_out)?;
        }
        if let Some((status, description, output, show_success)) = user_command_result {
            let detail = output
                .iter()
                .map(|line| String::from_utf8_lossy(line))
                .collect::<Vec<_>>()
                .join("\n");
            let message = if detail.is_empty() {
                if show_success && status == crate::tmux_control::CommandStatus::Success {
                    format!("command completed: {description}")
                } else {
                    description
                }
            } else {
                format!("{description}: {detail}")
            };
            if status == crate::tmux_control::CommandStatus::Error {
                self.show_popup_error(sr, "tmux command failed", &message, term_out)?;
            } else {
                self.show_popup_announcement(sr, "tmux command result", &message, term_out)?;
            }
        }
        if let Some((is_error, message)) = notification_popup {
            if is_error {
                self.show_popup_error(sr, "tmux configuration error", &message, term_out)?;
            } else {
                self.show_popup_announcement(sr, "tmux message", &message, term_out)?;
            }
        }
        Ok(())
    }

    fn announce_tmux_location_change(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
    ) -> Result<()> {
        if !self.accessibility_announcement_ready() {
            if !self.pending_view_announcement {
                self.pending_tmux_location_announcement = Some(connection_id);
            }
            return Ok(());
        }
        if self.pending_tmux_location_announcement == Some(connection_id) {
            self.pending_tmux_location_announcement = None;
        }
        let Some((previous, current)) =
            self.tmux
                .connections
                .get_mut(&connection_id)
                .and_then(|connection| {
                    let current = connection.topology.attached_location()?;
                    let previous = connection.last_announced_location.replace(current.clone());
                    Some((previous, current))
                })
        else {
            return Ok(());
        };
        if previous.as_ref() == Some(&current) {
            return Ok(());
        }
        if previous.as_ref().is_none_or(|previous| {
            previous.session_id != current.session_id
                || previous.window_id != current.window_id
                || previous.pane_id != current.pane_id
        }) {
            self.cancel_stabilization_bursts();
        }
        match previous {
            None => {
                sr.speak(&current.window_name, false)?;
                self.announce_view_contents(sr)?;
            }
            Some(previous) if previous.session_id != current.session_id => {
                sr.speak(&current.session_name, false)?;
                sr.speak(&current.window_name, false)?;
                self.announce_view_contents(sr)?;
            }
            Some(previous) if previous.window_id != current.window_id => {
                sr.speak(&current.window_name, false)?;
                self.announce_view_contents(sr)?;
            }
            Some(previous) if previous.pane_id != current.pane_id => {
                self.announce_view_contents(sr)?;
            }
            // A rename or other label-only topology update stays silent while
            // the user remains in the same tmux session, window, and pane.
            Some(_) => {}
        }
        Ok(())
    }

    fn process_tmux_output_in_order(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
        bytes: &[u8],
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let seen_on_arrival = self
            .view_stack
            .base_tmux_pane()
            .is_some_and(|pane| pane.connection_id == connection_id && pane.pane_id == pane_id);
        let key = (connection_id, pane_id);
        if let Some(mut queued) = self.tmux.pending_background_output.take(key) {
            // Queued bytes arrived in the background. If the pane now owns
            // input, parse the older bytes first without marking their events
            // seen. A sequence completed in the new batch belongs to that batch.
            if !seen_on_arrival {
                queued.extend(bytes);
            }
            let queued = queued.make_contiguous();
            if self.discard_stale_tmux_pane_output(connection_id, pane_id, queued) {
                return Ok(());
            }
            self.process_tmux_pane_output(sr, connection_id, pane_id, queued, false, term_out)?;
            if !seen_on_arrival {
                return Ok(());
            }
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.process_tmux_pane_output(sr, connection_id, pane_id, bytes, seen_on_arrival, term_out)
    }

    fn process_or_defer_tmux_pane_output(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
        bytes: &[u8],
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let key = (connection_id, pane_id);
        let pane_is_transport_critical = self.tmux.is_live_gateway_carrier(connection_id, pane_id);
        let pane_is_visible = pane_is_transport_critical
            || self
                .view_stack
                .presented_tmux_connection_mut()
                .is_some_and(|view| {
                    view.connection_id() == connection_id
                        && !view.is_showing_portal()
                        && view.is_pane_visible(pane_id)
                });

        // The outer PTY drain bounds foreground work by bytes and wall-clock
        // time, and the presentation batch composes its final state only once.
        // A second, smaller pane-local budget can discard ordinary foreground
        // output and pause the pane without a notification that guarantees a
        // matching resume. Model visible bytes immediately within the outer
        // bounded turn.
        if pane_is_visible {
            return self.process_tmux_output_in_order(sr, connection_id, pane_id, bytes, term_out);
        }

        let has_deferred_output = self.tmux.pending_background_output.contains(key);
        let exceeds_immediate_budget = self
            .tmux
            .hidden_output_bytes_this_turn
            .saturating_add(bytes.len())
            > TMUX_HIDDEN_IMMEDIATE_BUDGET_BYTES;
        if !has_deferred_output && !exceeds_immediate_budget {
            self.tmux.hidden_output_bytes_this_turn = self
                .tmux
                .hidden_output_bytes_this_turn
                .saturating_add(bytes.len());
            return self.process_tmux_pane_output(
                sr,
                connection_id,
                pane_id,
                bytes,
                false,
                term_out,
            );
        }

        self.defer_tmux_pane_output(connection_id, pane_id, bytes);
        Ok(())
    }

    fn discard_stale_tmux_pane_output(
        &mut self,
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
        bytes: &[u8],
    ) -> bool {
        // A carrier can be outside the attached session while its child is
        // selected. Its direct terminal bytes are still part of the same pane
        // stream as the nested control protocol, so applying pause-after to
        // that pane would also stop (and eventually lose) child control data.
        let pane_is_transport_critical = self.tmux.is_live_gateway_carrier(connection_id, pane_id);
        let pane_is_visible = pane_is_transport_critical
            || self
                .view_stack
                .presented_tmux_connection_mut()
                .is_some_and(|view| {
                    view.connection_id() == connection_id
                        && !view.is_showing_portal()
                        && view.is_pane_visible(pane_id)
                });
        let now_ms = self.clock.now_ms();
        let pane_needs_resync = self
            .tmux
            .connections
            .get_mut(&connection_id)
            .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
            .is_some_and(|flow| {
                if !matches!(
                    flow.status,
                    TmuxFlowStatus::Resynchronizing | TmuxFlowStatus::ResyncFailed
                ) {
                    return false;
                }
                flow.skipped_incremental_bytes =
                    flow.skipped_incremental_bytes.saturating_add(bytes.len());
                if pane_is_visible
                    && (flow.resync_in_flight
                        || flow.status == TmuxFlowStatus::Resynchronizing
                            && flow.resync_after_ms.is_some())
                {
                    TmuxConnectionState::schedule_tmux_pane_recapture(flow, now_ms);
                }
                true
            });
        if pane_needs_resync {
            // Once any bytes are missing, the pane parser's starting state is
            // unknowable. Do not interpret even apparently self-contained
            // controls or terminal side effects until an authoritative capture
            // restores the screen and pending parser continuation.
            self.tmux
                .reset_inactive_pane_gateway(connection_id, pane_id);
            if !pane_is_visible && self.tmux.queue_background_pause(connection_id, pane_id) {
                self.log_event(&format!(
                    "pausing overloaded tmux pane connection={connection_id} pane={}",
                    pane_id.0
                ));
            }
            return true;
        }
        false
    }

    fn defer_tmux_pane_output(
        &mut self,
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
        bytes: &[u8],
    ) {
        let key = (connection_id, pane_id);
        match self.tmux.pending_background_output.enqueue(key, bytes) {
            EnqueueResult::Overflow { dropped_bytes } => {
                self.log_event(&format!(
                    "tmux deferred pane output overflow connection={connection_id} pane={} dropped={} rejected={}",
                    pane_id.0,
                    dropped_bytes,
                    bytes.len()
                ));
                self.tmux.mark_pane_for_resync(
                    connection_id,
                    pane_id,
                    dropped_bytes.saturating_add(bytes.len()),
                );
            }
            EnqueueResult::Queued { pane_bytes } => {
                if pane_bytes >= TMUX_BACKGROUND_PAUSE_THRESHOLD_BYTES
                    && self.tmux.queue_background_pause(connection_id, pane_id)
                {
                    self.log_event(&format!(
                        "pausing overloaded tmux pane connection={connection_id} pane={}",
                        pane_id.0
                    ));
                }
            }
        }
    }

    fn drain_tmux_background_output(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let mut remaining = TMUX_BACKGROUND_DRAIN_BUDGET_BYTES;
        while remaining > 0 {
            let Some((key, bytes)) = self.tmux.pending_background_output.drain_next(remaining)
            else {
                break;
            };
            remaining -= bytes.len();
            if !self.discard_stale_tmux_pane_output(key.0, key.1, &bytes) {
                self.process_tmux_pane_output(sr, key.0, key.1, &bytes, false, term_out)?;
            }
        }
        Ok(())
    }

    fn process_tmux_pane_transport(
        &mut self,
        sr: &mut ScreenReader,
        parent_connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
        bytes: &[u8],
        term_out: &mut dyn Write,
    ) -> Result<()> {
        // A missing prefix can fabricate both terminal controls and Lector's
        // nested-control marker. Establish the pane's loss boundary before
        // either stateful parser sees another byte.
        if self.discard_stale_tmux_pane_output(parent_connection_id, pane_id, bytes) {
            return Ok(());
        }
        let key = (parent_connection_id, pane_id.0);
        if !self.tmux.nested_gateways.contains_key(&key) {
            if self.tmux.nested_gateways.len() == MAX_NESTED_TMUX_GATEWAYS {
                anyhow::bail!("nested tmux gateway resource bound exceeded");
            }
            self.tmux
                .nested_gateways
                .insert(key, NestedTmuxGatewayState::new());
        }
        let events = self
            .tmux
            .nested_gateways
            .get_mut(&key)
            .expect("a pane gateway was inserted above")
            .router
            .push(bytes)?;
        let now_ms = self.clock.now_ms();
        if let Some(gateway) = self.tmux.nested_gateways.get_mut(&key) {
            if gateway.router.lifecycle_state()
                == crate::tmux_gateway::GatewayLifecycleState::AwaitingTerminator
            {
                gateway
                    .termination_deadline_ms
                    .get_or_insert_with(|| now_ms.saturating_add(TMUX_TERMINATOR_TIMEOUT_MS));
            } else {
                gateway.termination_deadline_ms = None;
            }
        }
        for event in events {
            match event {
                crate::tmux_gateway::GatewayEvent::DirectOutput(bytes) => {
                    self.process_or_defer_tmux_pane_output(
                        sr,
                        parent_connection_id,
                        pane_id,
                        &bytes,
                        term_out,
                    )?;
                }
                crate::tmux_gateway::GatewayEvent::ConnectionStarted {
                    connection_id: local_connection_id,
                } => {
                    let connection_id = self.tmux.next_available_connection_id()?;
                    if let Some(gateway) = self.tmux.nested_gateways.get_mut(&key) {
                        gateway.active_local_connection_id = Some(local_connection_id);
                        gateway.active_global_connection_id = Some(connection_id);
                    }
                    let (session_id, window_id) = self
                        .tmux
                        .connections
                        .get(&parent_connection_id)
                        .and_then(|connection| {
                            let pane = connection.topology.pane(pane_id)?;
                            let window = connection.topology.window(pane.window_id)?;
                            let session_id = connection
                                .topology
                                .attached_session()
                                .filter(|session_id| {
                                    connection.topology.session(*session_id).is_some_and(
                                        |session| {
                                            session
                                                .windows
                                                .values()
                                                .any(|candidate| *candidate == pane.window_id)
                                        },
                                    )
                                })
                                .or_else(|| {
                                    window.links.iter().next().map(|link| link.session_id)
                                })?;
                            Some((session_id.0, pane.window_id.0))
                        })
                        .context("nested tmux gateway pane is absent from parent topology")?;
                    self.start_tmux_connection(
                        sr,
                        connection_id,
                        GatewayOrigin::Pane {
                            parent_connection_id,
                            session_id,
                            window_id,
                            pane_id: pane_id.0,
                        },
                        term_out,
                    )?;
                }
                crate::tmux_gateway::GatewayEvent::Control {
                    connection_id: local_connection_id,
                    event,
                } => {
                    let connection_id = self
                        .tmux
                        .nested_gateways
                        .get(&key)
                        .filter(|gateway| {
                            gateway.active_local_connection_id == Some(local_connection_id)
                        })
                        .and_then(|gateway| gateway.active_global_connection_id)
                        .context("nested tmux control event has no active global connection")?;
                    self.process_tmux_control(sr, connection_id, event, term_out)?;
                }
                crate::tmux_gateway::GatewayEvent::ConnectionEnded {
                    connection_id: local_connection_id,
                } => {
                    let connection_id = self
                        .tmux
                        .nested_gateways
                        .get(&key)
                        .filter(|gateway| {
                            gateway.active_local_connection_id == Some(local_connection_id)
                        })
                        .and_then(|gateway| gateway.active_global_connection_id);
                    if let Some(connection_id) = connection_id {
                        self.end_tmux_connection(sr, connection_id, term_out)?;
                    }
                    if let Some(gateway) = self.tmux.nested_gateways.get_mut(&key) {
                        gateway.active_local_connection_id = None;
                        gateway.active_global_connection_id = None;
                    }
                }
                crate::tmux_gateway::GatewayEvent::ConnectionFailed {
                    connection_id: local_connection_id,
                    reason,
                } => {
                    let connection_id = self
                        .tmux
                        .nested_gateways
                        .get(&key)
                        .filter(|gateway| {
                            gateway.active_local_connection_id == Some(local_connection_id)
                        })
                        .and_then(|gateway| gateway.active_global_connection_id);
                    let recovering = self.tmux.nested_gateways.get(&key).is_some_and(|gateway| {
                        gateway.router.lifecycle_state()
                            == crate::tmux_gateway::GatewayLifecycleState::Recovering
                    });
                    if let Some(connection_id) = connection_id {
                        self.fail_tmux_connection(sr, connection_id, &reason, term_out)?;
                    }
                    if !recovering && let Some(gateway) = self.tmux.nested_gateways.get_mut(&key) {
                        gateway.active_local_connection_id = None;
                        gateway.active_global_connection_id = None;
                        gateway.termination_deadline_ms = None;
                    }
                }
            }
        }
        Ok(())
    }

    fn process_tmux_pane_output(
        &mut self,
        sr: &mut ScreenReader,
        connection_id: u64,
        pane_id: crate::tmux_model::PaneId,
        bytes: &[u8],
        seen_on_arrival: bool,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let (is_visible, is_active_pane) =
            self.view_stack
                .active_tmux_connection_mut()
                .map_or((false, false), |view| {
                    let connection_visible =
                        view.connection_id() == connection_id && !view.is_showing_portal();
                    (
                        connection_visible && view.is_pane_visible(pane_id),
                        connection_visible && view.is_active_pane(pane_id),
                    )
                });
        let mut outcome = self
            .view_stack
            .tmux_connection_mut(connection_id)
            .map(|view| view.process_output(pane_id, bytes, is_active_pane, seen_on_arrival))
            .transpose()?
            .flatten();
        // Current tmux asks a control client to supply default-colour reports.
        // Route only the OSC 10/11 replies through the dedicated report API;
        // Lector also returns its own accessibility replies to the originating pane.
        if let Some(outcome) = &mut outcome {
            let replies = std::mem::take(&mut outcome.update.pty_replies);
            self.tmux
                .queue_pane_report_replies(connection_id, pane_id, &replies)?;
            let current = self
                .view_stack
                .presented_tmux_connection_mut()
                .is_some_and(|view| {
                    view.connection_id() == connection_id
                        && !view.is_showing_portal()
                        && view.is_active_pane(pane_id)
                });
            if seen_on_arrival && current {
                for event in &outcome.update.effects.events {
                    if self.terminal_effect_policy.disposition(event)
                        == crate::terminal_protocol::EffectDisposition::LocalClipboard
                    {
                        self.accept_application_clipboard_write(sr, event)?;
                    }
                }
            }
            Self::announce_program_status(
                sr,
                std::mem::take(&mut outcome.program_announcements),
                current,
            )?;
        }
        let bells = outcome.as_ref().map_or(0, |outcome| outcome.bells);
        let pending_changed = outcome
            .as_ref()
            .is_some_and(|outcome| outcome.pending_changed);
        let description_changed = outcome
            .as_ref()
            .is_some_and(|outcome| outcome.description_changed);
        let output_screen = outcome.as_ref().map(|outcome| {
            (
                outcome.update.screen_after,
                outcome.update.screen_before != outcome.update.screen_after,
            )
        });
        let adaptive_quiet_trainable = outcome
            .as_ref()
            .is_some_and(|outcome| adaptive_quiet_is_trainable(&outcome.update));
        let presented_bells = if bells > 0 {
            self.present_tmux_bell(sr, connection_id, pane_id, is_visible, term_out)?
        } else {
            0
        };
        if is_visible && let Some(outcome) = outcome {
            if let Some(batch) = &mut self.pending_presentation_batch {
                batch.push_pane(connection_id, pane_id, outcome.update, presented_bells);
            } else {
                self.render_tmux_pane_update(term_out, pane_id, presented_bells, &outcome.update)?;
            }
            if is_active_pane {
                let now_ms = self.clock.now_ms();
                let view_id = self.view_stack.active_mut().model().view_id();
                let (screen, screen_context_changed) =
                    output_screen.expect("visible output retained its screen identity");
                self.note_accessibility_update(
                    AccessibilityContext { view_id, screen },
                    now_ms,
                    screen_context_changed,
                    adaptive_quiet_trainable,
                );
            }
        }
        let pending_updated = pending_changed && self.refresh_pending_tmux_panes();
        let chooser_updated = description_changed && self.sync_tmux_chooser_rows(connection_id);
        if pending_updated || chooser_updated {
            self.render_active_view(term_out)?;
        }
        Ok(())
    }

    fn resolve_destroyed_tmux_gateways(
        &mut self,
        sr: &mut ScreenReader,
        parent_connection_id: u64,
        pane_ids: &[crate::tmux_model::PaneId],
        window_ids: &[crate::tmux_model::WindowId],
    ) -> Result<()> {
        for pane_id in pane_ids {
            self.tmux
                .nested_gateways
                .remove(&(parent_connection_id, pane_id.0));
        }
        let mut removed = Vec::new();
        for window_id in window_ids {
            removed.extend(
                self.tmux
                    .hierarchy
                    .remove_gateway_window(parent_connection_id, window_id.0),
            );
        }
        for pane_id in pane_ids {
            removed.extend(
                self.tmux
                    .hierarchy
                    .remove_gateway_pane(parent_connection_id, pane_id.0),
            );
        }
        if removed.is_empty() {
            return Ok(());
        }
        let preserve_connection_chooser = self
            .view_stack
            .active_tmux_connection_chooser_mut()
            .is_some();
        let preserve_pending_chooser = self.view_stack.has_pending_tmux_pane_chooser();
        if !preserve_connection_chooser && !preserve_pending_chooser {
            self.view_stack.clear_overlays();
        }
        removed.sort_unstable();
        removed.dedup();
        self.tmux.remove_connections_state(&removed);
        self.view_stack.remove_tmux_connections(&removed);
        if self
            .tmux
            .active_connection
            .is_some_and(|connection_id| removed.contains(&connection_id))
        {
            self.tmux.active_connection = self
                .tmux
                .connections
                .contains_key(&parent_connection_id)
                .then_some(parent_connection_id)
                .or_else(|| self.tmux.connections.keys().next_back().copied());
        }
        if preserve_connection_chooser {
            self.sync_tmux_connection_chooser();
        } else if let Some(connection_id) = self.tmux.active_connection {
            self.view_stack
                .select_tmux_base(connection_id, !preserve_pending_chooser);
            self.sync_tmux_panes(connection_id)?;
        } else if !preserve_pending_chooser {
            self.view_stack.activate_terminal();
        }
        sr.speak(
            &format!(
                "nested tmux connection ended because its parent pane or window disappeared; returned to tmux connection {parent_connection_id}"
            ),
            true,
        )?;
        Ok(())
    }

    pub(super) fn sync_tmux_panes(&mut self, connection_id: u64) -> Result<bool> {
        let now_ms = self.clock.now_ms();
        let active_gateway_path = self.tmux.live_gateway_carriers();
        let topology = {
            let Some(connection) = self.tmux.connections.get_mut(&connection_id) else {
                return Ok(false);
            };
            connection
                .pane_flow
                .retain(|pane_id, _| connection.topology.pane(*pane_id).is_some());
            for pane_id in connection.topology.panes().keys() {
                connection.pane_flow.entry(*pane_id).or_default();
            }
            Arc::clone(&connection.topology)
        };
        let attached_window = topology
            .attached_session()
            .and_then(|session_id| topology.session(session_id))
            .and_then(|session| session.active_window);
        let connection_is_presented = self
            .view_stack
            .presented_tmux_connection_mut()
            .is_some_and(|view| view.connection_id() == connection_id && !view.is_showing_portal());
        let pane_is_presented = |pane_id| {
            (connection_is_presented
                && topology
                    .pane(pane_id)
                    .is_some_and(|pane| Some(pane.window_id) == attached_window))
                || active_gateway_path.contains(&(connection_id, pane_id))
        };
        let mut pane_resume_requests = Vec::new();
        if let Some(connection) = self.tmux.connections.get_mut(&connection_id) {
            for (pane_id, flow) in &mut connection.pane_flow {
                if pane_is_presented(*pane_id)
                    && (flow.is_paused || flow.pause_requested)
                    && !flow.final_resync_requested
                    && !flow.resume_requested
                {
                    flow.resume_requested = true;
                    pane_resume_requests.push(*pane_id);
                }
            }
        }

        // Bootstrap consumes retained live output at its sample and screen
        // boundaries. Exposing an already bootstrapped pane instead needs a
        // fresh recovery snapshot before deferred output can be discarded.
        let obsolete_deferred = self
            .tmux
            .pending_background_output
            .panes()
            .filter(|(source_connection_id, pane_id)| {
                *source_connection_id == connection_id
                    && (topology.pane(*pane_id).is_none()
                        || (pane_is_presented(*pane_id)
                            && self
                                .view_stack
                                .tmux_connection(connection_id)
                                .is_some_and(|view| view.pane_is_bootstrapped(*pane_id))))
            })
            .collect::<Vec<_>>();
        for key @ (_, pane_id) in obsolete_deferred {
            let dropped = self.tmux.pending_background_output.remove(key);
            if dropped == 0 || topology.pane(pane_id).is_none() {
                continue;
            }
            if let Some(flow) = self
                .tmux
                .connections
                .get_mut(&connection_id)
                .and_then(|connection| connection.pane_flow.get_mut(&pane_id))
            {
                flow.status = TmuxFlowStatus::Resynchronizing;
                if flow.resync_in_flight {
                    TmuxConnectionState::schedule_tmux_pane_recapture(flow, now_ms);
                } else if !flow.resync_requested {
                    flow.resync_after_ms = None;
                    flow.recapture_hard_deadline_ms = None;
                }
                flow.skipped_incremental_bytes =
                    flow.skipped_incremental_bytes.saturating_add(dropped);
                flow.limitations.extend([
                    TmuxResyncLimitation::KittyImages,
                    TmuxResyncLimitation::SemanticMetadata,
                ]);
            }
        }
        self.tmux.prune_bells_for_topology(connection_id, &topology);
        let requests = self
            .view_stack
            .tmux_connection_mut(connection_id)
            .map(|view| view.sync_topology(&topology))
            .transpose()?
            .unwrap_or_default();
        let bootstrap_panes = requests
            .iter()
            .map(|request| request.pane_id)
            .collect::<BTreeSet<_>>();
        let pane_resync_requests = self
            .tmux
            .connections
            .get(&connection_id)
            .into_iter()
            .flat_map(|connection| connection.pane_flow.iter())
            .filter_map(|(pane_id, flow)| {
                (pane_is_presented(*pane_id)
                    && matches!(
                        flow.status,
                        TmuxFlowStatus::Resynchronizing | TmuxFlowStatus::ResyncFailed
                    )
                    && (!flow.is_paused || flow.final_resync_requested)
                    && !flow.pause_requested
                    && !flow.resync_requested
                    && flow
                        .resync_after_ms
                        .is_none_or(|deadline| deadline <= now_ms)
                    && !bootstrap_panes.contains(pane_id))
                .then_some(*pane_id)
            })
            .collect::<Vec<_>>();
        for pane_id in pane_resume_requests {
            self.tmux.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: crate::tmux_input::continue_pane_command(pane_id),
                expected_replies: vec![ExpectedTmuxReply::PaneContinue(pane_id)],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        let capture_line_flags = self
            .tmux
            .connections
            .get(&connection_id)
            .is_none_or(|connection| connection.capture_line_flags_supported != Some(false));
        for request in requests {
            if let Some(flow) = self
                .tmux
                .connections
                .get_mut(&connection_id)
                .and_then(|connection| connection.pane_flow.get_mut(&request.pane_id))
                && flow.status == TmuxFlowStatus::Resynchronizing
            {
                flow.resync_requested = true;
            }
            self.tmux.queue_bootstrap_capture(
                connection_id,
                TmuxBootstrapRequest {
                    pane_id: request.pane_id,
                    line_flags: capture_line_flags,
                    sample_terminal_state: topology.bootstrap_samples_terminal_state(),
                    geometry_retried: false,
                },
            );
        }
        for pane_id in pane_resync_requests {
            self.tmux
                .queue_pane_resync(connection_id, pane_id, self.clock.now_ms())?;
        }
        Ok(self.sync_tmux_chooser_rows(connection_id))
    }

    fn sync_tmux_chooser_rows(&mut self, connection_id: u64) -> bool {
        let Some(topology) = self
            .tmux
            .connections
            .get(&connection_id)
            .map(|connection| &connection.topology)
        else {
            return false;
        };
        self.view_stack
            .update_tmux_choosers(connection_id, |chooser, connection| {
                chooser.sync_connection(topology, Some(connection))
            })
    }

    pub fn handle_tick(
        &mut self,
        sr: &mut ScreenReader,
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if let Some(Err(error)) = self.url_opener.poll(self.clock.now_ms()) {
            sr.speak(&format!("could not open link: {error}"), false)?;
        }
        self.drive_lua_automation(sr, pty_out, term_out)?;
        self.expire_tmux_gateway_terminators(sr, term_out)?;
        self.advance_graceful_tmux_teardown(sr, term_out)?;
        self.queue_due_tmux_pane_resyncs()?;
        self.flush_deferred_kitty_releases(pty_out)?;
        self.drain_direct_gateway_input(pty_out)?;
        if let Some(connection_id) = self.tmux.gateway.active_connection() {
            self.drain_tmux_commands_for(connection_id, pty_out)?;
        }
        self.settle_pending_tmux_pane_visit(sr, None, term_out)?;
        self.expire_tmux_force_abandon(sr, term_out)?;
        let released_probe_input = self
            .startup_probe_broker
            .as_mut()
            .map(|broker| broker.finish_if_timed_out(self.clock.now_ms()))
            .unwrap_or_default();
        self.refresh_probed_profile(term_out)?;
        if !released_probe_input.is_empty() {
            self.handle_filtered_terminal_input(sr, &released_probe_input, pty_out, term_out)?;
        }
        self.flush_application_replies(pty_out)?;
        self.flush_pending_input(sr, pty_out, term_out)?;
        let tick_action = self.view_stack.active_mut().tick(sr, pty_out)?;
        self.handle_view_action(sr, tick_action, term_out)?;
        self.drain_tmux_background_output(sr, term_out)?;
        if self.pending_view_announcement && self.accessibility_announcement_ready() {
            self.announce_view_change(sr)?;
        } else if let Some(connection_id) = self.pending_tmux_location_announcement
            && self.accessibility_announcement_ready()
        {
            self.announce_tmux_location_change(sr, connection_id)?;
        }
        if let Some(target) = self.pending_active_view_read {
            let logical = self.view_stack.logical_active_view_id();
            if target != logical {
                self.pending_active_view_read = None;
            } else if self.presented_accessibility_view == Some(target)
                && self.logical_accessibility_view_is_presented()
            {
                self.pending_active_view_read = None;
                self.read_active_view_changes(sr)?;
            }
        }
        self.tmux.hidden_output_bytes_this_turn = 0;
        self.flush_pending_clipboard_writes(sr, term_out)
    }

    fn expire_tmux_force_abandon(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let now_ms = self.clock.now_ms();
        let Some(pending) = self
            .tmux
            .pending_force_abandon
            .as_ref()
            .filter(|pending| now_ms >= pending.deadline_ms)
        else {
            return Ok(());
        };
        let connection_id = pending.connection_id;
        self.tmux.pending_force_abandon = None;
        let Some(origin) = self.tmux.hierarchy.origin(connection_id) else {
            return Ok(());
        };

        self.log_event(&format!(
            "tmux transport did not exit after Control-backslash; exposing raw channel for connection {connection_id}"
        ));
        match origin {
            GatewayOrigin::Direct => {
                self.tmux.gateway = TmuxGatewayRouter::new();
                self.tmux.termination_deadline_ms = None;
            }
            GatewayOrigin::Pane {
                parent_connection_id,
                pane_id,
                ..
            } => {
                self.tmux.nested_gateways.insert(
                    (parent_connection_id, pane_id),
                    NestedTmuxGatewayState::new(),
                );
            }
        }

        // Only the parser and its presentation state are released. The root
        // PTY or owning parent pane stays alive so the user can type raw tmux
        // commands, SSH escapes, or otherwise recover the transport manually.
        self.view_stack.clear_overlays();
        self.end_tmux_connection(sr, connection_id, term_out)?;
        match origin {
            GatewayOrigin::Direct => sr.speak(
                "tmux control abandoned; raw transport exposed in terminal",
                true,
            )?,
            GatewayOrigin::Pane {
                parent_connection_id,
                pane_id,
                ..
            } => sr.speak(
                &format!(
                    "tmux control abandoned; raw transport exposed in connection {parent_connection_id}, pane percent {pane_id}"
                ),
                true,
            )?,
        };
        Ok(())
    }

    fn queue_due_tmux_pane_resyncs(&mut self) -> Result<()> {
        if !self.tmux.connections.values().any(|connection| {
            connection
                .pane_flow
                .values()
                .any(|flow| flow.resync_after_ms.is_some())
        }) {
            return Ok(());
        }
        let now_ms = self.clock.now_ms();
        if !self.tmux.connections.values().any(|connection| {
            connection.pane_flow.values().any(|flow| {
                matches!(
                    flow.status,
                    TmuxFlowStatus::Resynchronizing | TmuxFlowStatus::ResyncFailed
                ) && flow
                    .resync_after_ms
                    .is_some_and(|deadline| deadline <= now_ms)
            })
        }) {
            return Ok(());
        }
        let active_gateway_path = self.tmux.live_gateway_carriers();
        let presented_connection = self
            .view_stack
            .presented_tmux_connection_mut()
            .filter(|view| !view.is_showing_portal())
            .map(|view| view.connection_id());
        let presented_panes = self
            .tmux
            .connections
            .values()
            .flat_map(|connection| {
                let active_gateway_path = &active_gateway_path;
                let attached_window = connection
                    .topology
                    .attached_session()
                    .and_then(|session_id| connection.topology.session(session_id))
                    .and_then(|session| session.active_window);
                connection.pane_flow.keys().filter_map(move |pane_id| {
                    (presented_connection == Some(connection.id)
                        && connection
                            .topology
                            .pane(*pane_id)
                            .is_some_and(|pane| Some(pane.window_id) == attached_window)
                        || active_gateway_path.contains(&(connection.id, *pane_id)))
                    .then_some((connection.id, *pane_id))
                })
            })
            .collect::<BTreeSet<_>>();
        let mut resumes = Vec::new();
        let mut resyncs = Vec::new();
        for connection in self.tmux.connections.values_mut() {
            for (pane_id, flow) in &mut connection.pane_flow {
                if !matches!(
                    flow.status,
                    TmuxFlowStatus::Resynchronizing | TmuxFlowStatus::ResyncFailed
                ) || !flow
                    .resync_after_ms
                    .is_some_and(|deadline| deadline <= now_ms)
                {
                    continue;
                }
                // A hidden pane has no reason to keep a physical retry timer
                // alive. Its stale state itself triggers recovery on reveal.
                if !presented_panes.contains(&(connection.id, *pane_id)) {
                    flow.final_resync_requested = false;
                    flow.resync_after_ms = None;
                    flow.recapture_hard_deadline_ms = None;
                    continue;
                }
                // An overdue recapture marker must survive until the capture
                // it raced completes. It is excluded from poll deadlines
                // while that request is outstanding, so retaining it cannot
                // create a zero-timeout spin.
                if flow.resync_requested {
                    continue;
                }
                if flow.is_paused && !flow.final_resync_requested {
                    flow.final_resync_requested = false;
                    flow.resync_after_ms = None;
                    flow.recapture_hard_deadline_ms = None;
                    if !flow.resume_requested {
                        flow.resume_requested = true;
                        resumes.push((connection.id, *pane_id));
                    }
                } else {
                    resyncs.push((connection.id, *pane_id));
                }
            }
        }
        for (connection_id, pane_id) in resumes {
            self.tmux.pending_commands.push_back(PendingTmuxCommand {
                connection_id,
                bytes: crate::tmux_input::continue_pane_command(pane_id),
                expected_replies: vec![ExpectedTmuxReply::PaneContinue(pane_id)],
                kind: PendingTmuxCommandKind::Ordinary,
            });
        }
        for (connection_id, pane_id) in resyncs {
            self.tmux
                .queue_pane_resync(connection_id, pane_id, self.clock.now_ms())?;
        }
        Ok(())
    }

    fn expire_tmux_gateway_terminators(
        &mut self,
        sr: &mut ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let now_ms = self.clock.now_ms();
        if self
            .tmux
            .termination_deadline_ms
            .is_some_and(|deadline| now_ms >= deadline)
        {
            let events = self.tmux.gateway.expire_termination();
            self.tmux.termination_deadline_ms = None;
            for event in events {
                self.handle_tmux_gateway_event(sr, event, term_out)?;
            }
        }

        let expired = self
            .tmux
            .nested_gateways
            .iter()
            .filter_map(|(key, gateway)| {
                gateway
                    .termination_deadline_ms
                    .is_some_and(|deadline| now_ms >= deadline)
                    .then_some(*key)
            })
            .collect::<Vec<_>>();
        for key in expired {
            let (events, global_connection_id) = {
                let Some(gateway) = self.tmux.nested_gateways.get_mut(&key) else {
                    continue;
                };
                gateway.termination_deadline_ms = None;
                (
                    gateway.router.expire_termination(),
                    gateway.active_global_connection_id,
                )
            };
            for event in events {
                if let crate::tmux_gateway::GatewayEvent::ConnectionFailed { reason, .. } = event
                    && let Some(connection_id) = global_connection_id
                {
                    self.fail_tmux_connection(sr, connection_id, &reason, term_out)?;
                }
            }
            if let Some(gateway) = self.tmux.nested_gateways.get_mut(&key) {
                gateway.active_local_connection_id = None;
                gateway.active_global_connection_id = None;
            }
        }
        Ok(())
    }

    fn drain_direct_gateway_input(&mut self, output: &mut dyn Write) -> Result<()> {
        let queued = self.tmux.pending_direct_gateway_input.len();
        let mut wrote = false;
        for _ in 0..queued {
            let Some(input) = self.tmux.pending_direct_gateway_input.pop_front() else {
                break;
            };
            if self.tmux.gateway.active_connection() != Some(input.connection_id) {
                continue;
            }
            // Exceptional controls are intentionally at-most-once. Retrying a
            // partially written SSH escape or signal byte can target a later
            // shell after the original transport has already closed.
            output
                .write_all(&input.bytes)
                .context("write exceptional tmux gateway control")?;
            wrote = true;
        }
        if wrote {
            output
                .flush()
                .context("flush exceptional tmux gateway control")?;
        }
        Ok(())
    }

    /// Drains only the commands owned by one control transport.
    pub fn drain_tmux_commands_for(
        &mut self,
        connection_id: u64,
        output: &mut dyn Write,
    ) -> Result<()> {
        let queued = self.tmux.pending_commands.len();
        let mut wrote = false;
        let now_ms = self.clock.now_ms();
        let color_probe_pending = self
            .startup_probe_broker
            .as_ref()
            .is_some_and(|broker| broker.color_wait_pending(now_ms));
        let mut color_blocked_transports = BTreeSet::new();
        for _ in 0..queued {
            let Some(mut command) = self.tmux.pending_commands.pop_front() else {
                break;
            };
            let direct_transport = self.tmux.direct_transport_for(command.connection_id);
            if direct_transport != Some(connection_id) {
                self.tmux.pending_commands.push_back(command);
                continue;
            }
            if color_blocked_transports.contains(&direct_transport) {
                self.tmux.pending_commands.push_back(command);
                continue;
            }
            if color_probe_pending && matches!(command.kind, PendingTmuxCommandKind::ColorReport(_))
            {
                color_blocked_transports.insert(direct_transport);
                self.tmux.pending_commands.push_back(command);
                continue;
            }
            if matches!(command.kind, PendingTmuxCommandKind::ColorReport(_))
                && let Some(colors) = self.physical_profile.virtual_terminal_colors()
            {
                command.bytes =
                    crate::terminal_protocol::rewrite_virtual_color_replies(&command.bytes, colors);
            }
            let rejected_connection_id = command.connection_id;
            let rejected_replies = command.expected_replies.clone();
            let pane_visit = match rejected_replies.as_slice() {
                [ExpectedTmuxReply::PaneVisit(visit)] => Some(*visit),
                _ => None,
            };
            if let Some(visit) = pane_visit
                && !self.can_send_tmux_pane_visit(visit)
            {
                self.reject_unsent_tmux_pane_visit(visit);
                continue;
            }
            let Some((root_connection_id, encoded)) =
                self.tmux.route_command(command, self.log_enabled)?
            else {
                self.tmux.recover_discarded_flow_command(
                    rejected_connection_id,
                    &rejected_replies,
                    self.clock.now_ms(),
                );
                if let Some(visit) = pane_visit {
                    self.reject_unsent_tmux_pane_visit(visit);
                }
                continue;
            };
            self.tmux
                .mark_flow_commands_in_flight(rejected_connection_id, &rejected_replies);
            debug_assert_eq!(root_connection_id, connection_id);
            for bytes in encoded {
                self.log_bytes("tmux control command", &bytes);
                output
                    .write_all(&bytes)
                    .context("write scoped tmux control command")?;
                wrote = true;
            }
        }
        if wrote {
            output
                .flush()
                .context("flush scoped tmux control commands")?;
        }
        Ok(())
    }

    pub fn maybe_finalize_changes(&mut self, sr: &mut ScreenReader) -> Result<bool> {
        let now_ms = self.clock.now_ms();
        let presentation_tracking = self.output_scheduler.is_some();
        let presented_update = if presentation_tracking {
            self.active_presented_update_status()
        } else {
            PresentedUpdateStatus::default()
        };
        if presentation_tracking && !presented_update.finalization_pending {
            return Ok(false);
        }
        let tmux_base_active = self
            .view_stack
            .active_tmux_connection_mut()
            .is_some_and(|view| view.is_ready() && !view.is_showing_portal());
        let overlay_active = !tmux_base_active && self.view_stack.has_overlay();
        let (accessibility_blocked, update_status) = if presentation_tracking {
            (
                self.application_transaction_blocks_stabilization(
                    presented_update.application_transaction_open,
                ),
                presented_update,
            )
        } else {
            let view = if tmux_base_active {
                self.view_stack.active_mut().model()
            } else {
                self.view_stack.root_mut().model()
            };
            let update = view.accessibility_update_summary();
            let parser_continuation = update.parser_continuation;
            let adaptive_quiet_trainable = adaptive_quiet_is_trainable(update);
            let synchronized_output_closed = update.synchronized_output_closed;
            let context = AccessibilityContext {
                view_id: view.view_id(),
                screen: view.screen().screen,
            };
            (
                view.application_transaction_open(),
                PresentedUpdateStatus {
                    context: Some(context),
                    application_transaction_open: view.application_transaction_open(),
                    synchronized_output_closed,
                    completes_linear_output_record: view
                        .accessibility_completes_linear_output_record(),
                    parser_continuation,
                    adaptive_quiet_trainable,
                    ..PresentedUpdateStatus::default()
                },
            )
        };
        let context = update_status
            .context
            .expect("an active accessibility update has a stabilization context");
        let history_focus_presentation = if sr.has_pending_history_navigation() {
            let view = if presentation_tracking {
                self.presented_accessibility_model_mut()
            } else if tmux_base_active {
                self.view_stack.active_mut().model()
            } else {
                self.view_stack.root_mut().model()
            };
            sr.visual_focus_response_presentation_ready(view)
        } else {
            None
        };
        if sr.has_pending_history_navigation() && history_focus_presentation.is_none() {
            sr.clear_pending_history_navigation();
        }
        let Some(burst) = self.stabilization_burst(context) else {
            return Ok(false);
        };
        if !overlay_active && !accessibility_blocked && !update_status.parser_continuation {
            let (announced, revision) = {
                let view = if presentation_tracking {
                    self.presented_accessibility_model_mut()
                } else if tmux_base_active {
                    self.view_stack.active_mut().model()
                } else {
                    self.view_stack.root_mut().model()
                };
                let policy = view.application_accessibility_policy();
                let announced = if policy.suppress_cursor_tracking {
                    sr.clear_pending_delete();
                    false
                } else {
                    sr.resolve_confirmed_pending_delete(view)?
                };
                (announced, view.accessibility_revision())
            };
            if announced {
                self.log_latency_stage("delete-announced", || {
                    format!("view_id={} revision={revision:?}", context.view_id.0)
                });
            }
        }
        // Application-declared boundaries are carried by the exact presented
        // frame. The shared decision table therefore sees them only after the
        // scheduler's physical receipt and cannot commit a draw in progress.
        let recent_input = stabilization_input_is_recent(now_ms, self.last_stdin_update);
        let decision = stabilization_decision(now_ms, burst, update_status, accessibility_blocked);
        if let StabilizationDecision::Commit(commit_reason) = decision {
            self.log_latency_stage("accessibility-finalization-start", || {
                format!(
                    "reason={} parser_continuation={} diff_delay_ms={}",
                    commit_reason.as_str(),
                    update_status.parser_continuation,
                    burst.delay_ms,
                )
            });
            let view = if presentation_tracking {
                self.presented_accessibility_model_mut()
            } else if tmux_base_active {
                self.view_stack.active_mut().model()
            } else {
                self.view_stack.root_mut().model()
            };
            let application_policy = consume_application_accessibility(sr, view, !overlay_active)?;
            if application_policy.suppress_auto_read {
                sr.clear_pending_history_navigation();
            }
            let presented_screen_identity_changed =
                view.prev_screen().screen != view.screen().screen;
            if !overlay_active && presented_screen_identity_changed {
                sr.retain_pending_key_echo_for_screen(view.screen().screen);
                prepare_review_cursor_for_active_context(sr, view)?;
            }
            let mut screen_transition_observed = false;
            view.with_live_screen(|view| -> Result<()> {
                let screen_identity_changed = view.prev_screen().screen != view.screen().screen;
                let screen_transition =
                    screen_identity_changed || view.accessibility_screen_transition_pending();
                screen_transition_observed = screen_transition;
                let screen_transition_stable =
                    screen_transition && view.screen().has_visible_non_whitespace_content();
                if !overlay_active {
                    let mut read_text =
                        if screen_transition || application_policy.suppress_cursor_tracking {
                            false
                        } else {
                            sr.resolve_pending_delete(view)?
                        };
                    // A shell's OSC 133 B marker can remain attached to the
                    // primary grid while a temporary interface owns that same
                    // screen. First honor an exact, key-caused visual focus
                    // transfer; only then interpret Up/Down as Readline history.
                    let history_waits_for_presentation = history_focus_presentation == Some(false);
                    let visual_focus_read = !screen_transition
                        && sr.has_pending_history_navigation()
                        && history_focus_presentation == Some(true)
                        && sr.auto_read_enabled()
                        && !application_policy.suppress_auto_read
                        && recent_input
                        && sr.read_visual_focus_transfer(view)?;
                    let navigation_read = if visual_focus_read {
                        sr.clear_pending_history_navigation();
                        true
                    } else if !screen_transition
                        && !application_policy.suppress_auto_read
                        && !history_waits_for_presentation
                        && sr.take_pending_history_navigation()
                    {
                        if let Some(input) = view.active_semantic_input() {
                            sr.speak(if input.is_empty() { "blank" } else { &input }, false)?;
                            true
                        } else if sr.auto_read_enabled() && recent_input {
                            sr.read_history_navigation_logical_line_repaint(view)?
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if navigation_read {
                        read_text = true;
                    } else {
                        if !screen_transition
                            && sr.highlight_tracking_enabled()
                            && !application_policy.suppress_auto_read
                        {
                            sr.track_highlighting(view)?;
                        }
                        let auto_read_text =
                            if sr.auto_read_enabled() && !application_policy.suppress_auto_read {
                                if recent_input {
                                    sr.auto_read_after_input(view)?
                                } else {
                                    sr.auto_read(view)?
                                }
                            } else {
                                false
                            };
                        read_text |= auto_read_text;
                    }
                    if recent_input
                        && !screen_transition
                        && !read_text
                        && !application_policy.suppress_cursor_tracking
                    {
                        sr.track_cursor(view)?;
                    }
                }

                synchronize_pending_review_cursor(sr, view)?;
                if screen_transition_stable {
                    view.complete_accessibility_screen_transition();
                } else if screen_transition {
                    view.defer_accessibility_screen_transition();
                }
                sr.hook_on_screen_update_cached(view, overlay_active)?;
                view.finalize_changes(now_ms);
                Ok(())
            })?;
            // A completed receipt may still trail a newer parser revision.
            // Give that newer revision its own stabilization window. The
            // scheduler deadline includes this window once its render receipt
            // completes, so no further PTY edge is needed to wake auto-read.
            let parser_is_newer = presentation_tracking
                && self
                    .presented_accessibility_model_mut()
                    .accessibility_awaiting_presentation();
            if parser_is_newer {
                self.rebase_stabilization_burst_deadline(context, now_ms);
            } else {
                self.finish_stabilization_burst(
                    context,
                    now_ms,
                    burst.last_output_ms,
                    commit_reason.trains_adaptive_quiet(update_status),
                    screen_transition_observed,
                );
            }
            self.log_latency_stage("accessibility-finalized", || {
                format!("reason={}", commit_reason.as_str())
            });
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        speech::Speech,
        tmux_control::{CommandStatus, ControlEvent},
        tmux_model::PaneId,
    };

    #[test]
    fn tmux_flow_retry_backoff_is_exponential_and_capped() {
        assert_eq!(TmuxConnectionState::tmux_flow_retry_delay_ms(0), 100);
        assert_eq!(TmuxConnectionState::tmux_flow_retry_delay_ms(1), 100);
        assert_eq!(TmuxConnectionState::tmux_flow_retry_delay_ms(2), 200);
        assert_eq!(TmuxConnectionState::tmux_flow_retry_delay_ms(3), 400);
        assert_eq!(TmuxConnectionState::tmux_flow_retry_delay_ms(5), 1_600);
        assert_eq!(TmuxConnectionState::tmux_flow_retry_delay_ms(6), 2_000);
        assert_eq!(
            TmuxConnectionState::tmux_flow_retry_delay_ms(u32::MAX),
            2_000
        );
    }

    #[test]
    fn tmux_bootstrap_waits_for_reply_capacity() {
        let stack = views::ViewStack::new(Box::new(views::PtyView::new(4, 10)));
        let mut app = App::new(stack).unwrap();
        let mut sr = ScreenReader::new(Speech::silent());
        let mut physical = Vec::new();
        app.start_tmux_connection(&mut sr, 1, GatewayOrigin::Direct, &mut physical)
            .unwrap();
        app.tmux.pending_commands.clear();
        let connection = app.tmux.connections.get_mut(&1).unwrap();
        connection.initial_command_seen = true;
        Arc::make_mut(&mut connection.topology)
            .replace_inventory(&[
                b"S\t$1\twork".to_vec(),
                b"W\t$1\t@10\t1\t1\tb25f,10x4,0,0,20\tb25f,10x4,0,0,20\t*\tactive".to_vec(),
                b"P\tstatus\t@10\t%20\t1\t1\t0\t0\t10\t4\t0\tactive".to_vec(),
                b"A\t$1".to_vec(),
            ])
            .unwrap();
        connection.expected_replies =
            VecDeque::from(vec![ExpectedTmuxReply::Ignored; TMUX_EXPECTED_REPLY_LIMIT]);

        app.tmux.queue_bootstrap_capture(
            1,
            TmuxBootstrapRequest {
                pane_id: PaneId(20),
                line_flags: false,
                sample_terminal_state: true,
                geometry_retried: false,
            },
        );
        let mut wire = Vec::new();
        app.drain_tmux_commands_for(1, &mut wire).unwrap();
        assert!(wire.is_empty());
        assert!(app.tmux.pending_commands.is_empty());
        assert_eq!(app.tmux.waiting_bootstraps.len(), 1);

        app.process_tmux_control(
            &mut sr,
            1,
            ControlEvent::Command {
                timestamp: 1,
                number: 1,
                flags: 0,
                status: CommandStatus::Success,
                output: Vec::new(),
            },
            &mut physical,
        )
        .unwrap();
        assert!(app.tmux.waiting_bootstraps.is_empty());
        app.drain_tmux_commands_for(1, &mut wire).unwrap();
        assert!(
            wire.ends_with(&crate::tmux_panes::bootstrap_screen_capture_command(
                PaneId(20),
                false,
                true,
            ))
        );
        assert_eq!(
            app.debug_tmux_expected_reply_count(1),
            Some(TMUX_EXPECTED_REPLY_LIMIT)
        );
    }

    fn bootstrap_inventory() -> Vec<Vec<u8>> {
        vec![
            b"S\t$1\twork".to_vec(),
            b"W\t$1\t@10\t1\t1\tb25f,10x4,0,0,20\tb25f,10x4,0,0,20\t*\tactive".to_vec(),
            b"P\tstatus\t@10\t%20\t1\t1\t0\t0\t10\t4\t0\tactive".to_vec(),
            b"A\t$1".to_vec(),
        ]
    }

    fn bootstrap_test_app() -> (App, ScreenReader, Vec<u8>) {
        let stack = views::ViewStack::new(Box::new(views::PtyView::new(4, 10)));
        let mut app = App::new(stack).unwrap();
        let mut sr = ScreenReader::new(Speech::silent());
        let mut physical = Vec::new();
        app.start_tmux_connection(&mut sr, 1, GatewayOrigin::Direct, &mut physical)
            .unwrap();
        app.tmux.pending_commands.clear();
        let connection = app.tmux.connections.get_mut(&1).unwrap();
        connection.initial_command_seen = true;
        connection.has_inventory = true;
        connection.inventory_phase = TmuxInventoryPhase::Idle;
        connection.capture_line_flags_supported = Some(false);
        Arc::make_mut(&mut connection.topology)
            .replace_inventory(&bootstrap_inventory())
            .unwrap();
        app.sync_tmux_panes(1).unwrap();
        (app, sr, physical)
    }

    fn bootstrap_reply(
        app: &mut App,
        sr: &mut ScreenReader,
        physical: &mut Vec<u8>,
        status: CommandStatus,
        output: Vec<Vec<u8>>,
    ) {
        app.process_tmux_control(
            sr,
            1,
            ControlEvent::Command {
                timestamp: 1,
                number: 1,
                flags: 1,
                status,
                output,
            },
            physical,
        )
        .unwrap();
    }

    #[test]
    fn bootstrap_retries_mismatched_geometry_once_then_uses_buffered_output() {
        let (mut app, mut sr, mut physical) = bootstrap_test_app();
        app.drain_tmux_commands_for(1, &mut Vec::new()).unwrap();
        let connection = app.tmux.connections.get_mut(&1).unwrap();
        connection.inventory_phase = TmuxInventoryPhase::InFlight;
        connection.inventory_replies_remaining = crate::tmux_model::INVENTORY_REPLY_COUNT;
        connection.expected_replies.extend(std::iter::repeat_n(
            ExpectedTmuxReply::Inventory,
            crate::tmux_model::INVENTORY_REPLY_COUNT,
        ));
        app.process_tmux_control(
            &mut sr,
            1,
            ControlEvent::Output {
                pane_id: 20,
                bytes: b"sample\x1b_Lector;A11y;1;query;1\x1b\\".to_vec(),
            },
            &mut physical,
        )
        .unwrap();

        let raced = [
            vec![b"R\t%20\t0\t0\t20\t4\t0\t0\t0\t1\t\t0\t0\t0".to_vec()],
            Vec::new(),
            Vec::new(),
            vec![b"discard".to_vec()],
        ];
        for output in raced.clone() {
            bootstrap_reply(
                &mut app,
                &mut sr,
                &mut physical,
                CommandStatus::Success,
                output,
            );
        }
        assert!(app.tmux.connections[&1].inventory_invalidated);
        assert!(app.tmux.pending_commands.is_empty());
        for _ in 0..crate::tmux_model::INVENTORY_REPLY_COUNT {
            bootstrap_reply(
                &mut app,
                &mut sr,
                &mut physical,
                CommandStatus::Success,
                Vec::new(),
            );
        }

        let mut wire = Vec::new();
        app.drain_tmux_commands_for(1, &mut wire).unwrap();
        assert_eq!(wire, crate::tmux_model::INVENTORY_COMMAND.as_bytes());
        for index in 0..crate::tmux_model::INVENTORY_REPLY_COUNT {
            let output = if index == 0 {
                bootstrap_inventory()
            } else {
                Vec::new()
            };
            bootstrap_reply(
                &mut app,
                &mut sr,
                &mut physical,
                CommandStatus::Success,
                output,
            );
        }
        assert!(matches!(
            app.tmux.pending_commands.front().unwrap().expected_replies.as_slice(),
            [ExpectedTmuxReply::Bootstrap(capture)] if capture.geometry_retried
        ));
        app.drain_tmux_commands_for(1, &mut Vec::new()).unwrap();
        for output in raced {
            bootstrap_reply(
                &mut app,
                &mut sr,
                &mut physical,
                CommandStatus::Success,
                output,
            );
        }

        let commands = &app.tmux.pending_commands;
        assert_eq!(commands.len(), 1);
        assert_eq!(
            crate::application_accessibility::capability_replies(&commands[0].bytes).count(),
            1
        );
        let contents = app.debug_tmux_pane_contents(1, 20).unwrap();
        assert!(contents.starts_with("sample"), "{contents:?}");
    }

    #[test]
    fn bootstrap_recaptures_the_base_screen_after_tmux_rejects_mode_capture() {
        let (mut app, mut sr, mut physical) = bootstrap_test_app();
        app.drain_tmux_commands_for(1, &mut Vec::new()).unwrap();
        let metadata = vec![b"R\t%20\t0\t0\t10\t4\t0\t0\t0\t1\t\t0\t1\t0".to_vec()];
        bootstrap_reply(
            &mut app,
            &mut sr,
            &mut physical,
            CommandStatus::Success,
            metadata.clone(),
        );
        bootstrap_reply(
            &mut app,
            &mut sr,
            &mut physical,
            CommandStatus::Success,
            Vec::new(),
        );
        bootstrap_reply(
            &mut app,
            &mut sr,
            &mut physical,
            CommandStatus::Error,
            vec![b"command capture-pane: unknown flag -M".to_vec()],
        );
        assert!(app.tmux.connections[&1].capture_mode_unavailable);
        let mut wire = Vec::new();
        app.drain_tmux_commands_for(1, &mut wire).unwrap();
        assert!(
            wire.ends_with(&crate::tmux_panes::bootstrap_screen_capture_command(
                PaneId(20),
                false,
                false,
            ))
        );

        for output in [metadata, Vec::new(), vec![b"base".to_vec()]] {
            bootstrap_reply(
                &mut app,
                &mut sr,
                &mut physical,
                CommandStatus::Success,
                output,
            );
        }
        assert!(app.tmux.connections[&1].expected_replies.is_empty());
        assert!(
            app.debug_tmux_pane_contents(1, 20)
                .unwrap()
                .starts_with("base")
        );
    }

    #[test]
    fn tmux_command_sequence_has_one_control_input_boundary() {
        assert_eq!(
            join_tmux_command_sequence(&[b"one\n".to_vec(), b"two 2\n".to_vec()]),
            b"one ; two 2\n"
        );
    }

    #[test]
    fn tmux_connections_preserve_id_order_and_shared_topology_arc() {
        let (mut app, mut sr, mut physical) = bootstrap_test_app();
        // Synced view shares the connection's Arc<TmuxTopology>.
        assert_eq!(Arc::strong_count(&app.tmux.connections[&1].topology), 2);
        let original_topology = Arc::clone(&app.tmux.connections[&1].topology);

        let second = app.tmux.next_available_connection_id().unwrap();
        assert_eq!(second, 2);
        app.start_tmux_connection(
            &mut sr,
            second,
            GatewayOrigin::Pane {
                parent_connection_id: 1,
                session_id: 1,
                window_id: 10,
                pane_id: 20,
            },
            &mut physical,
        )
        .unwrap();
        let third = app.tmux.next_available_connection_id().unwrap();
        assert_eq!(third, 3);
        app.start_tmux_connection(
            &mut sr,
            third,
            GatewayOrigin::Pane {
                parent_connection_id: 1,
                session_id: 1,
                window_id: 10,
                pane_id: 20,
            },
            &mut physical,
        )
        .unwrap();

        // Removing middle connection 2 frees ID 2; re-inserting keeps BTreeMap sorted by ID.
        app.end_tmux_connection(&mut sr, 2, &mut physical).unwrap();
        assert_eq!(app.tmux.next_available_connection_id().unwrap(), 2);
        app.start_tmux_connection(
            &mut sr,
            2,
            GatewayOrigin::Pane {
                parent_connection_id: 1,
                session_id: 1,
                window_id: 10,
                pane_id: 20,
            },
            &mut physical,
        )
        .unwrap();
        let ordered_ids = app
            .tmux
            .connection_items()
            .into_iter()
            .map(|item| item.connection_id)
            .collect::<Vec<_>>();
        assert_eq!(ordered_ids, vec![1, 2, 3]);

        // Ending the active connection falls back deterministically by highest remaining ID.
        assert_eq!(app.active_tmux_connection(), Some(2));
        app.end_tmux_connection(&mut sr, 2, &mut physical).unwrap();
        assert_eq!(app.active_tmux_connection(), Some(3));

        // Replacing inventory on connection 1 swaps in a new Arc without mutating the prior shared one.
        let replaced = app.tmux.connections[&1]
            .topology
            .replaced_inventory(&bootstrap_inventory())
            .unwrap();
        app.tmux.connections.get_mut(&1).unwrap().topology = Arc::new(replaced);
        assert_eq!(Arc::strong_count(&original_topology), 2);
        app.sync_tmux_panes(1).unwrap();
        assert_eq!(Arc::strong_count(&original_topology), 1);
        assert_eq!(Arc::strong_count(&app.tmux.connections[&1].topology), 2);
    }

    #[test]
    fn noop_bootstrap_capture_and_ignored_notification_keep_shared_topology_arc() {
        let (mut app, mut sr, mut physical) = bootstrap_test_app();
        app.drain_tmux_commands_for(1, &mut Vec::new()).unwrap();
        assert_eq!(Arc::strong_count(&app.tmux.connections[&1].topology), 2);
        let shared = Arc::clone(&app.tmux.connections[&1].topology);
        assert_eq!(Arc::strong_count(&shared), 3);

        app.process_tmux_control(
            &mut sr,
            1,
            ControlEvent::Notification {
                name: b"subscription-changed".to_vec(),
                arguments: b"%0".to_vec(),
            },
            &mut physical,
        )
        .unwrap();
        assert!(Arc::ptr_eq(&app.tmux.connections[&1].topology, &shared));
        assert_eq!(Arc::strong_count(&shared), 3);

        let metadata = vec![b"R\t%20\t0\t0\t10\t4\t0\t0\t0\t1\t\t0\t0\t0".to_vec()];
        for output in [
            metadata.clone(),
            Vec::new(),
            Vec::new(),
            vec![b"ready".to_vec()],
        ] {
            bootstrap_reply(
                &mut app,
                &mut sr,
                &mut physical,
                CommandStatus::Success,
                output,
            );
        }
        assert!(Arc::ptr_eq(&app.tmux.connections[&1].topology, &shared));
        assert_eq!(Arc::strong_count(&shared), 3);

        // Unchanged-metadata pane resync applies the new screen without cloning either shared Arc.
        app.tmux.queue_pane_resync(1, PaneId(20), 0).unwrap();
        app.drain_tmux_commands_for(1, &mut Vec::new()).unwrap();
        bootstrap_reply(
            &mut app,
            &mut sr,
            &mut physical,
            CommandStatus::Success,
            metadata.clone(),
        );
        app.drain_tmux_commands_for(1, &mut Vec::new()).unwrap();
        for output in [vec![b"resynced".to_vec()], Vec::new(), metadata] {
            bootstrap_reply(
                &mut app,
                &mut sr,
                &mut physical,
                CommandStatus::Success,
                output,
            );
        }
        assert!(Arc::ptr_eq(&app.tmux.connections[&1].topology, &shared));
        assert_eq!(Arc::strong_count(&shared), 3);
        assert!(
            app.debug_tmux_pane_contents(1, 20)
                .unwrap()
                .starts_with("resynced")
        );

        // Repeated sessions-changed while needs_resync() is already true skips cloning too.
        Arc::make_mut(&mut app.tmux.connections.get_mut(&1).unwrap().topology)
            .mark_resync_required();
        app.sync_tmux_panes(1).unwrap();
        let resync_shared = Arc::clone(&app.tmux.connections[&1].topology);
        assert_eq!(Arc::strong_count(&resync_shared), 3);
        app.process_tmux_control(
            &mut sr,
            1,
            ControlEvent::Notification {
                name: b"sessions-changed".to_vec(),
                arguments: Vec::new(),
            },
            &mut physical,
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            &app.tmux.connections[&1].topology,
            &resync_shared
        ));
        assert_eq!(Arc::strong_count(&resync_shared), 3);
        assert_eq!(
            app.tmux.connections[&1].inventory_phase,
            TmuxInventoryPhase::Queued
        );
        app.drain_tmux_commands_for(1, &mut Vec::new()).unwrap();
        assert_eq!(
            app.tmux.connections[&1].inventory_phase,
            TmuxInventoryPhase::InFlight
        );
        app.process_tmux_control(
            &mut sr,
            1,
            ControlEvent::Notification {
                name: b"pane-mode-changed".to_vec(),
                arguments: b"%20".to_vec(),
            },
            &mut physical,
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            &app.tmux.connections[&1].topology,
            &resync_shared
        ));
        assert!(app.tmux.connections[&1].inventory_invalidated);
    }
}
