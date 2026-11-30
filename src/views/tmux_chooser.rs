use super::{
    Result, TmuxConnectionView, ViewAction, ViewController, ViewKind,
    text_input::{truncate_display_width, visible_input_window},
};
use crate::{
    line_editor::{EditorAction, LineEditor},
    screen_reader::ScreenReader,
    terminal_input::KeyInput,
    tmux_control::CommandStatus,
    tmux_model::{Pane, PaneId, SessionId, TmuxPaneIdentity, TmuxTopology, WindowId},
    tmux_prefix::ChooseTree,
    view::View,
};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    io::Write,
};
use terminput::KeyCode;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TmuxChooserTarget {
    Session(SessionId),
    Window(WindowId),
    Pane(PaneId),
    WindowPane(WindowId, PaneId),
    PendingPane(TmuxPaneIdentity),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TmuxChooserScope {
    Sessions,
    Windows(SessionId),
    Panes(SessionId, WindowId),
    PendingPanes,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ChooserItem {
    target: TmuxChooserTarget,
    label: String,
}

#[derive(Clone, Copy)]
pub(crate) enum TmuxTreeQuery {
    Filter,
    Labels,
}

struct TmuxTreeRows {
    pending: usize,
    matching: Option<BTreeSet<TmuxChooserTarget>>,
    labels: Option<BTreeMap<TmuxChooserTarget, String>>,
    error: Option<&'static str>,
}

impl TmuxTreeRows {
    fn status(&self) -> Option<&'static str> {
        if let Some(error) = self.error {
            Some(error)
        } else if self.pending != 0 {
            Some("loading tmux chooser rows")
        } else {
            None
        }
    }
}

impl TmuxChooserTarget {
    fn parse(id: &str) -> Option<Self> {
        let (kind, number) = id.split_at_checked(1)?;
        if !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let number = number.parse().ok()?;
        match kind {
            "$" => Some(Self::Session(SessionId(number))),
            "@" => Some(Self::Window(WindowId(number))),
            "%" => Some(Self::Pane(PaneId(number))),
            _ => None,
        }
    }
}

pub struct TmuxChooserView {
    view: View,
    title: String,
    connection_id: Option<u64>,
    scope: TmuxChooserScope,
    items: Vec<ChooserItem>,
    expanded_windows: BTreeSet<WindowId>,
    tree_rows: Option<TmuxTreeRows>,
    editor: LineEditor,
    selected: Option<TmuxChooserTarget>,
    viewport_start: usize,
}

impl TmuxChooserView {
    #[must_use]
    pub fn sessions(rows: u16, cols: u16, connection_id: u64, topology: &TmuxTopology) -> Self {
        Self::new(
            rows,
            cols,
            connection_id,
            "tmux sessions",
            TmuxChooserScope::Sessions,
            topology.attached_session().map(TmuxChooserTarget::Session),
            topology,
        )
    }

    #[must_use]
    pub fn windows(rows: u16, cols: u16, connection_id: u64, topology: &TmuxTopology) -> Self {
        let session_id = topology.attached_session().unwrap_or(SessionId(u64::MAX));
        let selected = topology
            .session(session_id)
            .and_then(|session| session.active_window)
            .map(TmuxChooserTarget::Window);
        Self::new(
            rows,
            cols,
            connection_id,
            "tmux windows",
            TmuxChooserScope::Windows(session_id),
            selected,
            topology,
        )
    }

    #[must_use]
    pub fn panes(rows: u16, cols: u16, connection_id: u64, topology: &TmuxTopology) -> Self {
        let session_id = topology.attached_session().unwrap_or(SessionId(u64::MAX));
        let window_id = topology
            .session(session_id)
            .and_then(|session| session.active_window)
            .unwrap_or(WindowId(u64::MAX));
        let selected = topology
            .window(window_id)
            .and_then(|window| window.active_pane)
            .map(TmuxChooserTarget::Pane);
        Self::new(
            rows,
            cols,
            connection_id,
            "tmux panes",
            TmuxChooserScope::Panes(session_id, window_id),
            selected,
            topology,
        )
    }

    fn new(
        rows: u16,
        cols: u16,
        connection_id: u64,
        title: &str,
        scope: TmuxChooserScope,
        selected: Option<TmuxChooserTarget>,
        topology: &TmuxTopology,
    ) -> Self {
        let mut chooser = Self::empty(rows, cols, Some(connection_id), title, scope, selected);
        chooser.sync_rows(topology, None, true);
        chooser
    }

    fn empty(
        rows: u16,
        cols: u16,
        connection_id: Option<u64>,
        title: &str,
        scope: TmuxChooserScope,
        selected: Option<TmuxChooserTarget>,
    ) -> Self {
        Self {
            view: View::new(rows, cols),
            title: title.to_owned(),
            connection_id,
            scope,
            items: Vec::new(),
            expanded_windows: BTreeSet::new(),
            tree_rows: None,
            editor: LineEditor::new(),
            selected,
            viewport_start: 0,
        }
    }

    pub(crate) fn pending_panes(
        rows: u16,
        cols: u16,
        items: &[(TmuxPaneIdentity, String)],
    ) -> Self {
        let mut chooser = Self::empty(
            rows,
            cols,
            None,
            "pending panes",
            TmuxChooserScope::PendingPanes,
            None,
        );
        chooser.sync_pending_panes(items);
        chooser.reconcile_selection(true);
        chooser.render();
        chooser
    }

    pub(crate) fn is_pending_panes(&self) -> bool {
        self.scope == TmuxChooserScope::PendingPanes
    }

    pub(crate) fn sync_pending_panes(&mut self, rows: &[(TmuxPaneIdentity, String)]) -> bool {
        let items = rows
            .iter()
            .map(|(identity, label)| ChooserItem {
                target: TmuxChooserTarget::PendingPane(*identity),
                label: label.clone(),
            })
            .collect::<Vec<_>>();
        if self.items == items {
            return false;
        }
        self.items = items;
        self.reconcile_selection(false);
        self.render();
        true
    }

    #[must_use]
    pub fn connection_id(&self) -> Option<u64> {
        self.connection_id
    }

    #[must_use]
    pub fn selected_target(&self) -> Option<TmuxChooserTarget> {
        self.selected
    }

    fn tree_scope_error(&self, topology: &TmuxTopology) -> Option<&'static str> {
        let (session_id, chosen_window) = match self.scope {
            TmuxChooserScope::Sessions | TmuxChooserScope::PendingPanes => return None,
            TmuxChooserScope::Windows(session_id) => (session_id, None),
            TmuxChooserScope::Panes(session_id, window_id) => (session_id, Some(window_id)),
        };
        let mut seen = BTreeSet::new();
        let ambiguous = topology
            .session(session_id)?
            .windows
            .values()
            .filter(|window_id| chosen_window.is_none_or(|chosen| chosen == **window_id))
            .any(|window_id| !seen.insert(*window_id));
        ambiguous.then_some(
            "custom tmux filters and formats require unique window links in this session",
        )
    }

    pub(crate) fn begin_tree_queries(
        &mut self,
        options: ChooseTree,
        topology: &TmuxTopology,
    ) -> std::result::Result<Vec<(TmuxTreeQuery, Vec<u8>)>, &'static str> {
        if options.filter.is_none() && options.format.is_none() {
            return Ok(Vec::new());
        }
        if let Some(error) = self.tree_scope_error(topology) {
            return Err(error);
        }
        let mut queries = Vec::new();
        let (id, panes, rows) = match self.scope {
            TmuxChooserScope::Sessions => (
                "#{session_id}",
                "list-panes -a".to_owned(),
                "list-sessions".to_owned(),
            ),
            TmuxChooserScope::Windows(session_id) => (
                "#{window_id}",
                format!("list-panes -s -t '${}'", session_id.0),
                format!("list-windows -t '${}'", session_id.0),
            ),
            TmuxChooserScope::Panes(session_id, window_id) => {
                // A linked window may have different session/index formats.
                let panes = format!("list-panes -t '${}:@{}'", session_id.0, window_id.0);
                ("#{pane_id}", panes.clone(), panes)
            }
            TmuxChooserScope::PendingPanes => return Err("pending panes use Lector's pane state"),
        };
        if let Some(filter) = options.filter {
            // tmux filters the tree on each pane. Parent rows survive when any
            // of their descendants matches, even if the active pane does not.
            queries.push((
                TmuxTreeQuery::Filter,
                format!("{panes} -f {filter} -F '{id}'\n").into_bytes(),
            ));
        }
        if let Some(format) = options.format {
            // Prepend an ID in the same tmux argument. The label may be empty
            // or identical for several rows and never supplies the target ID.
            queries.push((
                TmuxTreeQuery::Labels,
                format!("{rows} -F 'R {id} '{format}\n").into_bytes(),
            ));
        }
        self.tree_rows = Some(TmuxTreeRows {
            pending: queries.len(),
            matching: None,
            labels: None,
            error: None,
        });
        self.sync_topology(topology);
        Ok(queries)
    }

    pub(crate) fn apply_tree_reply(
        &mut self,
        kind: TmuxTreeQuery,
        status: CommandStatus,
        output: &[Vec<u8>],
        topology: &TmuxTopology,
        connection: &TmuxConnectionView,
    ) -> Option<String> {
        let rows = self.tree_rows.as_mut()?;
        if rows.error.is_some() {
            return None;
        }
        let parsed = status == CommandStatus::Success
            && match kind {
                TmuxTreeQuery::Filter => {
                    rows.matching = output
                        .iter()
                        .map(|line| TmuxChooserTarget::parse(std::str::from_utf8(line).ok()?))
                        .collect();
                    rows.matching.is_some()
                }
                TmuxTreeQuery::Labels => {
                    let mut labels = BTreeMap::new();
                    let valid = output.iter().all(|line| {
                        let Some((target, label)) = parse_tree_label(line) else {
                            return false;
                        };
                        labels.insert(target, label).is_none()
                    });
                    rows.labels = valid.then_some(labels);
                    valid
                }
            };
        if !parsed {
            rows.error = Some("tmux could not evaluate the chooser format or filter");
        }
        rows.pending -= 1;
        if rows.error.is_none() && rows.pending != 0 {
            return None;
        }
        self.sync_rows(topology, Some(connection), true);
        Some(
            self.selected_label()
                .unwrap_or_else(|| self.empty_text())
                .to_owned(),
        )
    }

    pub fn sync_topology(&mut self, topology: &TmuxTopology) {
        self.sync_connection(topology, None);
    }

    pub(crate) fn sync_connection(
        &mut self,
        topology: &TmuxTopology,
        connection: Option<&TmuxConnectionView>,
    ) -> bool {
        self.sync_rows(topology, connection, false)
    }

    fn sync_rows(
        &mut self,
        topology: &TmuxTopology,
        connection: Option<&TmuxConnectionView>,
        select_first: bool,
    ) -> bool {
        if self.is_pending_panes() {
            return false;
        }
        if self.tree_rows.is_some()
            && let Some(error) = self.tree_scope_error(topology)
            && let Some(rows) = &mut self.tree_rows
        {
            rows.error = Some(error);
        }
        if self
            .tree_rows
            .as_ref()
            .and_then(TmuxTreeRows::status)
            .is_some()
        {
            self.items.clear();
            self.render();
            return true;
        }
        let mut items = match self.scope {
            TmuxChooserScope::Sessions => topology
                .sessions()
                .values()
                .map(|session| ChooserItem {
                    target: TmuxChooserTarget::Session(session.id),
                    label: format!("{}{} {}", '$', session.id.0, session.name),
                })
                .collect(),
            TmuxChooserScope::Windows(session_id) => {
                let mut panes_by_window = BTreeMap::<WindowId, Vec<&Pane>>::new();
                for pane in topology.panes().values() {
                    panes_by_window
                        .entry(pane.window_id)
                        .or_default()
                        .push(pane);
                }
                for panes in panes_by_window.values_mut() {
                    panes.sort_by_key(|pane| (pane.index, pane.id));
                }
                let mut items = Vec::new();
                let windows = topology
                    .session(session_id)
                    .into_iter()
                    .flat_map(|session| &session.windows);
                for (index, window_id) in windows {
                    if topology.is_internal_window_link(session_id, *index, *window_id) {
                        continue;
                    }
                    let Some(window) = topology.window(*window_id) else {
                        continue;
                    };
                    let panes = panes_by_window
                        .get(window_id)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let mut label = format!("@{}", window_id.0);
                    // An explicit native row format retains its row identity and text.
                    if self
                        .tree_rows
                        .as_ref()
                        .is_some_and(|rows| rows.labels.is_some())
                    {
                        label.push_str(&format!(" {index} {}", window.name));
                    } else if let Some(pane) = window.active_pane.and_then(|id| topology.pane(id)) {
                        let (title, program) = pane_location(pane, connection);
                        if !window.name.is_empty()
                            && !window.name.eq_ignore_ascii_case(title)
                            && !program
                                .name
                                .as_ref()
                                .is_some_and(|name| window.name.eq_ignore_ascii_case(name))
                        {
                            label.push(' ');
                            label.push_str(&window.name);
                        }
                        label.push(' ');
                        label.push_str(&describe_pane(&program, title, *index, pane, panes.len()));
                    } else {
                        label.push_str(&format!(" {index}"));
                        if !window.name.is_empty() {
                            label.push_str(&format!(": {}", window.name));
                        }
                    }
                    items.push(ChooserItem {
                        target: TmuxChooserTarget::Window(*window_id),
                        label: label.replace(char::is_control, " "),
                    });
                    if self.tree_rows.is_none() {
                        items.extend(panes.iter().map(|pane| ChooserItem {
                            target: TmuxChooserTarget::WindowPane(*window_id, pane.id),
                            label: format!(
                                "  {}",
                                pane_label(pane, *index, panes.len(), connection)
                            ),
                        }));
                    }
                }
                items
            }
            TmuxChooserScope::Panes(session_id, window_id) => topology
                .session(session_id)
                .and_then(|session| session.window_index(window_id))
                .into_iter()
                .flat_map(|index| {
                    let panes = window_panes(topology, window_id);
                    let count = panes.len();
                    panes.map(move |pane| (index, count, pane))
                })
                .map(|(index, count, pane)| ChooserItem {
                    target: TmuxChooserTarget::Pane(pane.id),
                    label: if self
                        .tree_rows
                        .as_ref()
                        .is_some_and(|rows| rows.labels.is_some())
                    {
                        format!("%{} {} {}", pane.id.0, pane.index, pane.title)
                    } else {
                        pane_label(pane, index, count, connection)
                    },
                })
                .collect(),
            TmuxChooserScope::PendingPanes => unreachable!("synchronized separately"),
        };
        if let Some(rows) = &self.tree_rows {
            items.retain_mut(|item| {
                if let Some(matching) = &rows.matching
                    && !matching.contains(&item.target)
                {
                    return false;
                }
                if let Some(labels) = &rows.labels {
                    let Some(label) = labels.get(&item.target) else {
                        return false;
                    };
                    if !label.trim().is_empty() {
                        // Native choose-tree also displays row identity
                        // independently of the user-supplied row text.
                        item.label.push(' ');
                        item.label.push_str(label);
                    }
                }
                true
            });
        }
        if self.items == items && !select_first {
            return false;
        }
        self.items = items;
        self.reconcile_selection(select_first);
        self.render();
        true
    }

    fn toggle_window(&mut self, sr: &mut ScreenReader) -> Result<ViewAction> {
        let window_id = match self.selected {
            Some(
                TmuxChooserTarget::Window(window_id) | TmuxChooserTarget::WindowPane(window_id, _),
            ) => window_id,
            _ => return Ok(ViewAction::Bell),
        };
        if !self.items.iter().any(
            |item| matches!(item.target, TmuxChooserTarget::WindowPane(id, _) if id == window_id),
        ) {
            return Ok(ViewAction::Bell);
        }
        if self.expanded_windows.remove(&window_id) {
            self.selected = Some(TmuxChooserTarget::Window(window_id));
        } else {
            self.expanded_windows.insert(window_id);
        }
        self.reconcile_selection(true);
        self.render();
        sr.speak(
            if self.expanded_windows.contains(&window_id) {
                "Window expanded"
            } else {
                "Window collapsed"
            },
            false,
        )?;
        Ok(ViewAction::Redraw)
    }

    fn matching_items(&self) -> Vec<&ChooserItem> {
        let query = self.editor.input().to_lowercase();
        self.items
            .iter()
            .filter(|item| {
                !matches!(item.target, TmuxChooserTarget::WindowPane(window, _) if !self.expanded_windows.contains(&window))
                    && (query.is_empty() || item.label.to_lowercase().contains(&query))
            })
            .collect()
    }

    fn reconcile_selection(&mut self, select_first: bool) {
        let matching = self.matching_items();
        let existing = self
            .selected
            .filter(|target| matching.iter().any(|item| item.target == *target));
        // Initial display or user input can select the first match. Passive
        // updates must never retarget Enter when the selection disappears.
        self.selected = if select_first {
            existing.or_else(|| matching.first().map(|item| item.target))
        } else {
            existing
        };
    }

    fn move_selection(&mut self, delta: isize) -> bool {
        let matching = self.matching_items();
        if matching.is_empty() {
            return false;
        }
        let Some(current) = self.selected else {
            self.selected = matching.first().map(|item| item.target);
            return self.selected.is_some();
        };
        let Some(index) = matching.iter().position(|item| item.target == current) else {
            self.selected = matching.first().map(|item| item.target);
            return self.selected.is_some();
        };
        let next = index.saturating_add_signed(delta);
        if next >= matching.len() || next == index {
            return false;
        }
        self.selected = Some(matching[next].target);
        true
    }

    fn selected_label(&self) -> Option<&str> {
        let selected = self.selected?;
        self.items
            .iter()
            .find(|item| item.target == selected)
            .map(|item| item.label.as_str())
    }

    fn choose(&self) -> ViewAction {
        self.selected
            .filter(|target| self.items.iter().any(|item| item.target == *target))
            .map_or(ViewAction::Bell, |target| match target {
                TmuxChooserTarget::PendingPane(identity) => ViewAction::TmuxChooserSelect {
                    connection_id: identity.connection_id,
                    target,
                },
                _ => ViewAction::TmuxChooserSelect {
                    connection_id: self.connection_id.expect("tmux chooser owns a connection"),
                    target,
                },
            })
    }

    fn apply_editor_action(
        &mut self,
        sr: &mut ScreenReader,
        action: EditorAction,
    ) -> Result<ViewAction> {
        match action {
            EditorAction::Changed => {
                if self
                    .tree_rows
                    .as_ref()
                    .and_then(TmuxTreeRows::status)
                    .is_none()
                {
                    self.reconcile_selection(true);
                }
                self.render();
                if let Some(label) = self.selected_label() {
                    sr.speak(label, false)?;
                }
                Ok(ViewAction::Redraw)
            }
            EditorAction::Submit => Ok(self.choose()),
            EditorAction::Bell => Ok(ViewAction::Bell),
            EditorAction::None => Ok(ViewAction::None),
        }
    }

    fn move_and_announce(&mut self, sr: &mut ScreenReader, delta: isize) -> Result<ViewAction> {
        if !self.move_selection(delta) {
            return Ok(ViewAction::Bell);
        }
        self.render();
        if let Some(label) = self.selected_label() {
            sr.speak(label, false)?;
        }
        Ok(ViewAction::Redraw)
    }

    fn empty_text(&self) -> &'static str {
        if let Some(status) = self.tree_rows.as_ref().and_then(TmuxTreeRows::status) {
            return status;
        }
        match self.scope {
            TmuxChooserScope::Sessions => "no matching sessions",
            TmuxChooserScope::Windows(_) => "no matching windows",
            TmuxChooserScope::Panes(..) => "no matching panes",
            TmuxChooserScope::PendingPanes if self.items.is_empty() => "No pending panes",
            TmuxChooserScope::PendingPanes => "no matching panes",
        }
    }

    fn render(&mut self) {
        let (rows, cols) = self.view.size();
        let (visible_query, query_cursor_width) = visible_input_window(
            self.editor.input(),
            self.editor.cursor(),
            usize::from(cols).saturating_sub(8),
        );
        let mut lines = vec![format!("search: {visible_query}")];
        let item_capacity = usize::from(rows).saturating_sub(2);
        let (matching_len, selected_index) = {
            let matching = self.matching_items();
            (
                matching.len(),
                self.selected
                    .and_then(|selected| matching.iter().position(|item| item.target == selected)),
            )
        };
        if item_capacity == 0 {
            self.viewport_start = 0;
        } else {
            let max_start = matching_len.saturating_sub(item_capacity);
            self.viewport_start = self.viewport_start.min(max_start);
            if let Some(selected_index) = selected_index {
                if selected_index < self.viewport_start {
                    self.viewport_start = selected_index;
                } else if selected_index >= self.viewport_start.saturating_add(item_capacity) {
                    self.viewport_start = selected_index
                        .saturating_add(1)
                        .saturating_sub(item_capacity)
                        .min(max_start);
                }
            }
        }
        let matching = self.matching_items();
        if matching.is_empty() && item_capacity > 0 {
            lines.push(self.empty_text().to_owned());
        } else {
            for item in matching
                .into_iter()
                .skip(self.viewport_start)
                .take(item_capacity)
            {
                lines.push(item.label.clone());
            }
        }
        if rows > 1 {
            let help =
                if matches!(self.scope, TmuxChooserScope::Windows(_)) && self.tree_rows.is_none() {
                    "Up/Down select, Tab expand/collapse, Enter choose, Escape cancel"
                } else {
                    "Up/Down select, Enter choose, Escape cancel"
                };
            lines.push(help.to_owned());
        }
        let mut bytes = b"\x1b[2J\x1b[H".to_vec();
        for (index, line) in lines.into_iter().take(usize::from(rows)).enumerate() {
            if index > 0 {
                bytes.extend_from_slice(b"\r\n");
            }
            bytes.extend_from_slice(truncate_display_width(&line, usize::from(cols)).as_bytes());
        }
        let selected_cursor_row = selected_index
            .filter(|index| {
                *index >= self.viewport_start
                    && *index < self.viewport_start.saturating_add(item_capacity)
            })
            .map(|index| index.saturating_sub(self.viewport_start).saturating_add(2));
        let (cursor_row, cursor_col) = selected_cursor_row.map_or_else(
            || {
                (
                    1,
                    query_cursor_width
                        .saturating_add(9)
                        .min(usize::from(cols))
                        .max(1),
                )
            },
            |row| (row, 1),
        );
        bytes.extend_from_slice(format!("\x1b[{cursor_row};{cursor_col}H").as_bytes());
        self.view.clear_update_summary();
        self.view.process_changes(&bytes);
        self.view.clear_update_summary();
    }
}

fn window_panes(
    topology: &TmuxTopology,
    window_id: WindowId,
) -> impl ExactSizeIterator<Item = &Pane> {
    let mut panes: Vec<_> = topology
        .panes()
        .values()
        .filter(|pane| pane.window_id == window_id)
        .collect();
    panes.sort_by_key(|pane| (pane.index, pane.id));
    panes.into_iter()
}

fn pane_location<'a>(
    pane: &'a Pane,
    connection: Option<&'a TmuxConnectionView>,
) -> (&'a str, crate::presentation::LocationProgram) {
    connection.map_or_else(
        || (pane.title.as_str(), Default::default()),
        |view| view.pane_location(pane, true),
    )
}

fn describe_pane(
    program: &crate::presentation::LocationProgram,
    title: &str,
    window: u32,
    pane: &Pane,
    count: usize,
) -> String {
    let position = crate::tmux_model::pane_position(window, Some(pane.index), count);
    program.describe_pane(title, &position, true)
}

fn pane_label(
    pane: &Pane,
    window_index: u32,
    count: usize,
    connection: Option<&TmuxConnectionView>,
) -> String {
    let (title, program) = pane_location(pane, connection);
    let description = describe_pane(&program, title, window_index, pane, count);
    format!("%{} {description}", pane.id.0).replace(char::is_control, " ")
}

fn parse_tree_label(line: &[u8]) -> Option<(TmuxChooserTarget, String)> {
    let (id, label) = std::str::from_utf8(line)
        .ok()?
        .strip_prefix("R ")?
        .split_once(' ')?;
    let target = TmuxChooserTarget::parse(id)?;
    Some((target, plain_tree_label(label)))
}

/// Tmux keeps style directives in the expanded format so its renderer can
/// interpret them. An even run of hashes before '[' escapes the marker.
fn plain_tree_label(mut label: &str) -> String {
    let mut text = String::with_capacity(label.len());
    while let Some((part, tail)) = label.split_once('#') {
        text.push_str(part);
        let hashes = 1 + tail.bytes().take_while(|byte| *byte == b'#').count();
        label = &tail[hashes - 1..];
        if let Some(style) = label.strip_prefix('[') {
            if hashes.is_multiple_of(2) {
                text.extend(std::iter::repeat_n('#', hashes / 2));
                continue;
            }
            if let Some((_, tail)) = style.split_once(']') {
                text.extend(std::iter::repeat_n('#', hashes / 2));
                label = tail;
                continue;
            }
        }
        text.extend(std::iter::repeat_n('#', hashes));
    }
    text.push_str(label);
    text.replace(char::is_control, " ")
}

impl ViewController for TmuxChooserView {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn model(&mut self) -> &mut View {
        &mut self.view
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn activation_announcement(&self) -> Option<&str> {
        self.is_pending_panes()
            .then(|| self.selected_label().unwrap_or_else(|| self.empty_text()))
    }

    fn kind(&self) -> ViewKind {
        ViewKind::TmuxChooser
    }

    fn handle_input(
        &mut self,
        sr: &mut ScreenReader,
        input: &[u8],
        _pty_stream: &mut dyn Write,
    ) -> Result<ViewAction> {
        match input {
            b"\x1b" => Ok(ViewAction::Pop),
            b"\r" | b"\n" => Ok(self.choose()),
            b"\x1b[A" => self.move_and_announce(sr, -1),
            b"\x1b[B" => self.move_and_announce(sr, 1),
            b"\t" if matches!(self.scope, TmuxChooserScope::Windows(_)) => self.toggle_window(sr),
            _ => {
                let action = self.editor.handle_bytes(input);
                self.apply_editor_action(sr, action)
            }
        }
    }

    fn handle_key_input(
        &mut self,
        sr: &mut ScreenReader,
        key: &KeyInput,
        _raw: &[u8],
        _pty_stream: &mut dyn Write,
    ) -> Result<ViewAction> {
        if key.is_release() {
            return Ok(ViewAction::None);
        }
        match key.event().code {
            KeyCode::Esc => Ok(ViewAction::Pop),
            KeyCode::Enter => Ok(self.choose()),
            KeyCode::Up => self.move_and_announce(sr, -1),
            KeyCode::Down => self.move_and_announce(sr, 1),
            KeyCode::Tab if matches!(self.scope, TmuxChooserScope::Windows(_)) => {
                self.toggle_window(sr)
            }
            _ => {
                let action = self.editor.handle_key_input(key);
                self.apply_editor_action(sr, action)
            }
        }
    }

    fn handle_paste(
        &mut self,
        sr: &mut ScreenReader,
        contents: &str,
        _pty_stream: &mut dyn Write,
    ) -> Result<ViewAction> {
        let action = self.editor.handle_text(contents);
        self.apply_editor_action(sr, action)
    }

    fn on_resize(&mut self, rows: u16, cols: u16) {
        self.view.set_size(rows, cols);
        self.render();
    }
}
