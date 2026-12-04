use super::*;

impl App {
    pub(super) fn open_review(
        &mut self,
        sr: &mut ScreenReader,
        page_up: bool,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if self.view_stack.active_mut().kind() == views::ViewKind::Review {
            sr.speak("Review already open", false)?;
            return Ok(());
        }
        let review = if page_up {
            views::ReviewView::new_page_up(self.presented_accessibility_model_mut())
        } else {
            views::ReviewView::new(self.presented_accessibility_model_mut())
        };
        self.handle_view_action(sr, views::ViewAction::Push(Box::new(review)), term_out)
    }

    pub(super) fn sync_table_setup_layer(
        &mut self,
        mode_before: crate::keymap::InputMode,
        sr: &ScreenReader,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        let mode_after = sr.input_mode();
        if mode_before != crate::keymap::InputMode::TableSetup
            && mode_after == crate::keymap::InputMode::TableSetup
        {
            let title = self.view_stack.active_mut().title().to_string();
            let frozen = {
                let active = self.view_stack.active_mut();
                views::ReviewView::new_table_setup(active.model(), title)
            };
            self.view_stack.push(Box::new(frozen));
            self.render_active_view(term_out)?;
        } else if mode_before == crate::keymap::InputMode::TableSetup
            && mode_after != crate::keymap::InputMode::TableSetup
            && self.view_stack.active_mut().kind() == views::ViewKind::TableSetup
        {
            let review_cursor = self
                .view_stack
                .active_mut()
                .model()
                .review_cursor_position();
            self.view_stack.pop();
            self.view_stack
                .active_mut()
                .model()
                .set_review_cursor_position(review_cursor);
            self.render_active_view(term_out)?;
        }
        Ok(())
    }

    pub(super) fn dispatch_to_view(
        &mut self,
        sr: &mut ScreenReader,
        input: &[u8],
        pty_out: &mut dyn Write,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        sr.clear_pending_forwarded_text();
        self.log_bytes("dispatching bytes to active view", input);
        self.input.record_stdin_update(self.clock.now_ms());
        let action = self
            .view_stack
            .active_mut()
            .handle_input(sr, input, pty_out)?;
        self.log_latency_stage("input-dispatched", || format!("bytes={}", input.len()));
        self.handle_view_action(sr, action, term_out)
    }

    pub(super) fn handle_view_action(
        &mut self,
        sr: &mut ScreenReader,
        action: views::ViewAction,
        term_out: &mut dyn Write,
    ) -> Result<()> {
        if matches!(
            &action,
            views::ViewAction::PtyInput | views::ViewAction::TmuxInput { .. }
        ) {
            self.view_stack
                .active_mut()
                .model()
                .note_forwarded_application_input();
        }
        match action {
            views::ViewAction::OpenUrl(url) => {
                match self.url_opener.open(&url, self.clock.now_ms()) {
                    Ok(()) => sr.speak("opening link", false)?,
                    Err(error) => sr.speak(&format!("could not open link: {error}"), false)?,
                };
            }
            views::ViewAction::PtyInput => {
                self.input.record_stdin_update(self.clock.now_ms());
            }
            views::ViewAction::Bell => {
                self.emit_physical_bells(term_out, 1)?;
            }
            views::ViewAction::Push(view) => {
                self.view_stack.push(view);
                self.render_active_view(term_out)?;
                self.announce_view_change(sr)?;
            }
            views::ViewAction::Pop => {
                if self.view_stack.pop() {
                    self.render_active_view(term_out)?;
                    self.announce_view_change(sr)?;
                    if !self.view_stack.has_overlay() {
                        // `announce_view_change` cannot finalize an open
                        // synchronized-output frame. Preserve its stabilization
                        // deadline so the real close still drives one atomic
                        // auto-read/finalization pass.
                        if !self.view_stack.presented_holds_synchronized_output() {
                            self.cancel_stabilization_bursts();
                        }
                    }
                }
            }
            views::ViewAction::PopupResponse(response) => {
                let confirmed = response == views::PopupResponse::Confirmed;
                match self.tmux.pending_confirmation.take() {
                    Some(PendingConfirmation::Gateway(confirmation)) => {
                        self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
                        if confirmed && !self.accept_gateway_confirmation(confirmation)? {
                            self.show_popup_error(
                                sr,
                                "tmux gateway disappeared",
                                "the confirmed tmux gateway no longer exists; no bytes were sent",
                                term_out,
                            )?;
                        }
                    }
                    Some(PendingConfirmation::Command(confirmation)) => {
                        let target_exists = self.tmux.confirmation_target_exists(&confirmation);
                        self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
                        if confirmed && target_exists {
                            self.queue_tmux_user_command(
                                confirmation.connection_id,
                                &confirmation.command,
                            )?;
                        } else if confirmed {
                            self.show_popup_error(
                                sr,
                                "tmux target disappeared",
                                "the confirmed tmux target no longer exists; no command was sent",
                                term_out,
                            )?;
                        }
                    }
                    None => {
                        self.popup_responses.push_back(response);
                        self.handle_view_action(sr, views::ViewAction::Pop, term_out)?;
                    }
                }
            }
            views::ViewAction::ActivateTmuxConnection(connection_id) => {
                if !self.activate_tmux_connection(connection_id, sr, term_out)? {
                    self.emit_physical_bells(term_out, 1)?;
                }
            }
            views::ViewAction::TmuxConnectionControl {
                connection_id,
                action,
            } => {
                if !self.request_tmux_gateway_action_for(connection_id, sr, action, term_out)? {
                    self.emit_physical_bells(term_out, 1)?;
                } else if !action.requires_confirmation() {
                    let description = match action {
                        crate::tmux_lifecycle::GatewayControlAction::GracefulDetach => {
                            "graceful teardown requested"
                        }
                        crate::tmux_lifecycle::GatewayControlAction::ForceAbandon => {
                            unreachable!("confirmation-gated action")
                        }
                    };
                    sr.speak(
                        &format!("{description} for tmux connection {connection_id}"),
                        false,
                    )?;
                }
            }
            views::ViewAction::TmuxConnectionRename {
                connection_id,
                label,
            } => {
                self.handle_tmux_connection_rename(sr, connection_id, label, term_out)?;
            }
            views::ViewAction::TmuxChooserSelect {
                connection_id,
                target,
            } => {
                self.handle_tmux_chooser_selection(sr, connection_id, target, term_out)?;
            }
            views::ViewAction::TmuxCommandSubmit {
                connection_id,
                command,
            } => {
                self.handle_tmux_command_submit(sr, connection_id, command, term_out)?;
            }
            views::ViewAction::TmuxInput {
                connection_id,
                pane_id,
                bytes,
            } => {
                self.tmux.queue_input(connection_id, pane_id, &bytes)?;
                self.input.record_stdin_update(self.clock.now_ms());
            }
            views::ViewAction::Redraw => {
                self.render_active_view(term_out)?;
                self.read_active_view_changes(sr)?;
            }
            views::ViewAction::RedrawSilently => {
                self.render_active_view(term_out)?;
                let auto_read_enabled = sr.auto_read_enabled();
                sr.set_auto_read_enabled(false);
                sr.suppress_cursor_tracking_once();
                let result = self.read_active_view_changes(sr);
                sr.set_auto_read_enabled(auto_read_enabled);
                result?;
            }
            views::ViewAction::None => {}
        }
        Ok(())
    }

    pub(super) fn render_active_view(&mut self, term_out: &mut dyn Write) -> Result<()> {
        self.refresh_pending_tmux_panes();
        self.render_full_scene(term_out, 0)
    }

    pub(super) fn render_full_scene(
        &mut self,
        term_out: &mut dyn Write,
        bell_count: usize,
    ) -> Result<()> {
        if let Some(batch) = &mut self.presentation.pending_presentation_batch {
            batch.require_authoritative_scene(bell_count);
            return Ok(());
        }
        self.render_scene_with_update(term_out, bell_count, None)
    }

    pub(super) fn render_terminal_update(
        &mut self,
        term_out: &mut dyn Write,
        bell_count: usize,
        update: &UpdateSummary,
    ) -> Result<()> {
        self.render_scene_with_update(term_out, bell_count, Some(update))
    }

    fn render_scene_with_update(
        &mut self,
        term_out: &mut dyn Write,
        bell_count: usize,
        terminal_update: Option<&UpdateSummary>,
    ) -> Result<()> {
        let scene = self
            .presentation
            .composed_scene_with_bells(&mut self.view_stack, bell_count)?;
        let compositor_transition = self.view_stack.compositor_transition();
        let damage = if compositor_transition.is_some() {
            SceneDamage::Full
        } else {
            terminal_update.map_or(SceneDamage::Full, |update| {
                SceneDamage::from_terminal_update(&scene.panes[0], update, scene.geometry)
            })
        };
        self.render_prepared_scene(
            term_out,
            bell_count,
            RenderSynchronization {
                opened: terminal_update.is_some_and(|update| update.synchronized_output_opened),
                activity: terminal_update.is_some_and(|update| update.synchronized_output),
                compositor_transition,
            },
            scene,
            damage,
        )
    }

    pub(super) fn render_tmux_pane_update(
        &mut self,
        term_out: &mut dyn Write,
        pane_id: crate::tmux_model::PaneId,
        bell_count: usize,
        update: &UpdateSummary,
    ) -> Result<()> {
        let Some(surface_id) = self
            .view_stack
            .active_tmux_connection_mut()
            .and_then(|view| view.surface_id(pane_id))
        else {
            return Ok(());
        };
        let scene = self
            .presentation
            .composed_scene_with_bells(&mut self.view_stack, bell_count)?;
        let Some(surface) = scene.panes.iter().find(|surface| surface.id == surface_id) else {
            return Ok(());
        };
        let compositor_transition = self.view_stack.compositor_transition();
        let damage = if compositor_transition.is_some() {
            SceneDamage::Full
        } else {
            SceneDamage::from_terminal_update(surface, update, scene.geometry)
        };
        self.render_prepared_scene(
            term_out,
            bell_count,
            RenderSynchronization {
                opened: update.synchronized_output_opened,
                activity: update.synchronized_output,
                compositor_transition,
            },
            scene,
            damage,
        )
    }

    pub(super) fn render_tmux_batched_updates(
        &mut self,
        term_out: &mut dyn Write,
        bell_count: usize,
        updates: impl IntoIterator<Item = PendingPanePresentation>,
    ) -> Result<()> {
        let mut first_surface_update = None;
        let mut additional_surface_updates = Vec::new();
        if let Some(view) = self.view_stack.active_tmux_connection_mut() {
            for pending in updates {
                if pending.connection_id != view.connection_id()
                    || !view.is_pane_visible(pending.pane_id)
                {
                    continue;
                }
                let Some(surface_id) = view.surface_id(pending.pane_id) else {
                    continue;
                };
                let surface_update = (surface_id, pending.update);
                if first_surface_update.is_some() {
                    additional_surface_updates.push(surface_update);
                } else {
                    first_surface_update = Some(surface_update);
                }
            }
        }
        let Some(first_surface_update) = first_surface_update else {
            return Ok(());
        };
        let surface_updates =
            std::iter::once(&first_surface_update).chain(additional_surface_updates.iter());
        let synchronized_output_opened = surface_updates
            .clone()
            .any(|(_, update)| update.synchronized_output_opened);
        let synchronized_output_activity = surface_updates
            .clone()
            .any(|(_, update)| update.synchronized_output);
        let scene = self
            .presentation
            .composed_scene_with_bells(&mut self.view_stack, bell_count)?;
        let compositor_transition = self.view_stack.compositor_transition();
        let damage = if compositor_transition.is_some() {
            SceneDamage::Full
        } else {
            SceneDamage::from_terminal_updates(
                surface_updates.filter_map(|(surface_id, update)| {
                    scene
                        .panes
                        .iter()
                        .find(|surface| surface.id == *surface_id)
                        .map(|surface| (surface, update))
                }),
                scene.geometry,
            )
        };
        self.render_prepared_scene(
            term_out,
            bell_count,
            RenderSynchronization {
                opened: synchronized_output_opened,
                activity: synchronized_output_activity,
                compositor_transition,
            },
            scene,
            damage,
        )
    }

    pub(super) fn render_tmux_topology_update(&mut self, term_out: &mut dyn Write) -> Result<()> {
        if let Some(batch) = &mut self.presentation.pending_presentation_batch {
            batch.require_authoritative_scene(0);
            return Ok(());
        }
        let scene = self
            .presentation
            .composed_scene_with_bells(&mut self.view_stack, 0)?;
        let compositor_transition = self.view_stack.compositor_transition();
        let damage = if compositor_transition.is_some() {
            SceneDamage::Full
        } else {
            SceneDamage::regions([crate::presentation::GridRect::new(
                GridPoint::new(0, 0),
                scene.geometry.rows,
                scene.geometry.cols,
            )])
        };
        self.render_prepared_scene(
            term_out,
            0,
            RenderSynchronization {
                compositor_transition,
                ..RenderSynchronization::default()
            },
            scene,
            damage,
        )
    }

    fn render_prepared_scene(
        &mut self,
        term_out: &mut dyn Write,
        bell_count: usize,
        synchronization: RenderSynchronization,
        scene: Scene,
        damage: SceneDamage,
    ) -> Result<()> {
        let outcome = self.presentation.render_prepared_scene(
            &mut self.view_stack,
            term_out,
            RenderSceneRequest {
                bell_count,
                synchronization,
                scene,
                damage,
            },
            self.clock.now_ms(),
            self.log_enabled,
        )?;
        if outcome.prune_retired_accessibility_views {
            self.prune_retired_accessibility_views();
        }
        if outcome.confirm_presented_tmux_pane {
            self.confirm_presented_tmux_pane(self.view_stack.active_tmux_pane());
        }
        Ok(())
    }

    /// Builds the current logical scene without mutating renderer state.
    pub fn composed_scene(&mut self) -> Result<Scene> {
        self.presentation
            .composed_scene_with_bells(&mut self.view_stack, 0)
    }

    pub(super) fn announce_view_change(&mut self, sr: &mut ScreenReader) -> Result<()> {
        // A complete view handoff supersedes any title/location update that
        // was waiting for an older physical frame.
        self.presentation.pending_tmux_location_announcement = None;
        if !self.accessibility_announcement_ready() {
            self.presentation.pending_view_announcement = true;
            return Ok(());
        }
        self.presentation.pending_view_announcement = false;
        self.announce_active_view(sr, true)
    }

    pub(super) fn announce_view_contents(&mut self, sr: &mut ScreenReader) -> Result<()> {
        if !self.accessibility_announcement_ready() {
            self.presentation.pending_tmux_location_announcement = None;
            self.presentation.pending_view_announcement = true;
            return Ok(());
        }
        self.announce_active_view(sr, false)
    }

    pub(super) fn logical_accessibility_view_is_presented(&mut self) -> bool {
        self.presentation
            .logical_accessibility_view_is_presented(&mut self.view_stack)
    }

    pub(super) fn accessibility_announcement_ready(&mut self) -> bool {
        self.presentation
            .accessibility_announcement_ready(&mut self.view_stack)
    }

    fn announce_active_view(&mut self, sr: &mut ScreenReader, announce_title: bool) -> Result<()> {
        self.presentation.pending_active_view_read = None;
        let active_announcement = announce_title
            .then(|| self.view_stack.active_mut().activation_announcement())
            .flatten()
            .map(str::to_owned);
        let speaks_selection = active_announcement.is_some();
        let title = if !announce_title {
            None
        } else if active_announcement.is_some() {
            active_announcement
        } else if self.presentation.is_scheduled() {
            Some(
                self.presentation
                    .presented_accessibility_location
                    .activation_label(),
            )
        } else {
            Some(self.view_stack.active_mut().title().to_string())
        };
        let now_ms = self.clock.now_ms();
        let view = self.view_stack.active_mut().model();
        if let Some(title) = &title {
            sr.speak(title, false)?;
        }
        let application_policy = consume_application_accessibility(sr, view, true)?;
        prepare_review_cursor_for_active_context(sr, view)?;
        // No document owns the accessibility context while the outer
        // terminal is unfocused. Logical and visual view transitions continue
        // normally; the physically presented document is activated when focus
        // returns so its departure checkpoint can supply the catch-up diff.
        let context_activated =
            sr.terminal_focused() && view.activate_accessible_document_context();
        view.with_live_screen(|view| -> Result<()> {
            if !speaks_selection {
                if context_activated && !application_policy.suppress_auto_read {
                    sr.auto_read(view)?;
                } else if !context_activated && !application_policy.suppress_cursor_tracking {
                    speak_application_cursor_line(sr, view)?;
                }
            }
            view.complete_accessibility_screen_transition();
            view.finalize_changes(now_ms);
            Ok(())
        })
    }

    pub(super) fn active_accessibility_model_mut(&mut self) -> &mut View {
        if self.presentation.is_scheduled() {
            self.presented_accessibility_model_mut()
        } else {
            self.view_stack.active_mut().model()
        }
    }

    pub(super) fn deactivate_accessible_document_for_focus_loss(&mut self) {
        self.active_accessibility_model_mut()
            .deactivate_accessible_document_context();
    }

    pub(super) fn reactivate_accessible_document_after_focus_gain(
        &mut self,
        sr: &mut ScreenReader,
    ) -> Result<()> {
        let now_ms = self.clock.now_ms();
        let view = self.active_accessibility_model_mut();
        // Semantic speech is event-like and remains non-replayable. Consume
        // any messages presented while focus was elsewhere, then reconstruct
        // only the terminal document changes from the saved checkpoint.
        announce_application_accessibility(sr, view)?;
        let application_policy = consume_application_accessibility(sr, view, false)?;
        prepare_review_cursor_for_active_context(sr, view)?;
        if !view.activate_accessible_document_context() {
            return Ok(());
        }
        view.with_live_screen(|view| -> Result<()> {
            if !application_policy.suppress_auto_read {
                sr.auto_read(view)?;
            }
            view.complete_accessibility_screen_transition();
            view.finalize_changes(now_ms);
            Ok(())
        })
    }

    pub(super) fn read_active_view_changes(&mut self, sr: &mut ScreenReader) -> Result<()> {
        let logical_view = self.view_stack.logical_active_view_id();
        if !self.logical_accessibility_view_is_presented() {
            self.presentation.pending_active_view_read = Some(logical_view);
            return Ok(());
        }
        self.presentation.pending_active_view_read = None;
        let now_ms = self.clock.now_ms();
        let overlay_active = self.view_stack.has_overlay();
        let recent_input = self
            .input
            .last_stdin_update()
            .is_some_and(|lsu| now_ms.saturating_sub(lsu) <= MAX_DIFF_DELAY as u128);
        let view = self.active_accessibility_model_mut();
        let allow_speech = !overlay_active || view.has_internal_accessibility();
        let application_policy = consume_application_accessibility(sr, view, allow_speech)?;
        let presented_screen_identity_changed = view.prev_screen().screen != view.screen().screen;
        if presented_screen_identity_changed {
            sr.retain_pending_key_echo_for_screen(view.screen().screen);
            prepare_review_cursor_for_active_context(sr, view)?;
        }
        view.with_live_screen(|view| -> Result<()> {
            let screen_identity_changed = view.prev_screen().screen != view.screen().screen;
            let screen_transition =
                screen_identity_changed || view.accessibility_screen_transition_pending();
            let screen_transition_stable =
                screen_transition && view.screen().has_visible_non_whitespace_content();
            {
                let mut read_text =
                    if screen_transition || application_policy.suppress_cursor_tracking {
                        false
                    } else {
                        sr.resolve_pending_delete(view)?
                    };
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
        })
    }

    pub fn debug_active_view_contents(&mut self) -> String {
        self.view_stack.active_mut().model().contents_full()
    }

    pub fn debug_root_terminal_geometry(&mut self) -> crate::terminal::TerminalGeometry {
        self.view_stack.root_mut().model().live_screen().geometry
    }

    pub fn debug_last_render_strategy(&self) -> crate::presentation::RenderStrategy {
        self.presentation.last_render_strategy()
    }
}
