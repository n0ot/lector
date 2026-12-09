use super::*;

pub(super) struct PendingPanePresentation {
    pub(super) connection_id: u64,
    pub(super) pane_id: crate::tmux_model::PaneId,
    pub(super) update: UpdateSummary,
}

/// Presentation-only state for one bounded PTY drain. The direct-root and
/// first-pane paths retain their already-owned update summary without a map or
/// auxiliary heap allocation. Multiple pane sources use one insertion-ordered
/// vector which the renderer maps to surfaces in a linear pass.
#[derive(Default)]
pub(super) struct PendingPresentationBatch {
    pub(super) root_update: Option<UpdateSummary>,
    pub(super) first_pane_update: Option<PendingPanePresentation>,
    pub(super) additional_pane_updates: Vec<PendingPanePresentation>,
    pub(super) bell_count: usize,
    pub(super) authoritative_scene_required: bool,
}

impl PendingPresentationBatch {
    pub(super) fn has_scene_work(&self) -> bool {
        self.authoritative_scene_required
            || self.root_update.is_some()
            || self.first_pane_update.is_some()
            || !self.additional_pane_updates.is_empty()
            || self.bell_count != 0
    }

    pub(super) fn push_root(&mut self, update: UpdateSummary, bell_count: usize) {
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

    pub(super) fn push_pane(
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

    pub(super) fn require_authoritative_scene(&mut self, bell_count: usize) {
        self.bell_count = self.bell_count.saturating_add(bell_count);
        self.authoritative_scene_required = true;
        self.root_update = None;
        self.first_pane_update = None;
        self.additional_pane_updates.clear();
    }

    pub(super) fn pane_updates(self) -> impl Iterator<Item = PendingPanePresentation> {
        self.first_pane_update
            .into_iter()
            .chain(self.additional_pane_updates)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ApplicationPresentationModel {
    Live,
    Committed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct RenderSynchronization {
    pub(super) opened: bool,
    pub(super) activity: bool,
    pub(super) compositor_transition: Option<views::CompositorTransitionToken>,
}

pub(super) struct RenderSceneRequest {
    pub(super) bell_count: usize,
    pub(super) synchronization: RenderSynchronization,
    pub(super) scene: Scene,
    pub(super) damage: SceneDamage,
}

pub(super) struct RenderPreparedOutcome {
    pub(super) confirm_presented_tmux_pane: bool,
    pub(super) prune_retired_accessibility_views: bool,
}

pub(super) struct DrainOutcome {
    pub(super) report: DrainReport,
    pub(super) rebase_stabilization_context: Option<AccessibilityContext>,
    pub(super) needs_authoritative_rerender: bool,
}

/// Coordinates physical rendering, output scheduling, terminal capabilities,
/// startup probes, lifecycle transactions, compositor transition handoffs,
/// and presented accessibility tracking on behalf of `App`.
pub(super) struct PresentationCoordinator {
    pub(super) scene_renderer: IncrementalVtRenderer,
    pub(super) presented_scene: PresentedScene,
    pub(super) presented_accessibility_view: Option<ViewId>,
    pub(super) presented_accessibility_location: PresentedLocation,
    /// Monotonic count of bell bytes which crossed a successful physical
    /// terminal flush. Input receipts use this event sequence without making
    /// a bell part of persistent screen state.
    pub(super) presented_bell_count: u64,
    pub(super) pending_view_announcement: bool,
    pub(super) pending_tmux_location_announcement: Option<u64>,
    pub(super) pending_active_view_read: Option<ViewId>,
    pub(super) physical_profile: PhysicalTerminalProfile,
    pub(super) startup_probe_broker: Option<StartupProbeBroker>,
    pub(super) output_scheduler: Option<OutputScheduler>,
    /// A DEC 2026 watchdog has abandoned the application's atomicity promise,
    /// but accessibility has not yet rebased ordinary stabilization on the
    /// exact fail-open render receipt.
    pub(super) pending_synchronization_timeout_stabilization: bool,
    /// Exact scheduler bypass generation which owns a still-pending logical
    /// compositor transition. A receipt for an older generation must not
    /// clear a newer overlay/session handoff.
    pub(super) compositor_transition_bypass_owner: Option<(u64, views::CompositorTransitionToken)>,
    /// A transition render rejected only because older physical bytes still
    /// consume the scheduler budget. Retried once after those bytes drain.
    pub(super) compositor_transition_retry: Option<views::CompositorTransitionToken>,
    /// Marks the one retry while it is being enqueued so another capacity
    /// rejection cannot re-arm itself into a busy loop.
    pub(super) compositor_transition_retry_attempt: Option<views::CompositorTransitionToken>,
    pub(super) physical_lifecycle: PhysicalTerminalLifecycle,
    pub(super) pending_presentation_batch: Option<PendingPresentationBatch>,
}

impl PresentationCoordinator {
    pub(super) fn new(
        geometry: TerminalGeometry,
        presented_accessibility_location: PresentedLocation,
    ) -> Self {
        let physical_profile = PhysicalTerminalProfile::conservative(geometry);
        Self {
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
            pending_presentation_batch: None,
        }
    }

    #[must_use]
    pub(super) const fn is_scheduled(&self) -> bool {
        self.output_scheduler.is_some()
    }

    #[must_use]
    pub(super) fn scheduled_output_pending_bytes(&self) -> usize {
        self.output_scheduler
            .as_ref()
            .map_or(0, OutputScheduler::pending_bytes)
    }

    #[must_use]
    pub(super) const fn compositor_transition_retry_pending(&self) -> bool {
        self.compositor_transition_retry.is_some()
    }

    #[must_use]
    pub(super) fn last_render_strategy(&self) -> crate::presentation::RenderStrategy {
        self.scene_renderer.last_strategy()
    }

    #[must_use]
    pub(super) fn application_synchronization_holds_output(&self) -> bool {
        self.output_scheduler
            .as_ref()
            .is_some_and(OutputScheduler::application_synchronization_holds_output)
    }

    /// A live DEC 2026 mode blocks accessibility only while the compositor is
    /// still honoring that transaction. Once the shared watchdog abandons the
    /// epoch, review and speech must not be frozen by the stale parser mode.
    #[must_use]
    pub(super) fn application_synchronization_blocks_stabilization(
        &self,
        transaction_open: bool,
    ) -> bool {
        transaction_open
            && self
                .output_scheduler
                .as_ref()
                .is_none_or(|scheduler| !scheduler.application_synchronization_is_ignored())
    }

    #[must_use]
    pub(super) fn outstanding_startup_primary_device_attributes_replies(&self) -> usize {
        self.startup_probe_broker.as_ref().map_or(0, |broker| {
            broker.outstanding_primary_device_attributes_replies()
        })
    }

    pub(super) fn notify_scheduled_output_writable(&mut self) {
        if let Some(scheduler) = &mut self.output_scheduler {
            scheduler.notify_writable();
        }
    }

    #[must_use]
    pub(super) fn color_wait_pending(&self, now_ms: u128) -> bool {
        self.startup_probe_broker
            .as_ref()
            .is_some_and(|broker| broker.color_wait_pending(now_ms))
    }

    #[must_use]
    pub(super) fn next_deadline_ms(&self, now_ms: u128) -> Option<u128> {
        let output_deadline = self
            .output_scheduler
            .as_ref()
            .and_then(OutputScheduler::next_deadline_ms);
        let probe_deadline = self
            .startup_probe_broker
            .as_ref()
            .and_then(StartupProbeBroker::next_deadline_ms);
        let color_wait_deadline = self
            .startup_probe_broker
            .as_ref()
            .and_then(StartupProbeBroker::color_wait_deadline_ms)
            .filter(|deadline| *deadline > now_ms);
        output_deadline
            .into_iter()
            .chain(probe_deadline)
            .chain(color_wait_deadline)
            .min()
    }

    pub(super) fn ingest_startup_probe_input<'a>(
        &mut self,
        input: &'a [u8],
        now_ms: u128,
    ) -> crate::terminal_protocol::FilteredProbeInput<'a> {
        if let Some(broker) = self.startup_probe_broker.as_mut() {
            broker.ingest_with_provenance(input, now_ms)
        } else {
            crate::terminal_protocol::FilteredProbeInput::unbuffered(input)
        }
    }

    pub(super) fn finish_startup_probe_if_timed_out(&mut self, now_ms: u128) -> Vec<u8> {
        self.startup_probe_broker
            .as_mut()
            .map(|broker| broker.finish_if_timed_out(now_ms))
            .unwrap_or_default()
    }

    pub(super) fn rewrite_virtual_color_replies(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        self.physical_profile
            .virtual_terminal_colors()
            .map(|colors| crate::terminal_protocol::rewrite_virtual_color_replies(bytes, colors))
    }

    pub(super) fn enqueue_terminal_effect(
        &mut self,
        source: SurfaceId,
        event: &crate::terminal::TerminalEvent,
        now_ms: u128,
    ) {
        if let Some(scheduler) = &mut self.output_scheduler {
            scheduler.enqueue_terminal_effect(source, event.clone(), now_ms);
        }
    }

    pub(super) fn set_physical_profile(
        &mut self,
        profile: PhysicalTerminalProfile,
        view_stack: &mut views::ViewStack,
    ) {
        let colors = profile.virtual_terminal_colors();
        if colors != self.physical_profile.virtual_terminal_colors()
            && let Some(colors) = colors
        {
            view_stack.set_virtual_terminal_colors(colors);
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

    pub(super) fn enable_output_scheduler(
        &mut self,
        config: OutputSchedulerConfig,
        view_stack: &mut views::ViewStack,
    ) {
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
        view_stack.enable_presentation_tracking();
        self.presented_accessibility_view = Some(view_stack.logical_active_view_id());
    }

    pub(super) fn configure_physical_terminal(&mut self, focus_was_enabled: Option<bool>) {
        self.physical_lifecycle = PhysicalTerminalLifecycle::new(focus_was_enabled);
        self.physical_lifecycle
            .set_keyboard_protocol(PhysicalKeyboardProtocol::for_kitty_support(
                self.physical_profile.kitty_keyboard,
            ));
    }

    pub(super) fn refresh_probed_profile(
        &mut self,
        view_stack: &mut views::ViewStack,
    ) -> Option<crate::presentation::LifecycleTransaction> {
        let profile = self
            .startup_probe_broker
            .as_ref()
            .map(StartupProbeBroker::profile)
            .filter(|profile| *profile != &self.physical_profile)
            .cloned()?;
        let keyboard_protocol_changed =
            profile.kitty_keyboard != self.physical_profile.kitty_keyboard;
        self.set_physical_profile(profile, view_stack);
        keyboard_protocol_changed.then(|| self.physical_lifecycle.reconfigure_keyboard_protocol())
    }

    pub(super) fn start_capability_probes(
        &mut self,
        term_out: &mut dyn Write,
        now_ms: u128,
    ) -> Result<()> {
        let mut broker =
            StartupProbeBroker::new(self.physical_profile.clone(), ProbePolicy::safe(), now_ms);
        let queries = broker.startup_queries();
        self.emit_physical_bytes(
            term_out,
            ScheduledOutputClass::Control,
            &queries,
            now_ms,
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
        now_ms: u128,
        context: &'static str,
    ) -> Result<()> {
        if let Some(scheduler) = &mut self.output_scheduler {
            scheduler.enqueue_bytes(class, bytes.to_vec(), now_ms);
            return Ok(());
        }
        term_out.write_all(bytes).with_context(|| context)?;
        term_out.flush().with_context(|| context)
    }

    pub(super) fn emit_physical_bells(
        &mut self,
        term_out: &mut dyn Write,
        count: usize,
        now_ms: u128,
    ) -> Result<()> {
        if let Some(scheduler) = &mut self.output_scheduler {
            scheduler.enqueue_bell(count, now_ms);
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

    pub(super) fn begin_pty_presentation_batch(&mut self) {
        debug_assert!(self.pending_presentation_batch.is_none());
        self.pending_presentation_batch = Some(PendingPresentationBatch::default());
    }

    pub(super) fn cancel_pty_presentation_batch(&mut self) {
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

    pub(super) fn presented_accessibility_model_mut<'a>(
        &self,
        view_stack: &'a mut views::ViewStack,
    ) -> &'a mut View {
        if let Some(view_id) = self.presented_accessibility_view
            && view_stack.contains_view_id(view_id)
        {
            return view_stack
                .model_by_id_mut(view_id)
                .expect("a checked presented accessibility view must remain addressable");
        }
        view_stack.active_mut().model()
    }

    pub(super) fn logical_accessibility_view_is_presented(
        &self,
        view_stack: &mut views::ViewStack,
    ) -> bool {
        if self.output_scheduler.is_none() {
            return true;
        }
        let Some(presented) = self.presented_accessibility_view else {
            return false;
        };
        if presented != view_stack.logical_active_view_id() {
            return false;
        }
        view_stack
            .model_by_id_mut(presented)
            .is_some_and(|view| !view.accessibility_awaiting_presentation())
    }

    pub(super) fn accessibility_announcement_ready(
        &self,
        view_stack: &mut views::ViewStack,
    ) -> bool {
        self.pending_presentation_batch.is_none()
            && self.logical_accessibility_view_is_presented(view_stack)
            && self
                .output_scheduler
                .as_ref()
                .is_none_or(|scheduler| !scheduler.has_render_work())
    }

    pub(super) fn active_presented_update_status(
        &self,
        view_stack: &mut views::ViewStack,
    ) -> PresentedUpdateStatus {
        if self.output_scheduler.is_none() || view_stack.has_overlay() {
            return PresentedUpdateStatus::default();
        }
        let logical_view = view_stack.logical_active_view_id();
        if self.presented_accessibility_view != Some(logical_view) {
            return PresentedUpdateStatus::default();
        }
        let Some(view) = view_stack.model_by_id_mut(logical_view) else {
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

    pub(super) fn retained_accessibility_view_ids(&self) -> Vec<ViewId> {
        let mut retained = self
            .output_scheduler
            .as_ref()
            .map_or_else(Vec::new, OutputScheduler::retained_accessibility_view_ids);
        if let Some(presented) = self.presented_accessibility_view {
            retained.push(presented);
        }
        retained.sort_unstable();
        retained.dedup();
        retained
    }

    pub(super) fn composed_scene_with_bells(
        &self,
        view_stack: &mut views::ViewStack,
        bell_count: usize,
    ) -> Result<Scene> {
        let parser_synchronization_open = view_stack.presented_holds_synchronized_output();
        let application_synchronization_held = parser_synchronization_open
            && self
                .output_scheduler
                .as_ref()
                .is_none_or(|scheduler| !scheduler.application_synchronization_is_ignored());
        let application_model = if view_stack.has_overlay()
            || (view_stack.compositor_transition_pending() && application_synchronization_held)
        {
            ApplicationPresentationModel::Committed
        } else {
            ApplicationPresentationModel::Live
        };
        self.composed_scene_with_bells_and_model(view_stack, bell_count, application_model)
    }

    fn composed_scene_with_bells_and_model(
        &self,
        view_stack: &mut views::ViewStack,
        bell_count: usize,
        application_model: ApplicationPresentationModel,
    ) -> Result<Scene> {
        let scheduled = self.output_scheduler.is_some();
        let has_overlay = view_stack.has_overlay();
        // A modal popup can own presses while the underlying application
        // still owns releases. Keep the physical terminal reporting them.
        let retained_keyboard_flags = if has_overlay {
            view_stack
                .active_mut()
                .as_any()
                .downcast_ref::<views::PopupView>()
                .map_or(0, views::PopupView::retained_keyboard_flags)
        } else {
            0
        };
        let root_geometry = view_stack.root_mut().model().live_screen().geometry;
        if let Some(connection) = view_stack.presented_tmux_connection_mut()
            && connection.is_ready()
            && !connection.is_showing_portal()
        {
            let mut scene = match application_model {
                ApplicationPresentationModel::Live => connection.composed_scene(root_geometry)?,
                ApplicationPresentationModel::Committed => {
                    connection.composed_committed_scene(root_geometry)?
                }
            };
            if scheduled {
                for pane in &mut scene.panes {
                    pane.snapshot.modes.synchronized_output = false;
                }
            }
            scene.effects.bell_count = bell_count;
            if !has_overlay {
                if let CursorOwner::Pane(active) = scene.cursor_owner
                    && let Some(pane) = scene.panes.iter_mut().find(|pane| pane.id == active)
                {
                    pane.snapshot.modes.bracketed_paste = true;
                }
                return Ok(scene);
            }

            let presentation_screen = self.presented_scene.screen();
            let overlay_snapshots = view_stack.overlay_snapshots();
            for (index, mut overlay) in overlay_snapshots.into_iter().enumerate() {
                overlay.screen = presentation_screen;
                if scheduled {
                    overlay.modes.synchronized_output = false;
                }
                let id = SurfaceId(u64::try_from(index).unwrap_or(u64::MAX).saturating_add(2));
                scene.overlays.push(SceneOverlay::new(
                    SceneSurface::new(id, GridPoint::new(0, 0), overlay),
                    i32::try_from(index).unwrap_or(i32::MAX),
                ));
                scene.cursor_owner = CursorOwner::Overlay(id);
            }
            if let Some(active) = scene.overlays.last_mut() {
                active.surface.snapshot.modes.focus_reporting = true;
                active.surface.snapshot.modes.bracketed_paste = true;
                active.surface.snapshot.modes.kitty_keyboard_flags |= retained_keyboard_flags;
            }
            view_stack.append_overlay_media(&mut scene)?;
            return Ok(scene);
        }
        let mut snapshots = match application_model {
            ApplicationPresentationModel::Live => view_stack.live_snapshots(),
            ApplicationPresentationModel::Committed => {
                view_stack.committed_presentation_snapshots()
            }
        }
        .into_iter();
        let mut root = snapshots
            .next()
            .expect("view stack always contains a root surface");
        let geometry = root.geometry;
        let root_screen = root.screen;
        let presentation_screen = if view_stack.has_overlay() {
            self.presented_scene.screen()
        } else {
            root_screen
        };
        let title = root.title.clone();
        let working_directory = root.working_directory.clone();
        if scheduled {
            root.modes.synchronized_output = false;
        }
        let root_id = SurfaceId(1);
        let mut scene = Scene::new(geometry);
        scene
            .panes
            .push(SceneSurface::new(root_id, GridPoint::new(0, 0), root));

        let mut active_id = root_id;
        for (index, mut overlay) in snapshots.enumerate() {
            // An overlay stays on the physical screen that was active when it
            // became visible. A hidden application's primary/alternate-screen
            // transition is presented only after the overlay is dismissed.
            overlay.screen = presentation_screen;
            if scheduled {
                overlay.modes.synchronized_output = false;
            }
            let id = SurfaceId(u64::try_from(index).unwrap_or(u64::MAX).saturating_add(2));
            scene.overlays.push(SceneOverlay::new(
                SceneSurface::new(id, GridPoint::new(0, 0), overlay),
                i32::try_from(index).unwrap_or(i32::MAX),
            ));
            active_id = id;
        }

        // Lector owns outer focus reporting and paste framing. The child's
        // source engine still determines how Lector sends input to it.
        if let Some(active) = if scene.overlays.is_empty() {
            scene.panes.first_mut()
        } else {
            scene
                .overlays
                .last_mut()
                .map(|overlay| &mut overlay.surface)
        } {
            active.snapshot.modes.focus_reporting = true;
            active.snapshot.modes.bracketed_paste = true;
            active.snapshot.modes.kitty_keyboard_flags |= retained_keyboard_flags;
        }
        scene.cursor_owner = if scene.overlays.is_empty() {
            CursorOwner::Pane(active_id)
        } else {
            CursorOwner::Overlay(active_id)
        };
        scene.effects.title = title;
        scene.effects.working_directory = working_directory;
        scene.effects.bell_count = bell_count;
        match application_model {
            ApplicationPresentationModel::Live => view_stack.append_live_media(&mut scene)?,
            ApplicationPresentationModel::Committed => {
                view_stack.append_committed_presentation_media(&mut scene)?
            }
        }
        Ok(scene)
    }

    pub(super) fn render_prepared_scene(
        &mut self,
        view_stack: &mut views::ViewStack,
        term_out: &mut dyn Write,
        request: RenderSceneRequest,
        clock: &dyn Clock,
        log_enabled: bool,
    ) -> Result<RenderPreparedOutcome> {
        let RenderSceneRequest {
            bell_count,
            synchronization,
            mut scene,
            mut damage,
        } = request;
        let scheduled = self.output_scheduler.is_some();
        scene.effects.bell_count = if scheduled { 0 } else { bell_count };
        if let Some(scheduler) = &self.output_scheduler {
            if scheduler.has_started_render_work() {
                // A full reconstruction follows the started render without
                // depending on its not-yet-confirmed predicted shadow.
                self.scene_renderer.invalidate();
                damage = SceneDamage::Full;
            } else if scheduler.has_render_work()
                && !matches!(
                    damage,
                    SceneDamage::Full | SceneDamage::Resize { .. } | SceneDamage::Surfaces(_)
                )
            {
                // Replacing unstarted output diffs against the last confirmed
                // scene. The latest model damage excludes changes queued by
                // earlier updates, so compare the whole viewport to retain all
                // unpresented changes, including on a cursor-only update.
                damage = SceneDamage::regions([crate::presentation::GridRect::new(
                    GridPoint::new(0, 0),
                    scene.geometry.rows,
                    scene.geometry.cols,
                )]);
            }
        }
        let presented_application_synchronized = view_stack.presented_holds_synchronized_output();
        let compositor_overlay_visible = view_stack.has_overlay();
        let compositor_bypass_requested =
            compositor_overlay_visible || synchronization.compositor_transition.is_some();
        let compensate_compositor_effects = scheduled
            && (synchronization.compositor_transition.is_some()
                || (compositor_overlay_visible && presented_application_synchronized));
        let title_effect = (scheduled
            && (compensate_compositor_effects
                || scene.effects.title.as_deref() != self.presented_scene.title()))
        .then(|| {
            crate::terminal::TerminalEvent::TitleChanged(
                scene.effects.title.clone().unwrap_or_default(),
            )
        });
        let working_directory_effect = (scheduled
            && (compensate_compositor_effects
                || scene.effects.working_directory.as_deref()
                    != self.presented_scene.working_directory()))
        .then(|| {
            crate::terminal::TerminalEvent::WorkingDirectoryChanged(
                scene.effects.working_directory.clone().unwrap_or_default(),
            )
        });
        let batch = self
            .scene_renderer
            .render(&scene, &damage, &self.presented_scene)?;
        if let Some(scheduler) = &mut self.output_scheduler {
            let application_synchronization_timed_out =
                scheduler.application_synchronization_is_ignored();
            let accessibility = view_stack.capture_presentation_bundle(
                !compositor_overlay_visible
                    && (synchronization.compositor_transition.is_none()
                        || !presented_application_synchronized
                        || application_synchronization_timed_out),
            );
            if let Some(effect) = title_effect {
                let title_view = match accessibility.active_location.as_ref() {
                    Some(PresentedLocation::Terminal { view_id, .. }) => Some(*view_id),
                    _ => None,
                };
                scheduler.enqueue_terminal_effect_for_view(
                    ROOT_SOURCE,
                    effect,
                    title_view,
                    clock.now_ms(),
                );
            }
            if let Some(effect) = working_directory_effect {
                scheduler.enqueue_terminal_effect(ROOT_SOURCE, effect, clock.now_ms());
            }
            // Aggregate every currently presented terminal surface. One tmux
            // pane's ordinary update must not release another visible pane's
            // open transaction. An opaque Lector overlay may bypass the hold,
            // but it does not erase the underlying epoch or its timeout.
            scheduler.observe_application_synchronization(
                presented_application_synchronized,
                synchronization.opened,
                synchronization.activity,
                clock.now_ms(),
            );
            scheduler.set_application_synchronization_bypassed(compositor_bypass_requested);
            let render_outcome =
                scheduler.enqueue_render_with_accessibility(batch, accessibility, clock.now_ms());
            let accepted_bypass_generation = (render_outcome
                != crate::output_scheduler::EnqueueOutcome::DroppedForCapacity
                && compositor_bypass_requested
                && presented_application_synchronized)
                .then(|| scheduler.application_synchronization_bypass_generation())
                .flatten();
            let capacity_will_drain = scheduler.pending_bytes() != 0 || scheduler.has_render_work();
            if render_outcome != crate::output_scheduler::EnqueueOutcome::DroppedForCapacity {
                scheduler.enqueue_bell(bell_count, clock.now_ms());
            }
            if render_outcome == crate::output_scheduler::EnqueueOutcome::DroppedForCapacity {
                self.scene_renderer.invalidate();
                if capacity_will_drain
                    && synchronization.compositor_transition == view_stack.compositor_transition()
                    && synchronization.compositor_transition
                        != self.compositor_transition_retry_attempt
                {
                    self.compositor_transition_retry = synchronization.compositor_transition;
                }
                if log_enabled {
                    crate::diagnostics::event(
                        "app",
                        "event",
                        "discarded physical render which exceeded the scheduler budget",
                    );
                }
            } else {
                if compositor_bypass_requested {
                    self.compositor_transition_bypass_owner =
                        accepted_bypass_generation.zip(synchronization.compositor_transition);
                }
                if let Some(transition) = synchronization.compositor_transition {
                    if self.compositor_transition_retry == Some(transition) {
                        self.compositor_transition_retry = None;
                    }
                    if !presented_application_synchronized {
                        // With no application transaction to hold a
                        // replacement, every subsequent live scene is also
                        // committed. The accepted render therefore completes
                        // the compositor handoff logically even though its
                        // physical flush is asynchronous.
                        view_stack.complete_compositor_transition(transition);
                    }
                }
            }
            return Ok(RenderPreparedOutcome {
                confirm_presented_tmux_pane: false,
                prune_retired_accessibility_views: true,
            });
        }
        for transaction in &batch.transactions {
            if let Err(error) = term_out.write_all(&transaction.bytes) {
                self.scene_renderer.invalidate();
                return Err(error).context("write terminal scene");
            }
        }
        if let Err(error) = term_out.flush() {
            self.scene_renderer.invalidate();
            return Err(error).context("flush terminal scene");
        }
        self.presented_bell_count = self
            .presented_bell_count
            .saturating_add(u64::try_from(bell_count).unwrap_or(u64::MAX));
        self.scene_renderer.confirm(&batch.predicted);
        self.presented_scene = batch.predicted;
        self.presented_accessibility_location = view_stack.active_accessibility_location(true);
        if let Some(transition) = synchronization.compositor_transition {
            view_stack.complete_compositor_transition(transition);
        }
        Ok(RenderPreparedOutcome {
            confirm_presented_tmux_pane: true,
            prune_retired_accessibility_views: false,
        })
    }

    pub(super) fn drain_scheduled_output(
        &mut self,
        view_stack: &mut views::ViewStack,
        tmux: &mut TmuxCoordinator,
        now_ms: u128,
        force: bool,
        log_enabled: bool,
        term_out: &mut dyn Write,
    ) -> Result<DrainOutcome> {
        let Some(scheduler) = &mut self.output_scheduler else {
            return Ok(DrainOutcome {
                report: DrainReport::default(),
                rebase_stabilization_context: None,
                needs_authoritative_rerender: false,
            });
        };
        let report = match scheduler.drain_ready(now_ms, force, term_out) {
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
            view_stack.apply_presented_bundle(&completed.accessibility);
            tmux.confirm_presented_pane(view_stack, completed.accessibility.active_tmux_pane);
            if let Some(active_view) = completed.accessibility.active_view {
                self.presented_accessibility_view = Some(active_view);
            }
            if let Some(location) = &completed.accessibility.active_location {
                self.presented_accessibility_location.clone_from(location);
            }
            if log_enabled {
                let revision = completed
                    .accessibility
                    .frames
                    .iter()
                    .find(|frame| Some(frame.view_id) == completed.accessibility.active_view)
                    .map_or(0, |frame| frame.revision.0);
                crate::diagnostics::event(
                    "latency",
                    "presentation-flushed",
                    &format!(
                        "active_view={:?} revision={revision}",
                        completed.accessibility.active_view
                    ),
                );
            }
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
        let mut rebase_stabilization_context = None;
        if !application_synchronization_ignored {
            self.pending_synchronization_timeout_stabilization = false;
        } else if self.pending_synchronization_timeout_stabilization
            && !report.completed_renders.is_empty()
            && !view_stack.has_overlay()
        {
            // The watchdog releases pixels and accessibility together. Begin
            // the ordinary quiet/hard fallback at that receipt rather than at
            // the much older hidden PTY output, which would otherwise speak a
            // partial frame immediately upon fail-open.
            let update = self.active_presented_update_status(view_stack);
            if let Some(context) = update.context.filter(|_| update.finalization_pending) {
                rebase_stabilization_context = Some(context);
                self.pending_synchronization_timeout_stabilization = false;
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
            view_stack.complete_compositor_transition(transition);
        }
        if self.compositor_transition_retry.is_some()
            && self.compositor_transition_retry != view_stack.compositor_transition()
        {
            self.compositor_transition_retry = None;
        }
        let compositor_transition_retry_ready = self.compositor_transition_retry.is_some()
            && self
                .output_scheduler
                .as_ref()
                .is_none_or(|scheduler| !scheduler.has_render_work());
        let timed_out_application_needs_render = report.synchronization_timed_out
            && !view_stack.has_overlay()
            && self
                .output_scheduler
                .as_ref()
                .is_none_or(|scheduler| !scheduler.has_render_work());
        Ok(DrainOutcome {
            report,
            rebase_stabilization_context,
            needs_authoritative_rerender: compositor_transition_retry_ready
                || timed_out_application_needs_render,
        })
    }

    pub(super) fn prepare_authoritative_transition_rerender(&mut self) {
        self.compositor_transition_retry_attempt = self.compositor_transition_retry.take();
        self.scene_renderer.invalidate();
    }

    pub(super) fn finish_authoritative_transition_rerender(&mut self) {
        self.compositor_transition_retry_attempt = None;
    }
}
